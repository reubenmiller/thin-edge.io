//! MQTT 3.1.1 front end
//!
//! MQTT clients share the broker's subscription index with NATS clients:
//! an MQTT topic is a NATS subject with `/` in place of `.` (see [topic]),
//! so MQTT publishes reach NATS subscribers and JetStream streams, and NATS
//! publishes reach MQTT subscribers (at QoS 0, as nats-server does).
//!
//! A session's subscriptions stay in the index while its client is offline;
//! messages for it then wait in the session's bounded queue. With
//! persistence, retained messages ([retained]), the queues of persistent
//! sessions ([journal]) and their subscriptions ([snapshot]) survive a crash.

mod codec;
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzzing;
mod journal;
mod retained;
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
use crate::server::Blocked;
use crate::server::Broker;
use crate::server::ClientHandle;
use crate::server::DeliveryLog;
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
use journal::Journal;
use retained::RetainedStore;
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
/// Publish acks from JetStream waiting to be read, per connection
const STORE_ACK_QUEUE: usize = 65_536;

/// Where retained messages, sessions and the queues of persistent sessions are kept
pub(crate) struct Persistence {
    pub dir: Utf8PathBuf,
    /// `fsync` before acknowledging a publish, as JetStream's `sync_interval: always`
    pub sync_always: bool,
}

pub(crate) struct Mqtt {
    broker: Arc<Broker>,
    retained: Mutex<RetainedStore>,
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
    /// The TLS and authentication of the main listener
    security: Arc<Security>,
    /// QoS 1 and 2 messages owed to persistent sessions
    journal: Option<Arc<Journal>>,
    /// The journals to commit before acknowledging a publish
    logs: Vec<Arc<Journal>>,
    /// Commits sync to disk (`sync_interval: always`)
    sync_always: bool,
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
    /// Journal records of the messages owed to a persistent session
    log: Option<Arc<dyn DeliveryLog>>,
    /// PUBACKs and PUBRECs for the client's publishes, sent in order once
    /// each publish is stored
    acks: VecDeque<PendingAck>,
    next_ack: u64,
    /// `$MQTT.ack.<id>.`: JetStream sends store acks for this connection here
    ack_prefix: Bytes,
    /// Subscriptions changed: save them before answering
    save_now: bool,
    /// A publish added records to the journal since the last commit started
    commit_now: bool,
    /// Acks numbered below this have their journal records committed
    committed_below: u64,
    /// Published messages waiting for room in a subscriber's queue
    blocked: Vec<Blocked>,
}

struct PendingAck {
    n: u64,
    pid: u16,
    reply: Reply,
    /// No stream stores the message, or one has
    ready: bool,
    /// Routing it added journal records, which must be committed first
    journaled: bool,
}

/// Records the deliveries of a persistent session in the journal
struct SessionLog {
    journal: Arc<Journal>,
    client_id: Bytes,
}

impl DeliveryLog for SessionLog {
    fn record(&self, msg: &Message, qos: u8) -> Option<u64> {
        let topic = topic::subject_to_topic(&msg.subject);
        match self
            .journal
            .append(&self.client_id, &topic, &msg.payload, qos, false)
        {
            Ok(seq) => Some(seq),
            Err(e) => {
                error!(
                    "Failed to queue a message for MQTT session {:?}: {e}",
                    self.client_id
                );
                None
            }
        }
    }

    fn forget(&self, seq: u64) {
        if let Err(e) = self.journal.remove(seq) {
            error!("Failed to remove a delivered message from the MQTT queue: {e}");
        }
    }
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
    /// Journal sequence, or 0 if not journaled
    seq: u64,
}

enum Inflight {
    /// Waiting for PUBACK (QoS 1) or PUBREC (QoS 2)
    Sent(Outgoing),
    /// PUBREL sent, waiting for PUBCOMP; holds the journal sequence
    Released(u64),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum MqttError {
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

/// The TLS and authentication of a listener
struct Security {
    tls: Option<Tls>,
    auth: Authenticator,
}

impl Mqtt {
    /// Starts the MQTT front end, restoring the state saved in `state_file`
    pub fn new(
        broker: Arc<Broker>,
        persistence: Option<Persistence>,
        autosave: Duration,
        tls: Option<Tls>,
        auth: Authenticator,
    ) -> Arc<Self> {
        let max_packet = broker.config.max_payload + 65_536 + 16;
        let state_file = persistence.as_ref().map(|p| p.dir.join("mqtt.dat"));
        let (journal, owed) = match &persistence {
            Some(p) => {
                match Journal::open(&p.dir.join("mqtt-queue"), p.sync_always) {
                    Ok((journal, owed)) => (Some(Arc::new(journal)), owed),
                    Err(e) => {
                        error!("Cannot open the MQTT session queue; queues are kept in memory only: {e}");
                        (None, HashMap::new())
                    }
                }
            }
            None => (None, HashMap::new()),
        };
        let retained = match &persistence {
            Some(p) => RetainedStore::open(&p.dir.join("mqtt-retained"), p.sync_always)
                .unwrap_or_else(|e| {
                    error!("Cannot open the retained MQTT messages; saving them periodically instead: {e}");
                    RetainedStore::default()
                }),
            None => RetainedStore::default(),
        };
        let logs = journal.iter().chain(retained.log()).cloned().collect();
        let mut mqtt = Mqtt {
            broker,
            retained: Mutex::new(retained),
            sessions: Mutex::new(HashMap::new()),
            persistent_filters: Mutex::new(HashMap::new()),
            max_packet,
            state_file,
            autosave,
            dirty: AtomicBool::new(false),
            stopping: CancellationToken::new(),
            security: Arc::new(Security { tls, auth }),
            journal: None,
            logs,
            sync_always: persistence.as_ref().is_some_and(|p| p.sync_always),
        };
        mqtt.journal = journal;
        if let Some(path) = &mqtt.state_file {
            match Snapshot::load(path) {
                Ok(snapshot) => mqtt.restore(snapshot, owed),
                Err(e) => error!("Cannot read MQTT state from {path}; starting empty: {e}"),
            }
        }
        Arc::new(mqtt)
    }

    fn restore(&self, snapshot: Snapshot, mut owed: HashMap<String, Vec<journal::Owed>>) {
        let mut retained = self.retained.lock().unwrap();
        // Retained messages saved by a version without their own log, or
        // while it could not be opened
        if retained.is_empty() {
            for (subject, payload, qos) in snapshot.retained {
                retained.set(subject, payload, qos);
            }
        }
        let mut sessions = self.sessions.lock().unwrap();
        let mut persistent = self.persistent_filters.lock().unwrap();
        let count = snapshot.sessions.len();
        for saved in snapshot.sessions {
            let mut session = self.new_session(saved.client_id.clone(), true);
            for (filter, qos) in &saved.filters {
                if let Ok(subjects) = topic::filter_to_subjects(filter) {
                    session.subscribe(&self.broker, filter.clone(), &subjects, *qos);
                }
            }
            session.queued = owed
                .remove(&saved.client_id)
                .unwrap_or_default()
                .into_iter()
                .map(|m| Outgoing {
                    topic: m.topic,
                    payload: m.payload,
                    qos: m.qos,
                    retain: m.retain,
                    seq: m.seq,
                })
                .collect();
            persistent.insert(saved.client_id.clone(), saved.filters.into_iter().collect());
            sessions.insert(saved.client_id, Slot::Offline(Box::new(session)));
        }
        // Owed to sessions whose subscriptions were never saved
        if let Some(journal) = &self.journal {
            for m in owed.into_values().flatten() {
                if let Err(e) = journal.remove(m.seq) {
                    error!("Cannot clean up the MQTT session queue: {e}");
                }
            }
        }
        info!(
            "Restored {} retained MQTT message(s) and {count} session(s)",
            retained.len()
        );
    }

    fn new_session(&self, client_id: String, persistent: bool) -> Session {
        let log = match &self.journal {
            Some(journal) if persistent => Some(Arc::new(SessionLog {
                journal: journal.clone(),
                client_id: Bytes::from(client_id.clone()),
            }) as Arc<dyn DeliveryLog>),
            _ => None,
        };
        Session::new(&self.broker, client_id, persistent, log)
    }

    /// The state to save; queued and retained messages have their own logs
    fn snapshot(&self) -> Snapshot {
        let retained = self.retained.lock().unwrap();
        let retained = match retained.log() {
            Some(_) => Vec::new(),
            None => retained
                .iter()
                .map(|(subject, r)| (subject.clone(), r.payload.clone(), r.qos))
                .collect(),
        };
        let persistent = self.persistent_filters.lock().unwrap();
        let saved = persistent
            .iter()
            .map(|(client_id, filters)| SavedSession {
                client_id: client_id.clone(),
                filters: filters.iter().map(|(f, q)| (f.clone(), *q)).collect(),
                queued: Vec::new(),
            })
            .collect();
        Snapshot {
            retained,
            sessions: saved,
        }
    }

    /// Whether the state changed since it was last saved
    fn needs_saving(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Syncs the journals on a timer, off the async runtime
    async fn sync_journal(&self) {
        for log in &self.logs {
            log.clone().sync().await;
        }
    }

    /// Commits every journal; see [Journal::commit]
    fn commit_logs(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let logs = self.logs.clone();
        async move {
            for log in logs {
                log.commit().await;
            }
        }
    }

    /// Writes to the journals so far, to tell whether routing a message wrote any
    fn log_writes(&self) -> u64 {
        self.logs.iter().map(|log| log.writes()).sum()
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
        self.sync_journal().await;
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

    /// Who may connect to the main listener; MQTT clients on websockets
    /// connect as they would there
    pub(crate) fn auth(&self) -> &Authenticator {
        &self.security.auth
    }

    /// The largest packet accepted from a client
    pub(crate) fn max_packet(&self) -> usize {
        self.max_packet
    }

    /// Serves the main listener, and saves the MQTT state periodically
    pub async fn serve(self: Arc<Self>, listener: TcpListener, shutdown: CancellationToken) {
        let security = self.security.clone();
        self.serve_listener(listener, security, true, shutdown)
            .await
    }

    /// Serves another listener, with its own TLS and authentication, sharing
    /// the sessions and retained messages of the main listener
    pub async fn serve_external(
        self: Arc<Self>,
        listener: TcpListener,
        tls: Option<Tls>,
        auth: Authenticator,
        shutdown: CancellationToken,
    ) {
        self.serve_listener(listener, Arc::new(Security { tls, auth }), false, shutdown)
            .await
    }

    async fn serve_listener(
        self: Arc<Self>,
        listener: TcpListener,
        security: Arc<Security>,
        save: bool,
        shutdown: CancellationToken,
    ) {
        info!(
            target: "tedge-broker",
            "Listening for MQTT clients on {}{}",
            listener.local_addr().map_or_else(|e| e.to_string(), |a| a.to_string()),
            if security.tls.is_some() { " (TLS)" } else { "" }
        );
        let mut autosave = tokio::time::interval(self.autosave);
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = autosave.tick(), if save && self.state_file.is_some() => {
                    if self.needs_saving() {
                        self.save().await;
                    }
                    self.sync_journal().await;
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
                    let security = security.clone();
                    tokio::spawn(async move {
                        if let Err(e) = mqtt.serve_socket(stream, &security).await {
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
    async fn serve_socket(
        self: Arc<Self>,
        stream: tokio::net::TcpStream,
        security: &Security,
    ) -> Result<(), MqttError> {
        let Some(tls) = &security.tls else {
            return self
                .serve_connection(stream, Vec::new(), &security.auth)
                .await;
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
        self.serve_connection(stream, identities, &security.auth)
            .await
    }

    /// Serves a client connected over any transport, such as a websocket
    pub(crate) async fn serve_connection<S>(
        self: Arc<Self>,
        stream: S,
        certificate: Vec<String>,
        auth: &Authenticator,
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
            ..Credentials::default()
        };
        let user = match auth.authenticate(&creds).await {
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
        session.handle.set_backpressure(true);
        session.user = user;
        self.set_persistent_filters(&session);
        debug!(
            "MQTT client {:?} connected (clean session: {}, resumed: {present})",
            connect.client_id, connect.clean_session
        );
        codec::encode_connack(&mut wbuf, present, codec::CONNACK_ACCEPTED);

        // JetStream acks the client's publishes on stream subjects to this connection.
        let (ack_tx, mut ack_rx) = mpsc::channel(STORE_ACK_QUEUE);
        let ack_handle = ClientHandle::new(self.broker.next_client_id(), ack_tx, true);
        session.ack_prefix = Bytes::from(format!("$MQTT.ack.{}.", ack_handle.id));
        session.acks.clear();
        let ack_subject = Bytes::from([&session.ack_prefix[..], b"*"].concat());
        let ack_sub = Subscription::new(ack_handle, ack_subject, 0, None, None);
        self.broker.add_subscription(&ack_sub);

        let result = self
            .run(
                &mut session,
                &connect,
                &kick,
                &mut ack_rx,
                &mut reader,
                &mut writer,
                rbuf,
                wbuf,
            )
            .await;
        self.broker.remove_subscription(&ack_sub);
        if let Err(MqttError::Codec(CodecError::TooLarge(size))) = &result {
            warn!(
                "Disconnecting MQTT client {:?}: it sent a packet of {size} bytes, more than the {} allowed",
                connect.client_id, self.max_packet
            );
        }

        let graceful = matches!(result, Ok(true));
        if !graceful {
            if let Some((will, subject)) = will {
                self.route(&will, subject, session.handle.id, None, None);
            }
        }
        self.release(&connect, conn, session);
        result.map(|_| ())
    }

    /// Serves a connected client; returns `true` if it sent DISCONNECT
    #[allow(clippy::too_many_arguments)]
    async fn run<R, W>(
        self: &Arc<Self>,
        session: &mut Session,
        connect: &Connect,
        kick: &CancellationToken,
        store_acks: &mut mpsc::Receiver<Outbound>,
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
        let mut commit: Option<tokio::task::JoinHandle<()>> = None;
        let mut committing_below = 0;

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
                    let mut disconnect = false;
                    while let Some(packet) = codec::decode(&mut rbuf, self.max_packet)? {
                        if self.handle(packet, session, &mut wbuf)? {
                            disconnect = true;
                            break;
                        }
                    }
                    // Read no more until the subscribers have room
                    if !session.blocked.is_empty() {
                        for blocked in std::mem::take(&mut session.blocked) {
                            blocked.wait().await;
                        }
                        if connect.keep_alive > 0 {
                            deadline.as_mut().reset(tokio::time::Instant::now() + keep_alive);
                        }
                    }
                    if std::mem::take(&mut session.save_now) {
                        self.save().await;
                    }
                    if disconnect {
                        if let Some(running) = commit.take() {
                            let _ = running.await;
                        }
                        if session.commit_now {
                            self.commit_logs().await;
                        }
                        session.committed_below = session.next_ack;
                        session.flush_acks(&mut wbuf);
                        writer.write_all(&wbuf).await?;
                        return Ok(true);
                    }
                    if rbuf.is_empty() && rbuf.capacity() > SHRINK_ABOVE {
                        rbuf = BytesMut::with_capacity(READ_BUFFER);
                    }
                }
                _ = async { commit.as_mut().expect("checked").await }, if commit.is_some() => {
                    commit = None;
                    session.committed_below = committing_below;
                }
                Some(ack) = store_acks.recv() => {
                    session.stored(&ack);
                    while let Ok(ack) = store_acks.try_recv() {
                        session.stored(&ack);
                    }
                }
                Some(out) = session.rx.recv(), if room => {
                    session.deliver(out, &mut wbuf);
                    while wbuf.len() < 64 * 1024 && session.inflight.len() < MAX_INFLIGHT {
                        let Ok(out) = session.rx.try_recv() else { break };
                        session.deliver(out, &mut wbuf);
                    }
                    if session.rx.is_empty() {
                        session.handle.caught_up();
                    }
                }
                _ = &mut deadline, if connect.keep_alive > 0 => return Err(MqttError::KeepAlive),
                _ = kick.cancelled() => return Err(MqttError::TakenOver),
                _ = self.stopping.cancelled() => return Ok(true),
            }
            // What the client published is queued for persistent sessions,
            // or retained, before it is acknowledged. The connection keeps
            // reading while a sync runs, and the next sync covers what
            // arrived meanwhile.
            if session.commit_now && commit.is_none() {
                session.commit_now = false;
                committing_below = session.next_ack;
                if self.sync_always {
                    commit = Some(tokio::spawn(self.commit_logs()));
                } else {
                    self.commit_logs().await;
                    session.committed_below = committing_below;
                }
            }
            session.pump(&mut wbuf);
            session.flush_acks(&mut wbuf);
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
                let subject = topic::topic_to_subject(&publish.topic).inspect_err(|e| {
                    warn!(
                        "Disconnecting MQTT client {}: invalid publish topic {:?}: {e}",
                        session.client_id,
                        String::from_utf8_lossy(&publish.topic)
                    )
                })?;
                // MQTT 3.1.1 cannot refuse a publish: like mosquitto, the
                // broker acknowledges it and drops it.
                let allowed = may_publish(&session.user, &subject);
                if !allowed {
                    debug!("Dropping a publish to {subject:?}: not allowed");
                }
                let from = session.handle.id;
                match publish.qos {
                    0 => {
                        if allowed {
                            let writes = self.log_writes();
                            self.route(&publish, subject, from, None, Some(&mut session.blocked));
                            // A retained message: written out soon, though not acknowledged
                            session.commit_now |= self.log_writes() != writes;
                        }
                    }
                    qos => {
                        // QoS 2 is routed once; a resent duplicate is only acknowledged.
                        let first = qos == 1 || session.incoming_qos2.insert(publish.pid);
                        let writes = self.log_writes();
                        let n = session.next_ack;
                        session.next_ack += 1;
                        let ack_subject = Bytes::from(format!(
                            "{}{n}",
                            String::from_utf8_lossy(&session.ack_prefix)
                        ));
                        // Acknowledged once a stream has stored it, if one does.
                        let waits = allowed
                            && first
                            && self.route(
                                &publish,
                                subject,
                                from,
                                Some(ack_subject),
                                Some(&mut session.blocked),
                            );
                        let journaled = self.log_writes() != writes;
                        session.commit_now |= journaled;
                        session.acks.push_back(PendingAck {
                            n,
                            pid: publish.pid,
                            reply: if qos == 1 {
                                Reply::PubAck
                            } else {
                                Reply::PubRec
                            },
                            ready: !waits,
                            journaled,
                        });
                    }
                }
            }
            Packet::PubAck(pid) | Packet::PubComp(pid) => {
                let seq = match session.inflight.remove(&pid) {
                    Some(Inflight::Sent(m)) => m.seq,
                    Some(Inflight::Released(seq)) => seq,
                    None => 0,
                };
                session.forget(seq);
            }
            Packet::PubRec(pid) => {
                if let Some(state) = session.inflight.get_mut(&pid) {
                    if let Inflight::Sent(m) = state {
                        *state = Inflight::Released(m.seq);
                    }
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
                        Err(e @ TopicError::NatsWildcard) => {
                            warn!("Refusing subscription to {filter:?}: {e}");
                            codes.push(codec::SUBACK_FAILURE);
                        }
                        Err(e) => {
                            debug!("Refusing subscription to {filter:?}: {e}");
                            codes.push(codec::SUBACK_FAILURE);
                        }
                    }
                }
                codec::encode_suback(wbuf, pid, &codes);
                self.set_persistent_filters(session);
                session.save_now |= session.persistent && self.state_file.is_some();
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
                session.save_now |= session.persistent && self.state_file.is_some();
            }
            Packet::PingReq => codec::encode_pingresp(wbuf),
            Packet::Disconnect => return Ok(true),
        }
        Ok(false)
    }

    /// Publishes an MQTT message (or will) to MQTT and NATS subscribers;
    /// returns whether a store ack will be sent to `store_ack`
    fn route(
        &self,
        publish: &Publish,
        subject: Bytes,
        from: u64,
        store_ack: Option<Bytes>,
        blocked: Option<&mut Vec<Blocked>>,
    ) -> bool {
        if publish.retain {
            let mut retained = self.retained.lock().unwrap();
            retained.set(subject.clone(), publish.payload.clone(), publish.qos);
            if retained.log().is_none() {
                self.mark_dirty();
            }
        }
        let msg = Message {
            subject,
            reply: None,
            headers: None,
            payload: publish.payload.clone(),
        };
        self.broker
            .publish_and_store(msg, from, false, publish.qos, store_ack, blocked)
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
                seq: 0,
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
                        let new = || self.new_session(connect.client_id.clone(), persistent);
                        return match previous {
                            Some(Slot::Offline(session)) if persistent => (*session, true),
                            Some(Slot::Offline(session)) => {
                                session.discard(&self.broker);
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
        // Nobody drains an offline session's queue: drop what does not fit.
        session.handle.set_backpressure(false);
        let mut sessions = self.sessions.lock().unwrap();
        let ours = matches!(
            sessions.get(&connect.client_id),
            Some(Slot::Online { conn: c, .. }) if *c == conn
        );
        if !ours {
            session.discard(&self.broker);
            return;
        }
        let Some(Slot::Online { released, .. }) = sessions.remove(&connect.client_id) else {
            return;
        };
        if connect.clean_session {
            session.discard(&self.broker);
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
    fn new(
        broker: &Broker,
        client_id: String,
        persistent: bool,
        log: Option<Arc<dyn DeliveryLog>>,
    ) -> Session {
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
            log,
            acks: VecDeque::new(),
            next_ack: 0,
            ack_prefix: Bytes::new(),
            save_now: false,
            commit_now: false,
            committed_below: 0,
            blocked: Vec::new(),
        }
    }

    /// The message with this journal sequence is no longer owed
    fn forget(&self, seq: u64) {
        if let (Some(log), true) = (&self.log, seq > 0) {
            log.forget(seq);
        }
    }

    /// Ends the session: removes its subscriptions and what it was owed
    fn discard(mut self, broker: &Broker) {
        self.remove_subscriptions(broker);
        self.rx.close();
        while let Ok(out) = self.rx.try_recv() {
            self.forget(out.seq);
        }
        for m in &self.queued {
            self.forget(m.seq);
        }
        for state in self.inflight.values() {
            self.forget(match state {
                Inflight::Sent(m) => m.seq,
                Inflight::Released(seq) => *seq,
            });
        }
    }

    /// JetStream stored one of the client's publishes
    fn stored(&mut self, ack: &Outbound) {
        let subject = &ack.msg.subject;
        let Some(n) = subject
            .strip_prefix(&self.ack_prefix[..])
            .and_then(|n| std::str::from_utf8(n).ok())
            .and_then(|n| n.parse::<u64>().ok())
        else {
            return;
        };
        if ack.msg.payload.windows(8).any(|w| w == b"\"error\"") {
            // MQTT 3.1.1 has no way to report it; the publish is acknowledged anyway.
            warn!(
                "A stream refused a publish from MQTT client {:?}: {}",
                self.client_id,
                String::from_utf8_lossy(&ack.msg.payload)
            );
        }
        if let Some(pending) = self.acks.iter_mut().find(|a| a.n == n) {
            pending.ready = true;
        }
    }

    /// Sends the acks that are due, in the order the publishes arrived
    fn flush_acks(&mut self, wbuf: &mut BytesMut) {
        let committed_below = self.committed_below;
        while self
            .acks
            .front()
            .is_some_and(|a| a.ready && (!a.journaled || a.n < committed_below))
        {
            if let Some(ack) = self.acks.pop_front() {
                codec::encode_ack(wbuf, ack.reply, ack.pid);
            }
        }
    }

    fn subscribe(&mut self, broker: &Broker, filter: Bytes, subjects: &[Bytes], qos: u8) {
        self.unsubscribe(broker, &filter);
        let subs: Vec<Arc<Subscription>> = subjects
            .iter()
            .map(|s| {
                Subscription::new(
                    self.handle.clone(),
                    s.clone(),
                    qos,
                    self.deny.clone(),
                    self.log.clone(),
                )
            })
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
            self.forget(out.seq);
            return None;
        }
        Some(Outgoing {
            topic: topic::subject_to_topic(subject),
            payload: out.msg.payload.clone(),
            qos: out.qos,
            retain: false,
            seq: out.seq,
        })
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
                Inflight::Released(_) => codec::encode_ack(wbuf, Reply::PubRel, *pid),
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
        let state = Utf8Path::from_path(dir.path()).unwrap().to_owned();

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
    async fn acknowledged_messages_for_offline_sessions_survive_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let state = Utf8Path::from_path(dir.path()).unwrap().to_owned();

        let crashed = start(&state);
        let mut device = TestClient::connect(&crashed, "device", false).await;
        device.read().await;
        device.subscribe(1, "cmd/+", 2).await;
        // Saved before the SUBACK
        assert_eq!(device.read().await, Packet::SubAck(1, vec![2]));
        device.disconnect().await;
        let mut service = TestClient::connect(&crashed, "service", true).await;
        service.read().await;
        for pid in 1..=3 {
            service
                .publish("cmd/restart", &pid.to_string(), 1, false, pid)
                .await;
            assert_eq!(service.read().await, Packet::PubAck(pid));
        }

        // No shutdown: a second broker reads what the first one left.
        let mqtt = start(&state);
        let mut device = TestClient::connect(&mqtt, "device", false).await;
        assert_eq!(device.read().await, Packet::ConnAck(true, 0));
        let mut received = Vec::new();
        for _ in 1..=3 {
            match device.read().await {
                Packet::Publish(topic, payload, 1, false) if topic == "cmd/restart" => {
                    received.push(payload)
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(received, vec!["1", "2", "3"]);
        drop(crashed);
    }

    #[tokio::test]
    async fn a_publisher_waits_for_a_slow_subscriber_instead_of_dropping_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mqtt = start(Utf8Path::from_path(dir.path()).unwrap());
        let mut device = TestClient::connect(&mqtt, "device", true).await;
        device.read().await;
        device.subscribe(1, "t", 0).await;
        assert_eq!(device.read().await, Packet::SubAck(1, vec![0]));
        let mut service = TestClient::connect(&mqtt, "service", true).await;
        service.read().await;

        // Far more than the session queue and the pipe hold, while the
        // device reads nothing
        let n = SESSION_QUEUE + 2_000;
        let payload = |i: usize| format!("{i:0100}");
        let publisher = tokio::spawn(async move {
            for i in 0..n {
                service.publish("t", &payload(i), 0, false, 0).await;
            }
            service
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        for i in 0..n {
            assert_eq!(
                device.read().await,
                Packet::Publish("t".into(), payload(i), 0, false)
            );
        }
        publisher.await.unwrap();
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
            Some(Persistence {
                dir: state.to_owned(),
                sync_always: false,
            }),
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
                let security = mqtt.security.clone();
                let _ = mqtt
                    .serve_connection(server, Vec::new(), &security.auth)
                    .await;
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
