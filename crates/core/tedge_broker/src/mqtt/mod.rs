//! MQTT 3.1.1 front end
//!
//! MQTT clients share the broker's subscription index with NATS clients:
//! an MQTT topic is a NATS subject with `/` in place of `.` (see [topic]),
//! so MQTT publishes reach NATS subscribers and JetStream streams, and NATS
//! publishes reach MQTT subscribers (at QoS 0, as nats-server does).
//!
//! A session's subscriptions stay in the index while its client is offline;
//! messages for it then wait in the session's bounded queue. With a state
//! file, retained messages and persistent sessions survive a restart (see
//! [snapshot]).

mod codec;
mod snapshot;
mod topic;

use crate::jetstream::api::subject_matches;
use crate::protocol::Message;
use crate::security::certificate_identities;
use crate::security::Authenticator;
use crate::security::Credentials;
use crate::security::Tls;
use crate::security::User;
use crate::server::deny_list;
use crate::server::Broker;
use crate::server::ClientHandle;
use crate::server::Outbound;
use crate::server::Subscription;
use bytes::Bytes;
use bytes::BytesMut;
use camino::Utf8PathBuf;
use codec::CodecError;
use codec::Connect;
use codec::Packet;
use codec::Publish;
use codec::Reply;
use snapshot::SavedMessage;
use snapshot::SavedSession;
use snapshot::Snapshot;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use topic::TopicError;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;

/// Messages queued for a session (online or offline) before new ones are
/// dropped. mosquitto's default is 1000.
const SESSION_QUEUE: usize = 10_000;

/// QoS 1 and 2 messages sent to a client and not yet acknowledged, as
/// mosquitto's `max_inflight_messages`
const MAX_INFLIGHT: usize = 20;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const TAKEOVER_TIMEOUT: Duration = Duration::from_secs(5);
const READ_BUFFER: usize = 512;
const SHRINK_ABOVE: usize = 16 * 1024;

pub(crate) struct Mqtt {
    broker: Arc<Broker>,
    /// Retained messages by NATS subject
    retained: Mutex<BTreeMap<Bytes, Retained>>,
    sessions: Mutex<HashMap<String, Slot>>,
    /// Subscriptions of every persistent session, online or not, so they
    /// can be saved without waiting for the client to disconnect
    persistent_filters: Mutex<HashMap<String, BTreeMap<Bytes, u8>>>,
    max_packet: usize,
    state_file: Option<Utf8PathBuf>,
    autosave: Duration,
    /// Set when the saved state is out of date
    dirty: AtomicBool,
    /// Closes every connection without publishing wills, on shutdown
    stopping: CancellationToken,
    tls: Option<Tls>,
    auth: Authenticator,
}

#[derive(Clone)]
struct Retained {
    payload: Bytes,
    qos: u8,
}

enum Slot {
    Online {
        conn: u64,
        kick: CancellationToken,
        released: Arc<Notify>,
    },
    Offline(Box<Session>),
}

struct Session {
    client_id: String,
    /// The user of the current connection; `None` means no restrictions
    user: Option<Arc<User>>,
    /// Subjects the user may not receive, given to its subscriptions
    deny: Option<Arc<Vec<Bytes>>>,
    /// Not a clean session: kept, and saved, after the client disconnects
    persistent: bool,
    handle: Arc<ClientHandle>,
    rx: mpsc::Receiver<Outbound>,
    /// MQTT topic filter → granted QoS and the subscriptions it maps to
    filters: BTreeMap<Bytes, Filter>,
    /// Sent with QoS 1 or 2 and not yet fully acknowledged
    inflight: BTreeMap<u16, Inflight>,
    /// Waiting for an inflight slot
    queued: VecDeque<Outgoing>,
    /// QoS 2 publishes received and not yet released, to drop duplicates
    incoming_qos2: HashSet<u16>,
    next_pid: u16,
}

struct Filter {
    qos: u8,
    subs: Vec<Arc<Subscription>>,
}

#[derive(Clone)]
struct Outgoing {
    topic: Bytes,
    payload: Bytes,
    qos: u8,
    retain: bool,
}

enum Inflight {
    /// Waiting for PUBACK (QoS 1) or PUBREC (QoS 2)
    Sent(Outgoing),
    /// PUBREL sent, waiting for PUBCOMP
    Released,
}

#[derive(Debug, thiserror::Error)]
enum MqttError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Codec(#[from] CodecError),

    #[error("Invalid topic: {0}")]
    Topic(#[from] TopicError),

    #[error("Expected CONNECT as the first packet")]
    NotConnected,

    #[error("Second CONNECT on one connection")]
    Reconnect,

    #[error("Keep alive timeout")]
    KeepAlive,

    #[error("Session taken over by a new connection")]
    TakenOver,
}

impl Mqtt {
    /// Starts the MQTT front end, restoring the state saved in `state_file`
    pub fn new(
        broker: Arc<Broker>,
        state_file: Option<Utf8PathBuf>,
        autosave: Duration,
        tls: Option<Tls>,
        auth: Authenticator,
    ) -> Arc<Self> {
        let max_packet = broker.config.max_payload + 65_536 + 16;
        let mqtt = Mqtt {
            broker,
            retained: Mutex::new(BTreeMap::new()),
            sessions: Mutex::new(HashMap::new()),
            persistent_filters: Mutex::new(HashMap::new()),
            max_packet,
            state_file,
            autosave,
            dirty: AtomicBool::new(false),
            stopping: CancellationToken::new(),
            tls,
            auth,
        };
        if let Some(path) = &mqtt.state_file {
            match Snapshot::load(path) {
                Ok(snapshot) => mqtt.restore(snapshot),
                Err(e) => error!("Cannot read MQTT state from {path}; starting empty: {e}"),
            }
        }
        Arc::new(mqtt)
    }

    fn restore(&self, snapshot: Snapshot) {
        let mut retained = self.retained.lock().unwrap();
        for (subject, payload, qos) in snapshot.retained {
            retained.insert(subject, Retained { payload, qos });
        }
        let mut sessions = self.sessions.lock().unwrap();
        let mut persistent = self.persistent_filters.lock().unwrap();
        let count = snapshot.sessions.len();
        for saved in snapshot.sessions {
            let mut session = Session::new(&self.broker, saved.client_id.clone(), true);
            for (filter, qos) in &saved.filters {
                if let Ok(subjects) = topic::filter_to_subjects(filter) {
                    session.subscribe(&self.broker, filter.clone(), &subjects, *qos);
                }
            }
            session.queued = saved
                .queued
                .into_iter()
                .map(|m| Outgoing {
                    topic: m.topic,
                    payload: m.payload,
                    qos: m.qos,
                    retain: m.retain,
                })
                .collect();
            persistent.insert(saved.client_id.clone(), saved.filters.into_iter().collect());
            sessions.insert(saved.client_id, Slot::Offline(Box::new(session)));
        }
        info!(
            "Restored {} retained MQTT message(s) and {count} session(s)",
            retained.len()
        );
    }

    /// The state to save. Messages that reached offline sessions since the
    /// last call are moved from their channels into their saved queues.
    fn snapshot(&self) -> Snapshot {
        let retained = self
            .retained
            .lock()
            .unwrap()
            .iter()
            .map(|(subject, r)| (subject.clone(), r.payload.clone(), r.qos))
            .collect();
        let mut sessions = self.sessions.lock().unwrap();
        let persistent = self.persistent_filters.lock().unwrap();
        let mut saved = Vec::with_capacity(persistent.len());
        for (client_id, filters) in persistent.iter() {
            let mut queued = Vec::new();
            if let Some(Slot::Offline(session)) = sessions.get_mut(client_id) {
                session.drain_offline();
                let inflight = session.inflight.values().filter_map(|state| match state {
                    Inflight::Sent(m) => Some(m),
                    Inflight::Released => None,
                });
                queued = inflight
                    .chain(&session.queued)
                    .map(|m| SavedMessage {
                        topic: m.topic.clone(),
                        payload: m.payload.clone(),
                        qos: m.qos,
                        retain: m.retain,
                    })
                    .collect();
            }
            saved.push(SavedSession {
                client_id: client_id.clone(),
                filters: filters.iter().map(|(f, q)| (f.clone(), *q)).collect(),
                queued,
            });
        }
        Snapshot {
            retained,
            sessions: saved,
        }
    }

    /// Whether the state changed since it was last saved
    fn needs_saving(&self) -> bool {
        if self.dirty.load(Ordering::Relaxed) {
            return true;
        }
        let sessions = self.sessions.lock().unwrap();
        sessions.values().any(|slot| match slot {
            Slot::Offline(session) => !session.rx.is_empty(),
            Slot::Online { .. } => false,
        })
    }

    async fn save(self: &Arc<Self>) {
        let Some(path) = self.state_file.clone() else {
            return;
        };
        self.dirty.store(false, Ordering::Relaxed);
        let mqtt = self.clone();
        let saved = tokio::task::spawn_blocking(move || mqtt.snapshot().save(&path)).await;
        match saved {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                error!("Failed to save MQTT state: {e}");
                self.dirty.store(true, Ordering::Relaxed);
            }
            Err(e) => error!("Failed to save MQTT state: {e}"),
        }
    }

    /// Closes every connection (without publishing wills) and saves the state
    pub async fn shutdown(self: &Arc<Self>) {
        self.stopping.cancel();
        let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            let online = self
                .sessions
                .lock()
                .unwrap()
                .values()
                .any(|slot| matches!(slot, Slot::Online { .. }));
            if !online {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if self.state_file.is_some() {
            self.save().await;
        }
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn set_persistent_filters(&self, session: &Session) {
        if !session.persistent {
            return;
        }
        let filters = session
            .filters
            .iter()
            .map(|(f, filter)| (f.clone(), filter.qos))
            .collect();
        self.persistent_filters
            .lock()
            .unwrap()
            .insert(session.client_id.clone(), filters);
        self.mark_dirty();
    }

    fn forget_session(&self, client_id: &str) {
        if self
            .persistent_filters
            .lock()
            .unwrap()
            .remove(client_id)
            .is_some()
        {
            self.mark_dirty();
        }
    }

    pub async fn serve(self: Arc<Self>, listener: TcpListener, shutdown: CancellationToken) {
        info!(
            target: "tedge-broker",
            "Listening for MQTT clients on {}",
            listener.local_addr().map_or_else(|e| e.to_string(), |a| a.to_string())
        );
        let mut autosave = tokio::time::interval(self.autosave);
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = autosave.tick(), if self.state_file.is_some() => {
                    if self.needs_saving() {
                        self.save().await;
                    }
                    continue;
                }
                _ = shutdown.cancelled() => return,
            };
            match accepted {
                Ok((stream, peer)) => {
                    if let Err(e) = stream.set_nodelay(true) {
                        debug!("Cannot set TCP_NODELAY for {peer}: {e}");
                    }
                    let mqtt = self.clone();
                    tokio::spawn(async move {
                        if let Err(e) = mqtt.serve_socket(stream).await {
                            debug!("MQTT client {peer} closed: {e}");
                        }
                    });
                }
                Err(e) => {
                    warn!("Failed to accept an MQTT connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// Serves a TCP client, over TLS if it is configured
    async fn serve_socket(self: Arc<Self>, stream: tokio::net::TcpStream) -> Result<(), MqttError> {
        let Some(tls) = &self.tls else {
            return self.serve_connection(stream, Vec::new()).await;
        };
        let stream = tokio::time::timeout(tls.timeout, tls.acceptor.accept(stream))
            .await
            .map_err(|_| MqttError::NotConnected)??;
        let identities = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .map(|cert| certificate_identities(cert))
            .unwrap_or_default();
        self.serve_connection(stream, identities).await
    }

    async fn serve_connection<S>(
        self: Arc<Self>,
        stream: S,
        certificate: Vec<String>,
    ) -> Result<(), MqttError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut rbuf = BytesMut::with_capacity(READ_BUFFER);
        let mut wbuf = BytesMut::new();

        let connect = tokio::time::timeout(CONNECT_TIMEOUT, async {
            loop {
                if let Some(packet) = codec::decode(&mut rbuf, self.max_packet)? {
                    return Ok(packet);
                }
                if reader.read_buf(&mut rbuf).await? == 0 {
                    return Err(MqttError::NotConnected);
                }
            }
        })
        .await
        .map_err(|_| MqttError::NotConnected)??;
        let Packet::Connect(mut connect) = connect else {
            return Err(MqttError::NotConnected);
        };

        if connect.level == 0 {
            codec::encode_connack(&mut wbuf, false, codec::CONNACK_BAD_PROTOCOL);
            writer.write_all(&wbuf).await?;
            return Ok(());
        }
        if connect.client_id.is_empty() {
            if !connect.clean_session {
                codec::encode_connack(&mut wbuf, false, codec::CONNACK_BAD_CLIENT_ID);
                writer.write_all(&wbuf).await?;
                return Ok(());
            }
            connect.client_id = format!("tedge-{:016x}", fastrand::u64(..));
        }
        // nats-server takes the password as the token when there is no user name.
        let password = connect.password.as_ref().map(|p| p.0.as_str());
        let creds = Credentials {
            user: connect.username.as_deref(),
            password,
            token: password.filter(|_| connect.username.is_none()),
            certificate: &certificate,
        };
        let user = match self.auth.authenticate(&creds) {
            Ok(user) => user,
            Err(_) => {
                info!(
                    "MQTT client {:?} failed to authenticate as {:?}",
                    connect.client_id,
                    connect.username.as_deref().unwrap_or_default()
                );
                codec::encode_connack(&mut wbuf, false, codec::CONNACK_NOT_AUTHORIZED);
                writer.write_all(&wbuf).await?;
                return Ok(());
            }
        };
        let will = match connect.will.take() {
            Some(will) => match topic::topic_to_subject(&will.topic) {
                Ok(subject) if !may_publish(&user, &subject) => {
                    warn!(
                        "Ignoring the will of MQTT client {}: not allowed to publish to it",
                        connect.client_id
                    );
                    None
                }
                Ok(subject) => Some((will, subject)),
                Err(e) => {
                    warn!(
                        "Ignoring the will of MQTT client {}: {e}",
                        connect.client_id
                    );
                    None
                }
            },
            None => None,
        };

        let conn = self.broker.next_client_id();
        let kick = CancellationToken::new();
        let (mut session, present) = self.take_session(&connect, conn, &kick).await;
        session.deny = user.as_ref().and_then(|u| deny_list(u));
        session.user = user;
        self.set_persistent_filters(&session);
        debug!(
            "MQTT client {:?} connected (clean session: {}, resumed: {present})",
            connect.client_id, connect.clean_session
        );
        codec::encode_connack(&mut wbuf, present, codec::CONNACK_ACCEPTED);

        let result = self
            .run(
                &mut session,
                &connect,
                &kick,
                &mut reader,
                &mut writer,
                rbuf,
                wbuf,
            )
            .await;

        let graceful = matches!(result, Ok(true));
        if !graceful {
            if let Some((will, subject)) = will {
                self.route(&will, subject, session.handle.id);
            }
        }
        self.release(&connect, conn, session);
        result.map(|_| ())
    }

    /// Serves a connected client; returns `true` if it sent DISCONNECT
    #[allow(clippy::too_many_arguments)]
    async fn run<R, W>(
        &self,
        session: &mut Session,
        connect: &Connect,
        kick: &CancellationToken,
        reader: &mut R,
        writer: &mut W,
        mut rbuf: BytesMut,
        mut wbuf: BytesMut,
    ) -> Result<bool, MqttError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        session.resend(&mut wbuf);
        session.pump(&mut wbuf);
        writer.write_all(&wbuf).await?;
        wbuf.clear();

        // The client must send something within 1.5 times its keep alive.
        let keep_alive = Duration::from_millis(u64::from(connect.keep_alive) * 1500);
        let deadline = tokio::time::sleep(keep_alive);
        tokio::pin!(deadline);

        loop {
            if rbuf.capacity() - rbuf.len() < READ_BUFFER / 2 {
                rbuf.reserve(READ_BUFFER.max(rbuf.len()));
            }
            let room = session.inflight.len() < MAX_INFLIGHT && session.queued.is_empty();
            tokio::select! {
                read = reader.read_buf(&mut rbuf) => {
                    if read? == 0 {
                        return Ok(false);
                    }
                    if connect.keep_alive > 0 {
                        deadline.as_mut().reset(tokio::time::Instant::now() + keep_alive);
                    }
                    while let Some(packet) = codec::decode(&mut rbuf, self.max_packet)? {
                        if self.handle(packet, session, &mut wbuf)? {
                            writer.write_all(&wbuf).await?;
                            return Ok(true);
                        }
                    }
                    if rbuf.is_empty() && rbuf.capacity() > SHRINK_ABOVE {
                        rbuf = BytesMut::with_capacity(READ_BUFFER);
                    }
                }
                Some(out) = session.rx.recv(), if room => {
                    session.deliver(out, &mut wbuf);
                    while wbuf.len() < 64 * 1024 && session.inflight.len() < MAX_INFLIGHT {
                        let Ok(out) = session.rx.try_recv() else { break };
                        session.deliver(out, &mut wbuf);
                    }
                }
                _ = &mut deadline, if connect.keep_alive > 0 => return Err(MqttError::KeepAlive),
                _ = kick.cancelled() => return Err(MqttError::TakenOver),
                _ = self.stopping.cancelled() => return Ok(true),
            }
            session.pump(&mut wbuf);
            if !wbuf.is_empty() {
                writer.write_all(&wbuf).await?;
                wbuf.clear();
                if wbuf.capacity() > SHRINK_ABOVE {
                    wbuf = BytesMut::new();
                }
            }
        }
    }

    /// Handles one packet from the client; returns `true` for DISCONNECT
    fn handle(
        &self,
        packet: Packet,
        session: &mut Session,
        wbuf: &mut BytesMut,
    ) -> Result<bool, MqttError> {
        match packet {
            Packet::Connect(_) => return Err(MqttError::Reconnect),
            Packet::Publish(publish) => {
                let subject = topic::topic_to_subject(&publish.topic)?;
                // MQTT 3.1.1 cannot refuse a publish: like mosquitto, the
                // broker acknowledges it and drops it.
                let allowed = may_publish(&session.user, &subject);
                if !allowed {
                    debug!("Dropping a publish to {subject:?}: not allowed");
                }
                match publish.qos {
                    0 if allowed => self.route(&publish, subject, session.handle.id),
                    0 => {}
                    1 => {
                        if allowed {
                            self.route(&publish, subject, session.handle.id);
                        }
                        codec::encode_ack(wbuf, Reply::PubAck, publish.pid);
                    }
                    _ => {
                        // Routed once; a resent duplicate is only acknowledged.
                        if session.incoming_qos2.insert(publish.pid) && allowed {
                            self.route(&publish, subject, session.handle.id);
                        }
                        codec::encode_ack(wbuf, Reply::PubRec, publish.pid);
                    }
                }
            }
            Packet::PubAck(pid) | Packet::PubComp(pid) => {
                session.inflight.remove(&pid);
            }
            Packet::PubRec(pid) => {
                if let Some(state) = session.inflight.get_mut(&pid) {
                    *state = Inflight::Released;
                }
                codec::encode_ack(wbuf, Reply::PubRel, pid);
            }
            Packet::PubRel(pid) => {
                session.incoming_qos2.remove(&pid);
                codec::encode_ack(wbuf, Reply::PubComp, pid);
            }
            Packet::Subscribe { pid, filters } => {
                let mut codes = Vec::with_capacity(filters.len());
                let mut granted = Vec::new();
                for (filter, qos) in filters {
                    match topic::filter_to_subjects(&filter) {
                        Ok(subjects)
                            if !subjects.iter().all(|s| may_subscribe(&session.user, s)) =>
                        {
                            debug!("Refusing subscription to {filter:?}: not allowed");
                            codes.push(codec::SUBACK_FAILURE);
                        }
                        Ok(subjects) => {
                            let qos = qos.min(2);
                            session.subscribe(&self.broker, filter, &subjects, qos);
                            codes.push(qos);
                            granted.push((subjects, qos));
                        }
                        Err(e) => {
                            debug!("Refusing subscription to {filter:?}: {e}");
                            codes.push(codec::SUBACK_FAILURE);
                        }
                    }
                }
                codec::encode_suback(wbuf, pid, &codes);
                self.set_persistent_filters(session);
                for (subjects, qos) in granted {
                    for message in self.retained_matching(&subjects, qos) {
                        session.enqueue(message, wbuf);
                    }
                }
            }
            Packet::Unsubscribe { pid, filters } => {
                for filter in filters {
                    session.unsubscribe(&self.broker, &filter);
                }
                codec::encode_ack(wbuf, Reply::UnsubAck, pid);
                self.set_persistent_filters(session);
            }
            Packet::PingReq => codec::encode_pingresp(wbuf),
            Packet::Disconnect => return Ok(true),
        }
        Ok(false)
    }

    /// Publishes an MQTT message (or will) to MQTT and NATS subscribers
    fn route(&self, publish: &Publish, subject: Bytes, from: u64) {
        if publish.retain {
            let mut retained = self.retained.lock().unwrap();
            if publish.payload.is_empty() {
                retained.remove(&subject);
            } else {
                retained.insert(
                    subject.clone(),
                    Retained {
                        payload: publish.payload.clone(),
                        qos: publish.qos,
                    },
                );
            }
            self.mark_dirty();
        }
        let msg = Message {
            subject,
            reply: None,
            headers: None,
            payload: publish.payload.clone(),
        };
        self.broker.publish(msg, from, false, publish.qos);
    }

    fn retained_matching(&self, subjects: &[Bytes], qos: u8) -> Vec<Outgoing> {
        let retained = self.retained.lock().unwrap();
        retained
            .iter()
            .filter(|(subject, _)| subjects.iter().any(|f| subject_matches(f, subject)))
            .map(|(subject, r)| Outgoing {
                topic: topic::subject_to_topic(subject),
                payload: r.payload.clone(),
                qos: r.qos.min(qos),
                retain: true,
            })
            .collect()
    }

    /// Takes the client's session, starting a new one if needed and
    /// disconnecting a client still connected with the same client id;
    /// also returns whether an existing session was resumed
    async fn take_session(
        &self,
        connect: &Connect,
        conn: u64,
        kick: &CancellationToken,
    ) -> (Session, bool) {
        loop {
            let (other, released) = {
                let mut sessions = self.sessions.lock().unwrap();
                match sessions.remove(&connect.client_id) {
                    Some(Slot::Online {
                        conn: other_conn,
                        kick: other,
                        released,
                    }) => {
                        let waiting = (other.clone(), released.clone());
                        sessions.insert(
                            connect.client_id.clone(),
                            Slot::Online {
                                conn: other_conn,
                                kick: other,
                                released,
                            },
                        );
                        waiting
                    }
                    previous => {
                        sessions.insert(
                            connect.client_id.clone(),
                            Slot::Online {
                                conn,
                                kick: kick.clone(),
                                released: Arc::new(Notify::new()),
                            },
                        );
                        let persistent = !connect.clean_session;
                        let new =
                            || Session::new(&self.broker, connect.client_id.clone(), persistent);
                        return match previous {
                            Some(Slot::Offline(session)) if persistent => (*session, true),
                            Some(Slot::Offline(session)) => {
                                session.remove_subscriptions(&self.broker);
                                self.forget_session(&connect.client_id);
                                (new(), false)
                            }
                            _ => (new(), false),
                        };
                    }
                }
            };
            debug!(
                "MQTT client {:?} connected again; closing the old connection",
                connect.client_id
            );
            let notified = released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            other.cancel();
            if tokio::time::timeout(TAKEOVER_TIMEOUT, notified)
                .await
                .is_err()
            {
                warn!(
                    "Old connection of MQTT client {:?} did not close in time",
                    connect.client_id
                );
            }
        }
    }

    /// Keeps the session for the next connection unless it is a clean one
    fn release(&self, connect: &Connect, conn: u64, session: Session) {
        let mut sessions = self.sessions.lock().unwrap();
        let ours = matches!(
            sessions.get(&connect.client_id),
            Some(Slot::Online { conn: c, .. }) if *c == conn
        );
        if !ours {
            session.remove_subscriptions(&self.broker);
            return;
        }
        let Some(Slot::Online { released, .. }) = sessions.remove(&connect.client_id) else {
            return;
        };
        if connect.clean_session {
            session.remove_subscriptions(&self.broker);
        } else {
            self.mark_dirty();
            sessions.insert(connect.client_id.clone(), Slot::Offline(Box::new(session)));
        }
        released.notify_waiters();
    }
}

fn may_publish(user: &Option<Arc<User>>, subject: &[u8]) -> bool {
    user.as_ref().is_none_or(|u| u.may_publish(subject))
}

fn may_subscribe(user: &Option<Arc<User>>, subject: &[u8]) -> bool {
    user.as_ref().is_none_or(|u| u.may_subscribe(subject))
}

impl Session {
    fn new(broker: &Broker, client_id: String, persistent: bool) -> Session {
        let (tx, rx) = mpsc::channel(SESSION_QUEUE);
        Session {
            client_id,
            user: None,
            deny: None,
            persistent,
            handle: ClientHandle::new(broker.next_client_id(), tx, true),
            rx,
            filters: BTreeMap::new(),
            inflight: BTreeMap::new(),
            queued: VecDeque::new(),
            incoming_qos2: HashSet::new(),
            next_pid: 0,
        }
    }

    fn subscribe(&mut self, broker: &Broker, filter: Bytes, subjects: &[Bytes], qos: u8) {
        self.unsubscribe(broker, &filter);
        let subs: Vec<Arc<Subscription>> = subjects
            .iter()
            .map(|s| Subscription::new(self.handle.clone(), s.clone(), qos, self.deny.clone()))
            .collect();
        for sub in &subs {
            broker.add_subscription(sub);
        }
        self.filters.insert(filter, Filter { qos, subs });
    }

    fn unsubscribe(&mut self, broker: &Broker, filter: &Bytes) {
        if let Some(old) = self.filters.remove(filter) {
            for sub in &old.subs {
                broker.remove_subscription(sub);
            }
        }
    }

    fn remove_subscriptions(&self, broker: &Broker) {
        for filter in self.filters.values() {
            for sub in &filter.subs {
                broker.remove_subscription(sub);
            }
        }
    }

    /// Sends a routed message, or queues it if too many are in flight
    fn deliver(&mut self, out: Outbound, wbuf: &mut BytesMut) {
        if let Some(message) = self.outgoing(&out) {
            self.enqueue(message, wbuf);
        }
    }

    fn outgoing(&self, out: &Outbound) -> Option<Outgoing> {
        // Only filters that start with `$` see `$JS...`, `$KV...` and the like.
        let subject = &out.msg.subject;
        if subject.first() == Some(&b'$') && !self.filters.keys().any(|f| f.starts_with(b"$")) {
            return None;
        }
        Some(Outgoing {
            topic: topic::subject_to_topic(subject),
            payload: out.msg.payload.clone(),
            qos: out.qos,
            retain: false,
        })
    }

    /// Moves messages routed to an offline session into its queue, so they
    /// can be saved; the queue keeps at most [SESSION_QUEUE] of them
    fn drain_offline(&mut self) {
        while let Ok(out) = self.rx.try_recv() {
            if self.queued.len() >= SESSION_QUEUE {
                debug!(
                    "Queue of MQTT session {:?} is full; dropping a message",
                    self.client_id
                );
                continue;
            }
            if let Some(message) = self.outgoing(&out) {
                self.queued.push_back(message);
            }
        }
    }

    fn enqueue(&mut self, message: Outgoing, wbuf: &mut BytesMut) {
        if self.queued.is_empty() && (message.qos == 0 || self.inflight.len() < MAX_INFLIGHT) {
            self.send(message, wbuf);
        } else {
            self.queued.push_back(message);
        }
    }

    /// Sends queued messages while there is room in flight
    fn pump(&mut self, wbuf: &mut BytesMut) {
        while self.inflight.len() < MAX_INFLIGHT {
            let Some(message) = self.queued.pop_front() else {
                break;
            };
            self.send(message, wbuf);
        }
    }

    fn send(&mut self, message: Outgoing, wbuf: &mut BytesMut) {
        let pid = if message.qos > 0 { self.next_pid() } else { 0 };
        codec::encode_publish(
            wbuf,
            &message.topic,
            &message.payload,
            message.qos,
            message.retain,
            false,
            pid,
        );
        if message.qos > 0 {
            self.inflight.insert(pid, Inflight::Sent(message));
        }
    }

    /// Sends everything still unacknowledged again, after a reconnect
    fn resend(&self, wbuf: &mut BytesMut) {
        for (pid, state) in &self.inflight {
            match state {
                Inflight::Sent(m) => {
                    codec::encode_publish(wbuf, &m.topic, &m.payload, m.qos, m.retain, true, *pid)
                }
                Inflight::Released => codec::encode_ack(wbuf, Reply::PubRel, *pid),
            }
        }
    }

    fn next_pid(&mut self) -> u16 {
        loop {
            self.next_pid = self.next_pid.wrapping_add(1).max(1);
            if !self.inflight.contains_key(&self.next_pid) {
                return self.next_pid;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BrokerConfig;
    use camino::Utf8Path;
    use pretty_assertions::assert_eq;
    use tokio::io::duplex;
    use tokio::io::DuplexStream;
    use tokio::time::timeout;

    #[tokio::test]
    async fn retained_messages_and_offline_queues_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state = Utf8Path::from_path(dir.path()).unwrap().join("mqtt.dat");

        let mqtt = start(&state);
        let mut device = TestClient::connect(&mqtt, "device", false).await;
        assert_eq!(device.read().await, Packet::ConnAck(false, 0));
        device.subscribe(1, "cmd/#", 1).await;
        assert_eq!(device.read().await, Packet::SubAck(1, vec![1]));
        device.disconnect().await;

        let mut service = TestClient::connect(&mqtt, "service", true).await;
        service.read().await;
        service.publish("status/main", "up", 1, true, 1).await;
        service.publish("cmd/restart", "now", 1, false, 2).await;
        assert_eq!(service.read().await, Packet::PubAck(1));
        assert_eq!(service.read().await, Packet::PubAck(2));
        mqtt.shutdown().await;

        let mqtt = start(&state);
        let mut device = TestClient::connect(&mqtt, "device", false).await;
        assert_eq!(device.read().await, Packet::ConnAck(true, 0));
        assert_eq!(
            device.read().await,
            Packet::Publish("cmd/restart".into(), "now".into(), 1, false)
        );
        let mut observer = TestClient::connect(&mqtt, "observer", true).await;
        observer.read().await;
        observer.subscribe(7, "status/+", 0).await;
        assert_eq!(observer.read().await, Packet::SubAck(7, vec![0]));
        assert_eq!(
            observer.read().await,
            Packet::Publish("status/main".into(), "up".into(), 0, true)
        );
    }

    #[tokio::test]
    async fn a_second_connection_with_the_same_client_id_takes_over_the_session() {
        let mqtt = Mqtt::new(
            Broker::new(BrokerConfig::default()),
            None,
            Duration::from_secs(1),
            None,
            Authenticator::open(),
        );
        let mut first = TestClient::connect(&mqtt, "dev", false).await;
        first.read().await;
        first.subscribe(1, "a", 1).await;
        first.read().await;

        let mut second = TestClient::connect(&mqtt, "dev", false).await;
        assert_eq!(second.read().await, Packet::ConnAck(true, 0));
        assert_eq!(first.closed().await, true);
        second.publish("a", "x", 1, false, 9).await;
        assert_eq!(second.read().await, Packet::PubAck(9));
        assert_eq!(
            second.read().await,
            Packet::Publish("a".into(), "x".into(), 1, false)
        );
    }

    #[tokio::test]
    async fn refuses_mqtt_5_and_persistent_sessions_without_client_id() {
        let mqtt = Mqtt::new(
            Broker::new(BrokerConfig::default()),
            None,
            Duration::from_secs(1),
            None,
            Authenticator::open(),
        );
        let mut v5 = TestClient::open(&mqtt);
        v5.send(&[
            0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 5, 2, 0, 60, 0, 1, b'x',
        ])
        .await;
        assert_eq!(
            v5.read().await,
            Packet::ConnAck(false, codec::CONNACK_BAD_PROTOCOL)
        );
        let mut anonymous = TestClient::connect(&mqtt, "", false).await;
        assert_eq!(
            anonymous.read().await,
            Packet::ConnAck(false, codec::CONNACK_BAD_CLIENT_ID)
        );
    }

    fn start(state: &Utf8Path) -> Arc<Mqtt> {
        Mqtt::new(
            Broker::new(BrokerConfig::default()),
            Some(state.to_owned()),
            Duration::from_secs(1),
            None,
            Authenticator::open(),
        )
    }

    /// Packets a client receives, simplified for comparison
    #[derive(Debug, PartialEq, Eq)]
    enum Packet {
        ConnAck(bool, u8),
        SubAck(u16, Vec<u8>),
        PubAck(u16),
        /// topic, payload, QoS, retain
        Publish(String, String, u8, bool),
        Other(u8),
    }

    struct TestClient {
        stream: DuplexStream,
        buf: BytesMut,
    }

    impl TestClient {
        fn open(mqtt: &Arc<Mqtt>) -> TestClient {
            let (client, server) = duplex(64 * 1024);
            let mqtt = mqtt.clone();
            tokio::spawn(async move {
                let _ = mqtt.serve_connection(server, Vec::new()).await;
            });
            TestClient {
                stream: client,
                buf: BytesMut::new(),
            }
        }

        async fn connect(mqtt: &Arc<Mqtt>, id: &str, clean: bool) -> TestClient {
            let mut client = TestClient::open(mqtt);
            let mut body = vec![0, 4, b'M', b'Q', b'T', b'T', 4, u8::from(clean) << 1, 0, 0];
            body.extend_from_slice(&(id.len() as u16).to_be_bytes());
            body.extend_from_slice(id.as_bytes());
            client.packet(0x10, &body).await;
            client
        }

        async fn subscribe(&mut self, pid: u16, filter: &str, qos: u8) {
            let mut body = pid.to_be_bytes().to_vec();
            body.extend_from_slice(&(filter.len() as u16).to_be_bytes());
            body.extend_from_slice(filter.as_bytes());
            body.push(qos);
            self.packet(0x82, &body).await;
        }

        async fn publish(&mut self, topic: &str, payload: &str, qos: u8, retain: bool, pid: u16) {
            let mut out = BytesMut::new();
            codec::encode_publish(
                &mut out,
                topic.as_bytes(),
                payload.as_bytes(),
                qos,
                retain,
                false,
                pid,
            );
            self.send(&out).await;
        }

        async fn disconnect(&mut self) {
            self.send(&[0xe0, 0]).await;
        }

        async fn packet(&mut self, first: u8, body: &[u8]) {
            let mut out = vec![first, body.len() as u8];
            out.extend_from_slice(body);
            self.send(&out).await;
        }

        async fn send(&mut self, bytes: &[u8]) {
            self.stream.write_all(bytes).await.unwrap();
        }

        async fn read(&mut self) -> Packet {
            loop {
                if let Some(packet) = self.parse() {
                    return packet;
                }
                let n = timeout(Duration::from_secs(5), self.stream.read_buf(&mut self.buf))
                    .await
                    .expect("timed out waiting for a packet")
                    .unwrap();
                assert!(n > 0, "connection closed");
            }
        }

        /// Whether the broker closed the connection
        async fn closed(&mut self) -> bool {
            let n = timeout(Duration::from_secs(5), self.stream.read_buf(&mut self.buf))
                .await
                .expect("timed out waiting for the connection to close")
                .unwrap();
            n == 0
        }

        fn parse(&mut self) -> Option<Packet> {
            if self.buf.len() < 2 {
                return None;
            }
            let len = usize::from(self.buf[1]);
            if self.buf.len() < 2 + len {
                return None;
            }
            let first = self.buf[0];
            let body = self.buf.split_to(2 + len).split_off(2);
            let pid = || u16::from_be_bytes([body[0], body[1]]);
            Some(match first >> 4 {
                2 => Packet::ConnAck(body[0] == 1, body[1]),
                9 => Packet::SubAck(pid(), body[2..].to_vec()),
                4 => Packet::PubAck(pid()),
                3 => {
                    let qos = (first >> 1) & 3;
                    let topic_len = usize::from(pid());
                    let topic = String::from_utf8(body[2..2 + topic_len].to_vec()).unwrap();
                    let start = 2 + topic_len + if qos > 0 { 2 } else { 0 };
                    let payload = String::from_utf8(body[start..].to_vec()).unwrap();
                    Packet::Publish(topic, payload, qos, first & 1 == 1)
                }
                other => Packet::Other(other),
            })
        }
    }
}
