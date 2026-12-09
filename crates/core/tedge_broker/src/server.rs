//! Connection handling and message routing
//!
//! Each client connection is served by a single tokio task that reads client
//! operations and writes outbound messages; there is no extra writer task, to
//! keep the memory cost of an idle connection small. Messages are routed by
//! pushing them into the bounded channel of each subscriber's connection task.

use crate::config::BrokerConfig;
use crate::jetstream::api::subject_matches;
use crate::jetstream::JetStream;
use crate::jetstream::Router;
use crate::protocol::encode_msg;
use crate::protocol::ClientOp;
use crate::protocol::ConnectOptions;
use crate::protocol::Message;
use crate::protocol::Parser;
use crate::protocol::ProtocolError;
use crate::protocol::NO_RESPONDERS_HEADER;
use crate::security::certificate_identities;
use crate::security::Authenticator;
use crate::security::Credentials;
use crate::security::Tls;
use crate::security::User;
use crate::sublist::Sublist;
use bytes::Bytes;
use bytes::BytesMut;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

/// Messages queued for one client before it is disconnected as a slow consumer
///
/// The channel allocates its slots lazily, so a large bound costs nothing
/// until a client actually falls behind.
const OUTBOUND_QUEUE: usize = 65_536;

/// Initial size of a connection's read buffer; it grows for large messages
/// and shrinks back once drained, so idle connections stay small
const READ_BUFFER: usize = 512;
const SHRINK_ABOVE: usize = 16 * 1024;

const PING_INTERVAL: Duration = Duration::from_secs(120);
const MAX_PINGS_OUT: u32 = 2;

/// nats-server version reported to clients. Client libraries pick API
/// variants by server version (nats.go needs 2.10 for consumers with several
/// filter subjects), so the broker reports the version whose JetStream API
/// it follows rather than its own.
const COMPATIBLE_NATS_VERSION: &str = "2.11.0";

/// Client id used for messages the broker itself sends
const SERVER_CLIENT_ID: u64 = 0;

pub(crate) struct Broker {
    pub(crate) config: BrokerConfig,
    server_id: String,
    subs: RwLock<Sublist<Subscription>>,
    next_client_id: AtomicU64,
    jetstream: OnceLock<JetStream>,
    tls: Option<Tls>,
    auth: Authenticator,
}

pub(crate) struct Subscription {
    client: Arc<ClientHandle>,
    pub(crate) subject: Bytes,
    queue: Option<Bytes>,
    sid: Bytes,
    /// Highest MQTT QoS the subscriber asked for; NATS subscriptions use 0
    qos: u8,
    /// Subjects the subscriber's user must not receive
    deny: Option<Arc<Vec<Bytes>>>,
    /// Records QoS 1 and 2 deliveries durably (persistent MQTT sessions)
    log: Option<Arc<dyn DeliveryLog>>,
    delivered: AtomicU64,
    /// Auto-unsubscribe after this many messages; 0 means no limit
    max: AtomicU64,
}

impl Subscription {
    /// A plain subscription without queue group or auto-unsubscribe limit
    pub(crate) fn new(
        client: Arc<ClientHandle>,
        subject: Bytes,
        qos: u8,
        deny: Option<Arc<Vec<Bytes>>>,
        log: Option<Arc<dyn DeliveryLog>>,
    ) -> Arc<Self> {
        Arc::new(Subscription {
            client,
            subject,
            queue: None,
            sid: Bytes::new(),
            qos,
            deny,
            log,
            delivered: AtomicU64::new(0),
            max: AtomicU64::new(0),
        })
    }
}

/// Durable record of the QoS 1 and 2 messages owed to a subscriber, written
/// before the publisher is acknowledged
pub(crate) trait DeliveryLog: Send + Sync {
    /// Records a delivery; returns its sequence, or `None` if it failed
    fn record(&self, msg: &Message, qos: u8) -> Option<u64>;

    /// The delivery was acknowledged or dropped
    fn forget(&self, seq: u64);
}

pub(crate) struct ClientHandle {
    pub(crate) id: u64,
    tx: mpsc::Sender<Outbound>,
    echo: AtomicBool,
    closed: CancellationToken,
    /// Drop messages for a full queue instead of disconnecting the client:
    /// what MQTT clients expect, and the only option for offline sessions
    drop_when_full: bool,
}

impl ClientHandle {
    pub(crate) fn new(id: u64, tx: mpsc::Sender<Outbound>, drop_when_full: bool) -> Arc<Self> {
        Arc::new(ClientHandle {
            id,
            tx,
            echo: AtomicBool::new(true),
            closed: CancellationToken::new(),
            drop_when_full,
        })
    }
}

pub(crate) struct Outbound {
    pub(crate) msg: Arc<Message>,
    sid: Bytes,
    /// QoS to deliver an MQTT message with: the lower of the publisher's and
    /// the subscriber's
    pub(crate) qos: u8,
    /// Sequence in the subscription's [DeliveryLog], or 0
    pub(crate) seq: u64,
}

impl Broker {
    /// A broker without TLS or authentication
    #[cfg(test)]
    pub fn new(config: BrokerConfig) -> Arc<Self> {
        Broker::with_security(config, None, Authenticator::open())
    }

    pub fn with_security(config: BrokerConfig, tls: Option<Tls>, auth: Authenticator) -> Arc<Self> {
        Arc::new(Broker {
            config,
            server_id: format!("TEDGE{:016X}", fastrand::u64(..)),
            subs: RwLock::new(Sublist::default()),
            next_client_id: AtomicU64::new(1),
            jetstream: OnceLock::new(),
            tls,
            auth,
        })
    }

    pub fn set_jetstream(&self, jetstream: JetStream) {
        if self.jetstream.set(jetstream).is_err() {
            warn!("JetStream was already started");
        }
    }

    pub fn jetstream(&self) -> Option<&JetStream> {
        self.jetstream.get()
    }

    pub(crate) fn next_client_id(&self) -> u64 {
        self.next_client_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn add_subscription(&self, sub: &Arc<Subscription>) {
        self.subs.write().unwrap().insert(&sub.subject, sub.clone());
    }

    pub(crate) fn remove_subscription(&self, sub: &Arc<Subscription>) {
        self.subs.write().unwrap().remove(&sub.subject, sub);
    }

    pub async fn serve(self: Arc<Self>, listener: TcpListener, shutdown: CancellationToken) {
        info!(
            target: "tedge-broker",
            "Listening for NATS clients on {}",
            listener.local_addr().map_or_else(|e| e.to_string(), |a| a.to_string())
        );
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = shutdown.cancelled() => return,
            };
            match accepted {
                Ok((stream, peer)) => {
                    if let Err(e) = stream.set_nodelay(true) {
                        debug!("Cannot set TCP_NODELAY for {peer}: {e}");
                    }
                    let broker = self.clone();
                    tokio::spawn(async move {
                        broker.serve_socket(stream, peer.to_string()).await;
                    });
                }
                // Typically running out of file descriptors: keep serving the
                // existing clients and retry shortly instead of exiting.
                Err(e) => {
                    warn!("Failed to accept a connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// Serves a TCP client, starting TLS after INFO if it is configured
    async fn serve_socket(self: Arc<Self>, mut stream: TcpStream, peer: String) {
        let id = self.next_client_id();
        let Some(tls) = &self.tls else {
            return self
                .serve_connection(stream, peer, id, true, Vec::new())
                .await;
        };
        // As nats-server: INFO in plain text, then the client starts TLS.
        if let Err(e) = stream.write_all(self.info(id).as_bytes()).await {
            debug!("Client {id} ({peer}) closed: {e}");
            return;
        }
        let stream = match tokio::time::timeout(tls.timeout, tls.acceptor.accept(stream)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                debug!("TLS handshake with {peer} failed: {e}");
                return;
            }
            Err(_) => {
                debug!("TLS handshake with {peer} timed out");
                return;
            }
        };
        let identities = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .map(|cert| certificate_identities(cert))
            .unwrap_or_default();
        self.serve_connection(stream, peer, id, false, identities)
            .await
    }

    pub async fn serve_connection<S>(
        self: Arc<Self>,
        stream: S,
        peer: String,
        id: u64,
        send_info: bool,
        certificate: Vec<String>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE);
        let client = ClientHandle::new(id, tx, false);
        let mut conn = Connection {
            broker: self.clone(),
            client: client.clone(),
            options: ConnectOptions::default(),
            subs: HashMap::new(),
            rx,
            pings_out: 0,
            authenticated: !self.auth.required(),
            user: None,
            deny: None,
            certificate,
        };
        debug!("Client {id} connected from {peer}");
        match conn.run(stream, send_info).await {
            Ok(()) => debug!("Client {id} ({peer}) disconnected"),
            Err(e) => debug!("Client {id} ({peer}) closed: {e}"),
        }
        conn.remove_all_subscriptions();
    }

    /// Routes a message; `qos` is the MQTT QoS it was published with (0 for NATS)
    pub(crate) fn publish(&self, msg: Message, from: u64, from_wants_no_responders: bool, qos: u8) {
        self.publish_and_store(msg, from, from_wants_no_responders, qos, None);
    }

    /// Routes a message, and asks JetStream to send its publish ack to
    /// `store_ack` (instead of the message's own reply subject) if a stream
    /// stores it; returns whether such an ack will come
    pub(crate) fn publish_and_store(
        &self,
        msg: Message,
        from: u64,
        from_wants_no_responders: bool,
        qos: u8,
        store_ack: Option<Bytes>,
    ) -> bool {
        // JetStream answers API requests and acks, and stores messages on
        // stream subjects; for no-responders it counts as a subscriber.
        let mut claimed = false;
        let mut acked = false;
        if let Some(js) = self.jetstream.get() {
            if js.claims(&msg.subject) {
                let mut stored = msg.clone();
                let wants_ack = store_ack.is_some();
                if wants_ack {
                    stored.reply = store_ack;
                }
                acked = js.submit(stored) && wants_ack && stored_ack_expected(&msg.subject);
                claimed = true;
            }
        }
        let subject = msg.subject.clone();
        let reply = msg.reply.clone();
        let delivered = self.fan_out(&subject, Arc::new(msg), from, qos) + usize::from(claimed);

        if delivered == 0 && from_wants_no_responders {
            if let Some(reply) = reply {
                self.send_no_responders(reply, from);
            }
        }
        acked
    }

    /// Delivers `msg` to the subscribers of `route`, which is usually but not
    /// always the message's own subject; returns how many got it
    fn fan_out(&self, route: &[u8], msg: Arc<Message>, from: u64, qos: u8) -> usize {
        let matches = self.subs.read().unwrap().matches(route);
        let mut delivered = 0usize;
        let mut groups: HashMap<&Bytes, Vec<&Arc<Subscription>>> = HashMap::new();

        for sub in &matches {
            if sub.client.id == from && !sub.client.echo.load(Ordering::Relaxed) {
                continue;
            }
            match &sub.queue {
                Some(queue) => groups.entry(queue).or_default().push(sub),
                None => delivered += usize::from(self.deliver(sub, &msg, qos)),
            }
        }
        for members in groups.values() {
            // One member of each queue group gets the message. Picking at
            // random spreads the load without shared counters.
            let start = fastrand::usize(..members.len());
            let rotated = members[start..].iter().chain(&members[..start]);
            for sub in rotated {
                if self.deliver(sub, &msg, qos) {
                    delivered += 1;
                    break;
                }
            }
        }
        delivered
    }

    /// Tells a requester that nobody is subscribed to the request subject
    fn send_no_responders(&self, reply: Bytes, to: u64) {
        let status = Arc::new(Message {
            subject: reply,
            reply: None,
            headers: Some(Bytes::from_static(NO_RESPONDERS_HEADER)),
            payload: Bytes::new(),
        });
        let matches = self.subs.read().unwrap().matches(&status.subject);
        for sub in matches.iter().filter(|s| s.client.id == to) {
            self.deliver(sub, &status, 0);
        }
    }

    /// Queues `msg` for one subscription; returns whether it was queued
    fn deliver(&self, sub: &Arc<Subscription>, msg: &Arc<Message>, qos: u8) -> bool {
        if let Some(deny) = &sub.deny {
            if deny.iter().any(|d| subject_matches(d, &msg.subject)) {
                return false;
            }
        }
        let max = sub.max.load(Ordering::Relaxed);
        if max > 0 {
            let n = sub.delivered.fetch_add(1, Ordering::Relaxed) + 1;
            if n > max {
                return false;
            }
            if n == max {
                self.subs.write().unwrap().remove(&sub.subject, sub);
            }
        }
        let qos = qos.min(sub.qos);
        let seq = match &sub.log {
            Some(log) if qos > 0 => log.record(msg, qos).unwrap_or(0),
            _ => 0,
        };
        let out = Outbound {
            msg: msg.clone(),
            sid: sub.sid.clone(),
            qos,
            seq,
        };
        let forget = || {
            if let (Some(log), true) = (&sub.log, seq > 0) {
                log.forget(seq);
            }
        };
        match sub.client.tx.try_send(out) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) if sub.client.drop_when_full => {
                debug!(
                    "Queue of client {} is full; dropping a message",
                    sub.client.id
                );
                forget();
                false
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(
                    "Client {} is a slow consumer ({OUTBOUND_QUEUE} messages pending); disconnecting",
                    sub.client.id
                );
                sub.client.closed.cancel();
                false
            }
            // The connection is closing; its subscriptions are being removed.
            Err(mpsc::error::TrySendError::Closed(_)) => {
                forget();
                false
            }
        }
    }

    fn info(&self, client_id: u64) -> String {
        let info = serde_json::json!({
            "server_id": self.server_id,
            "server_name": self.config.server_name,
            "version": COMPATIBLE_NATS_VERSION,
            "tedge_version": env!("CARGO_PKG_VERSION"),
            "proto": 1,
            "jetstream": self.jetstream.get().is_some(),
            "host": self.config.listen.ip().to_string(),
            "port": self.config.listen.port(),
            "headers": true,
            "auth_required": self.auth.required(),
            "tls_required": self.tls.is_some(),
            "tls_verify": self.tls.as_ref().is_some_and(|t| t.verify),
            "max_payload": self.config.max_payload,
            "client_id": client_id,
        });
        format!("INFO {info}\r\n")
    }
}

impl Router for Broker {
    fn route(&self, to: &[u8], msg: Message) -> usize {
        self.fan_out(to, Arc::new(msg), SERVER_CLIENT_ID, 0)
    }

    fn has_interest(&self, subject: &[u8]) -> bool {
        !self.subs.read().unwrap().matches(subject).is_empty()
    }
}

struct Connection {
    broker: Arc<Broker>,
    client: Arc<ClientHandle>,
    options: ConnectOptions,
    subs: HashMap<Bytes, Arc<Subscription>>,
    rx: mpsc::Receiver<Outbound>,
    pings_out: u32,
    /// Set by a CONNECT with valid credentials (or at once, without authorization)
    authenticated: bool,
    /// `None` means no permission restrictions
    user: Option<Arc<User>>,
    /// Subjects the user may not receive, given to its subscriptions
    deny: Option<Arc<Vec<Bytes>>>,
    /// Names from the client certificate, for `verify_and_map`
    certificate: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
enum ConnectionError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("Stale Connection")]
    Stale,

    #[error("Slow Consumer")]
    SlowConsumer,

    #[error("Authorization Violation")]
    Authorization,

    #[error("Authentication Timeout")]
    AuthenticationTimeout,
}

impl Connection {
    async fn run<S>(&mut self, stream: S, send_info: bool) -> Result<(), ConnectionError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let parser = Parser {
            max_payload: self.broker.config.max_payload,
        };
        let mut rbuf = BytesMut::with_capacity(READ_BUFFER);
        let mut wbuf = BytesMut::new();
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);

        if send_info {
            writer
                .write_all(self.broker.info(self.client.id).as_bytes())
                .await?;
        }
        let auth_deadline = tokio::time::sleep(self.broker.auth.timeout);
        tokio::pin!(auth_deadline);

        let result = loop {
            if rbuf.capacity() - rbuf.len() < READ_BUFFER / 2 {
                rbuf.reserve(READ_BUFFER.max(rbuf.len()));
            }
            tokio::select! {
                read = reader.read_buf(&mut rbuf) => {
                    if read? == 0 {
                        break Ok(());
                    }
                    if let Err(e) = self.process(&parser, &mut rbuf, &mut wbuf) {
                        wbuf.extend_from_slice(format!("-ERR '{e}'\r\n").as_bytes());
                        break Err(e);
                    }
                    if rbuf.is_empty() && rbuf.capacity() > SHRINK_ABOVE {
                        rbuf = BytesMut::with_capacity(READ_BUFFER);
                    }
                }
                Some(out) = self.rx.recv() => {
                    encode_msg(&mut wbuf, &out.msg, &out.sid);
                    // Batch whatever else is already queued into the same write.
                    while wbuf.len() < 64 * 1024 {
                        let Ok(out) = self.rx.try_recv() else { break };
                        encode_msg(&mut wbuf, &out.msg, &out.sid);
                    }
                }
                _ = ping.tick() => {
                    if self.pings_out >= MAX_PINGS_OUT {
                        wbuf.extend_from_slice(b"-ERR 'Stale Connection'\r\n");
                        break Err(ConnectionError::Stale);
                    }
                    self.pings_out += 1;
                    wbuf.extend_from_slice(b"PING\r\n");
                }
                _ = self.client.closed.cancelled() => {
                    wbuf.extend_from_slice(b"-ERR 'Slow Consumer'\r\n");
                    break Err(ConnectionError::SlowConsumer);
                }
                _ = &mut auth_deadline, if !self.authenticated => {
                    wbuf.extend_from_slice(b"-ERR 'Authentication Timeout'\r\n");
                    break Err(ConnectionError::AuthenticationTimeout);
                }
            }
            if !wbuf.is_empty() {
                writer.write_all(&wbuf).await?;
                wbuf.clear();
                if wbuf.capacity() > SHRINK_ABOVE {
                    wbuf = BytesMut::new();
                }
            }
        };

        // Best effort: tell the client why it is being disconnected.
        if !wbuf.is_empty() {
            if let Err(e) = writer.write_all(&wbuf).await {
                debug!(
                    "Could not send the final error to client {}: {e}",
                    self.client.id
                );
            }
        }
        result
    }

    fn process(
        &mut self,
        parser: &Parser,
        rbuf: &mut BytesMut,
        wbuf: &mut BytesMut,
    ) -> Result<(), ConnectionError> {
        while let Some(op) = parser.parse(rbuf)? {
            if !self.authenticated && !matches!(op, ClientOp::Connect(_)) {
                return Err(ConnectionError::Authorization);
            }
            let ok = self.options.verbose && !matches!(op, ClientOp::Ping | ClientOp::Pong);
            match op {
                ClientOp::Connect(options) => {
                    self.authenticate(&options)?;
                    self.client.echo.store(options.echo, Ordering::Relaxed);
                    if let Some(name) = &options.name {
                        debug!("Client {} is {name:?}", self.client.id);
                    }
                    self.options = options;
                }
                ClientOp::Ping => {
                    // Clients flush with PING and expect every message already
                    // routed to them, including their own publishes, to arrive
                    // before the PONG.
                    while let Ok(out) = self.rx.try_recv() {
                        encode_msg(wbuf, &out.msg, &out.sid);
                    }
                    wbuf.extend_from_slice(b"PONG\r\n");
                }
                ClientOp::Pong => self.pings_out = 0,
                ClientOp::Pub(msg) if !self.may_publish(&msg.subject) => {
                    wbuf.extend_from_slice(
                        format!(
                            "-ERR 'Permissions Violation for Publish to \"{}\"'\r\n",
                            String::from_utf8_lossy(&msg.subject)
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                ClientOp::Pub(msg) => {
                    let no_responders = self.options.no_responders && self.options.headers;
                    self.broker.publish(msg, self.client.id, no_responders, 0);
                }
                ClientOp::Sub { subject, .. } if !self.may_subscribe(&subject) => {
                    wbuf.extend_from_slice(
                        format!(
                            "-ERR 'Permissions Violation for Subscription to \"{}\"'\r\n",
                            String::from_utf8_lossy(&subject)
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                ClientOp::Sub {
                    subject,
                    queue,
                    sid,
                } => self.subscribe(subject, queue, sid),
                ClientOp::Unsub { sid, max } => self.unsubscribe(&sid, max),
            }
            if ok {
                wbuf.extend_from_slice(b"+OK\r\n");
            }
        }
        Ok(())
    }

    fn authenticate(&mut self, options: &ConnectOptions) -> Result<(), ConnectionError> {
        if !self.broker.auth.required() {
            return Ok(());
        }
        let creds = Credentials {
            user: options.user.as_deref(),
            password: options.pass.as_ref().map(|s| s.0.as_str()),
            token: options.auth_token.as_ref().map(|s| s.0.as_str()),
            certificate: &self.certificate,
        };
        match self.broker.auth.authenticate(&creds) {
            Ok(user) => {
                self.deny = user.as_ref().and_then(|u| deny_list(u));
                if let Some(user) = &user {
                    debug!("Client {} authenticated as {:?}", self.client.id, user.name);
                }
                self.user = user;
                self.authenticated = true;
                Ok(())
            }
            Err(_) => {
                info!(
                    "Client {} failed to authenticate as {:?}",
                    self.client.id,
                    options.user.as_deref().unwrap_or_default()
                );
                Err(ConnectionError::Authorization)
            }
        }
    }

    fn may_publish(&self, subject: &[u8]) -> bool {
        self.user.as_ref().is_none_or(|u| u.may_publish(subject))
    }

    fn may_subscribe(&self, subject: &[u8]) -> bool {
        self.user.as_ref().is_none_or(|u| u.may_subscribe(subject))
    }

    fn subscribe(&mut self, subject: Bytes, queue: Option<Bytes>, sid: Bytes) {
        let sub = Arc::new(Subscription {
            client: self.client.clone(),
            subject: subject.clone(),
            queue,
            sid: sid.clone(),
            qos: 0,
            deny: self.deny.clone(),
            log: None,
            delivered: AtomicU64::new(0),
            max: AtomicU64::new(0),
        });
        self.broker
            .subs
            .write()
            .unwrap()
            .insert(&subject, sub.clone());
        // A client reusing a sid replaces its earlier subscription.
        if let Some(old) = self.subs.insert(sid, sub) {
            self.broker.subs.write().unwrap().remove(&old.subject, &old);
        }
    }

    fn unsubscribe(&mut self, sid: &Bytes, max: Option<u64>) {
        let Some(sub) = self.subs.get(sid) else {
            return;
        };
        if let Some(max) = max {
            if sub.delivered.load(Ordering::Relaxed) < max {
                sub.max.store(max, Ordering::Relaxed);
                return;
            }
        }
        if let Some(sub) = self.subs.remove(sid) {
            self.broker.subs.write().unwrap().remove(&sub.subject, &sub);
        }
    }

    fn remove_all_subscriptions(&mut self) {
        let mut index = self.broker.subs.write().unwrap();
        for (_, sub) in self.subs.drain() {
            index.remove(&sub.subject, &sub);
        }
    }
}

/// Whether JetStream answers a message on this subject with a publish ack
/// (API requests and consumer acks are claimed too, but answered otherwise)
fn stored_ack_expected(subject: &[u8]) -> bool {
    !subject.starts_with(b"$JS.")
}

/// Subjects a user must not receive, if any
pub(crate) fn deny_list(user: &User) -> Option<Arc<Vec<Bytes>>> {
    let deny = user.subscribe_deny();
    (!deny.is_empty()).then(|| Arc::new(deny.iter().map(|d| Bytes::from(d.clone())).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;
    use tokio::io::AsyncBufReadExt;
    use tokio::io::BufReader;
    use tokio::io::DuplexStream;
    use tokio::time::timeout;

    #[tokio::test]
    async fn delivers_a_message_to_a_matching_subscriber() {
        let broker = Broker::new(BrokerConfig::default());
        let mut sub = TestClient::connect(&broker).await;
        let mut publisher = TestClient::connect(&broker).await;

        sub.send("SUB te.*.m 1\r\nPING\r\n").await;
        sub.expect("PONG").await;
        publisher.send("PUB te.main.m 2\r\n42\r\n").await;

        sub.expect("MSG te.main.m 1 2").await;
        sub.expect("42").await;
    }

    #[tokio::test]
    async fn delivers_each_message_to_one_member_of_a_queue_group() {
        let broker = Broker::new(BrokerConfig::default());
        let mut receivers = Vec::new();
        for id in 1..=3 {
            let (sub, rx) = subscription(id, "jobs.*", Some("workers"));
            broker
                .subs
                .write()
                .unwrap()
                .insert(&sub.subject.clone(), sub);
            receivers.push(rx);
        }
        let (plain, mut plain_rx) = subscription(4, "jobs.>", None);
        broker
            .subs
            .write()
            .unwrap()
            .insert(&plain.subject.clone(), plain);

        for _ in 0..10 {
            broker.publish(message("jobs.backup"), 99, false, 0);
        }

        let to_group: usize = receivers.iter_mut().map(drain).sum();
        assert_eq!(to_group, 10);
        assert_eq!(drain(&mut plain_rx), 10);
    }

    #[tokio::test]
    async fn answers_a_request_without_responders_with_status_503() {
        let broker = Broker::new(BrokerConfig::default());
        let mut client = TestClient::connect(&broker).await;
        client
            .send("CONNECT {\"headers\":true,\"no_responders\":true}\r\nSUB _INBOX.x.* 1\r\nPUB svc _INBOX.x.1 0\r\n\r\n")
            .await;
        client.expect("HMSG _INBOX.x.1 1 16 16").await;
        client.expect("NATS/1.0 503").await;
    }

    #[tokio::test]
    async fn stops_delivering_after_the_auto_unsubscribe_limit() {
        let broker = Broker::new(BrokerConfig::default());
        let mut client = TestClient::connect(&broker).await;
        client
            .send("SUB a 1\r\nUNSUB 1 1\r\nPUB a 1\r\nx\r\nPUB a 1\r\ny\r\nPING\r\n")
            .await;
        client.expect("MSG a 1 1").await;
        client.expect("x").await;
        client.expect("PONG").await;
        assert_eq!(broker.subs.read().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn replies_with_an_error_to_an_unknown_operation() {
        let broker = Broker::new(BrokerConfig::default());
        let mut client = TestClient::connect(&broker).await;
        client.send("HELLO\r\n").await;
        client.expect("-ERR 'Unknown Protocol Operation'").await;
    }

    #[tokio::test]
    async fn removes_subscriptions_when_a_client_disconnects() {
        let broker = Broker::new(BrokerConfig::default());
        let mut client = TestClient::connect(&broker).await;
        client.send("SUB a 1\r\nSUB b 2\r\nPING\r\n").await;
        client.expect("PONG").await;
        assert_eq!(broker.subs.read().unwrap().len(), 2);

        let TestClient {
            reader,
            writer,
            task,
        } = client;
        drop((reader, writer));
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(broker.subs.read().unwrap().len(), 0);
    }

    struct TestClient {
        reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
        writer: tokio::io::WriteHalf<DuplexStream>,
        task: tokio::task::JoinHandle<()>,
    }

    impl TestClient {
        async fn connect(broker: &Arc<Broker>) -> TestClient {
            let (client, server) = duplex(64 * 1024);
            let id = broker.next_client_id();
            let task = tokio::spawn(broker.clone().serve_connection(
                server,
                "test".into(),
                id,
                true,
                Vec::new(),
            ));
            let (reader, writer) = tokio::io::split(client);
            let mut client = TestClient {
                reader: BufReader::new(reader),
                writer,
                task,
            };
            let info = client.line().await;
            assert!(info.starts_with("INFO {"), "{info}");
            client
        }

        async fn send(&mut self, data: &str) {
            self.writer.write_all(data.as_bytes()).await.unwrap();
        }

        async fn expect(&mut self, want: &str) {
            assert_eq!(self.line().await, want);
        }

        async fn line(&mut self) -> String {
            let mut line = String::new();
            timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
                .await
                .expect("timed out waiting for a line from the broker")
                .unwrap();
            line.trim_end().to_string()
        }
    }

    fn subscription(
        client_id: u64,
        subject: &'static str,
        queue: Option<&'static str>,
    ) -> (Arc<Subscription>, mpsc::Receiver<Outbound>) {
        let (tx, rx) = mpsc::channel(16);
        let client = ClientHandle::new(client_id, tx, false);
        let sub = Arc::new(Subscription {
            client,
            subject: Bytes::from_static(subject.as_bytes()),
            queue: queue.map(|q| Bytes::from_static(q.as_bytes())),
            sid: Bytes::from_static(b"1"),
            qos: 0,
            deny: None,
            log: None,
            delivered: AtomicU64::new(0),
            max: AtomicU64::new(0),
        });
        (sub, rx)
    }

    fn message(subject: &'static str) -> Message {
        Message {
            subject: Bytes::from_static(subject.as_bytes()),
            reply: None,
            headers: None,
            payload: Bytes::new(),
        }
    }

    fn drain(rx: &mut mpsc::Receiver<Outbound>) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok()).count()
    }
}
