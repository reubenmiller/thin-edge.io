//! MQTT 5.0, 3.1.1 and 3.1 front end
//!
//! MQTT clients share the broker's subscription index with NATS clients:
//! an MQTT topic is a NATS subject with `/` in place of `.` (see [topic]),
//! so MQTT publishes reach NATS subscribers and JetStream streams, and NATS
//! publishes reach MQTT subscribers (at QoS 0, as nats-server does). The
//! MQTT 5 properties of a message travel as NATS headers ([meta]).
//!
//! A session's subscriptions stay in the index while its client is offline;
//! messages for it then wait in the session's bounded queue. With
//! persistence, retained messages ([retained]), the queues of persistent
//! sessions ([journal]) and their subscriptions ([snapshot]) survive a crash.
//!
//! MQTT 3.1.1 and MQTT 5 clients use the same listeners and sessions. An
//! MQTT 3.1.1 session with Clean Session 0 is an MQTT 5 session that never
//! expires; with Clean Session 1, one that expires at once.

mod codec;
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzzing;
mod journal;
mod message_log;
mod meta;
mod retained;
mod snapshot;
mod topic;

use crate::connections;
use crate::connections::Acceptor;
use crate::jetstream::api::subject_matches;
use crate::jetstream::Router;
use crate::protocol::is_internal;
use crate::protocol::is_reserved_reply;
use crate::protocol::Message;
use crate::security::certificate_identities;
use crate::security::expired;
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
use crate::server::ReadSize;
use crate::server::Subscription;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use camino::Utf8PathBuf;
use codec::reason;
use codec::CodecError;
use codec::Connect;
use codec::Packet;
use codec::Properties;
use codec::Publish;
use codec::Reply;
use codec::SubscribeFilter;
use codec::MQTT_5;
use journal::Extra;
use journal::Journal;
use meta::Meta;
use retained::RetainedStore;
use snapshot::SavedFilter;
use snapshot::SavedSession;
use snapshot::Snapshot;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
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
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use topic::TopicError;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;

/// Messages queued for a session (online or offline) before new ones are
/// dropped, unless `max_queued_messages` is set. mosquitto's default is 1000.
pub(crate) const SESSION_QUEUE: usize = 10_000;

/// QoS 1 and 2 messages sent to a client and not yet acknowledged; an MQTT 5
/// client can ask for fewer. mosquitto's `max_inflight_messages` is 20, which
/// makes a busy subscriber wait for its own acknowledgements.
const MAX_INFLIGHT: usize = 100;

/// Topic aliases a client may set, and the most the broker sets for a
/// client, as mosquitto's `max_topic_alias`
const TOPIC_ALIAS_MAXIMUM: u16 = 10;

/// A session expiry interval that never ends
const NEVER: u32 = u32::MAX;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const TAKEOVER_TIMEOUT: Duration = Duration::from_secs(5);
const READ_BUFFER: usize = 512;
const SHRINK_ABOVE: usize = 16 * 1024;
/// Largest packet read from a client before it is let in: room for a will of
/// 64 KiB, the largest there is, and as much again (mosquitto allows 100 kB)
const MAX_CONNECT: usize = 128 * 1024;
/// Publish acks from JetStream waiting to be read, per connection
const STORE_ACK_QUEUE: usize = 65_536;

/// Where retained messages, sessions and the queues of persistent sessions are kept
pub(crate) struct Persistence {
    pub dir: Utf8PathBuf,
    /// A directory in RAM where new records stay until the next sync; see [journal]
    pub recent: Option<Utf8PathBuf>,
    /// `fsync` before acknowledging a publish, as JetStream's `sync_interval: always`
    pub sync_always: bool,
}

pub(crate) struct Mqtt {
    broker: Arc<Broker>,
    retained: Mutex<RetainedStore>,
    sessions: Mutex<HashMap<String, Slot>>,
    /// Subscriptions and expiry of every persistent session, online or
    /// not, so they can be saved without waiting for the client to disconnect
    persistent: Mutex<HashMap<String, (u32, Vec<SavedFilter>)>>,
    /// The largest packet accepted from a client (its remaining length)
    max_packet: usize,
    /// The longest keep alive a client may ask for (mosquitto's `max_keepalive`)
    max_keepalive: Option<u16>,
    /// Messages queued for a session before new ones are dropped
    session_queue: usize,
    /// Bytes queued for a session before new messages are dropped
    session_queue_bytes: usize,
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
    /// How many filters, of any session, ask for Retain As Published
    rap_filters: Arc<AtomicUsize>,
    /// Where received messages are recorded, if anywhere
    message_log: Option<message_log::MessageLog>,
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
    /// Protocol level of the current (or last) connection
    level: u8,
    /// The user of the current connection; `None` means no restrictions
    user: Option<Arc<User>>,
    /// Subjects the user may not receive, given to its subscriptions
    deny: Option<Arc<Vec<Bytes>>>,
    /// Session expiry interval in seconds: 0 ends the session with the
    /// connection, [NEVER] keeps it until a clean start
    expiry: u32,
    /// Kept, and saved, after the client disconnects
    persistent: bool,
    handle: Arc<ClientHandle>,
    rx: mpsc::Receiver<Outbound>,
    /// MQTT topic filter → its options and the subscriptions it maps to
    filters: BTreeMap<Bytes, Filter>,
    /// Sent with QoS 1 or 2 and not yet fully acknowledged
    inflight: BTreeMap<u16, Inflight>,
    /// Waiting for an inflight slot
    queued: VecDeque<Outgoing>,
    /// QoS 2 publishes received and not yet released, to drop duplicates
    incoming_qos2: HashSet<u16>,
    next_pid: u16,
    /// Holds the messages owed to a persistent session
    journal: Option<Arc<Journal>>,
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
    /// QoS 1 and 2 messages the client takes at a time (its Receive Maximum)
    max_inflight: usize,
    /// The largest packet the client takes (its Maximum Packet Size)
    max_packet: usize,
    /// Topic aliases set by the client on this connection
    aliases_in: Vec<Option<Bytes>>,
    /// Topic aliases set for the client on this connection
    aliases_out: Aliases,
    /// The connection that left the session offline, so timers of an
    /// earlier connection leave it alone
    epoch: u64,
    /// When an offline session ends
    expires_at: Option<Instant>,
    /// A will waiting for its delay to pass while the session is offline
    will: Option<Box<Will>>,
}

/// A will message, checked at CONNECT
struct Will {
    publish: Publish,
    subject: Bytes,
    /// The response topic as a NATS subject
    reply: Option<Bytes>,
    /// When it is due, once the connection closed
    at: Option<Instant>,
}

struct PendingAck {
    n: u64,
    pid: u16,
    reply: Reply,
    reason: u8,
    /// No stream stores the message, or one has
    ready: bool,
    /// Routing it added journal records, which must be committed first
    journaled: bool,
}

/// Records in the journal what the subscriptions of one filter of a
/// persistent session deliver
struct SessionLog {
    journal: Arc<Journal>,
    client_id: Bytes,
    sub_id: u32,
    retain_as_published: bool,
}

impl DeliveryLog for SessionLog {
    fn record(&self, msg: &Message, qos: u8) -> Option<u64> {
        let topic = topic::subject_to_topic(&msg.subject);
        let retain = self.retain_as_published && published_retained(msg.headers.as_deref());
        let extra = Extra {
            headers: msg.headers.clone(),
            reply: msg.reply.clone(),
            sub_id: self.sub_id,
        };
        match self
            .journal
            .append_with(&self.client_id, &topic, &msg.payload, qos, retain, &extra)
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

/// A subscription of a session, as asked for in SUBSCRIBE
struct Filter {
    /// The MQTT 5 subscription options byte, with the granted QoS
    options: u8,
    /// Subscription identifier, 0 for none
    sub_id: u32,
    subs: Vec<Arc<Subscription>>,
    /// Counts the filter while it asks for Retain As Published
    _rap: Option<RapFilter>,
}

/// One filter that asks for Retain As Published, counted while it exists
struct RapFilter(Arc<AtomicUsize>);

impl RapFilter {
    fn new(count: &Arc<AtomicUsize>) -> RapFilter {
        count.fetch_add(1, Ordering::Relaxed);
        RapFilter(count.clone())
    }
}

impl Drop for RapFilter {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What SUBSCRIBE asks for one filter
struct FilterRequest {
    options: u8,
    sub_id: u32,
}

impl FilterRequest {
    fn new(f: &SubscribeFilter, qos: u8, sub_id: u32) -> FilterRequest {
        FilterRequest {
            options: qos
                | (u8::from(f.no_local) << 2)
                | (u8::from(f.retain_as_published) << 3)
                | (f.retain_handling << 4),
            sub_id,
        }
    }

    fn no_local(&self) -> bool {
        self.options & 4 != 0
    }

    fn retain_as_published(&self) -> bool {
        self.options & 8 != 0
    }
}

/// The sid given to the broker's subscriptions of a filter: Retain As
/// Published and the subscription identifier, read back by [read_sid]
fn sid(retain_as_published: bool, sub_id: u32) -> Bytes {
    if !retain_as_published && sub_id == 0 {
        return Bytes::new();
    }
    let mut sid = Vec::with_capacity(5);
    sid.put_u8(u8::from(retain_as_published));
    sid.put_u32(sub_id);
    Bytes::from(sid)
}

fn read_sid(sid: &[u8]) -> (bool, u32) {
    match sid {
        [rap, id @ ..] if id.len() == 4 => {
            (*rap == 1, u32::from_be_bytes([id[0], id[1], id[2], id[3]]))
        }
        _ => (false, 0),
    }
}

/// Splits `$share/<group>/<filter>` into group and filter; a malformed
/// share is an error
fn shared(filter: &Bytes) -> Result<(Option<Bytes>, Bytes), TopicError> {
    let Some(rest) = filter.strip_prefix(b"$share/") else {
        return Ok((None, filter.clone()));
    };
    let Some(slash) = rest.iter().position(|b| *b == b'/') else {
        return Err(TopicError::InvalidWildcard);
    };
    let group = &rest[..slash];
    let inner = &rest[slash + 1..];
    if group.is_empty()
        || inner.is_empty()
        || group
            .iter()
            .any(|b| matches!(b, b'+' | b'#' | b'.' | b'*' | b'>'))
    {
        return Err(TopicError::InvalidWildcard);
    }
    Ok((Some(filter.slice_ref(group)), filter.slice_ref(inner)))
}

/// Whether a message's headers say it was published with the retain flag
fn published_retained(headers: Option<&[u8]>) -> bool {
    headers.is_some_and(|h| Meta::parse(h).retain)
}

#[derive(Clone)]
struct Outgoing {
    topic: Bytes,
    payload: Bytes,
    qos: u8,
    retain: bool,
    /// Journal sequence, or 0 if not journaled
    seq: u64,
    /// MQTT 5 properties, response topic and subscription identifier
    extra: Option<Box<Extra>>,
}

impl Outgoing {
    fn expired(&self, now_ms: u64) -> bool {
        self.extra
            .as_ref()
            .and_then(|e| e.headers.as_deref())
            .is_some_and(|h| Meta::parse(h).expired(now_ms))
    }

    /// The properties to send it with to an MQTT 5 client
    fn properties(&self, now_ms: u64) -> Properties {
        let Some(extra) = &self.extra else {
            return Properties::default();
        };
        let mut props = match &extra.headers {
            Some(headers) => Meta::parse(headers).properties(now_ms),
            None => Properties::default(),
        };
        if let Some(reply) = &extra.reply {
            let topic = topic::subject_to_topic(reply);
            if std::str::from_utf8(&topic).is_ok() && topic.len() <= usize::from(u16::MAX) {
                props.response_topic = Some(topic);
            }
        }
        if extra.sub_id > 0 {
            props.subscription_ids.push(extra.sub_id);
        }
        props
    }
}

enum Inflight {
    /// Waiting for PUBACK (QoS 1) or PUBREC (QoS 2)
    Sent(Outgoing),
    /// PUBREL sent, waiting for PUBCOMP; holds the journal sequence
    Released(u64),
}

/// Topic aliases the broker sets for a client: up to `max`, reassigned in turn
#[derive(Default)]
struct Aliases {
    max: u16,
    by_topic: HashMap<Bytes, u16>,
    topics: Vec<Bytes>,
    next: usize,
}

impl Aliases {
    fn new(max: u16) -> Aliases {
        Aliases {
            max,
            ..Aliases::default()
        }
    }

    /// The alias to send a topic with, and whether the client knows it already
    fn pick(&self, topic: &Bytes) -> Option<(u16, bool)> {
        // An alias costs three bytes; short topics are sent as they are.
        if self.max == 0 || topic.len() <= 4 {
            return None;
        }
        if let Some(alias) = self.by_topic.get(topic) {
            return Some((*alias, true));
        }
        if self.topics.len() < usize::from(self.max) {
            return Some((self.topics.len() as u16 + 1, false));
        }
        Some((self.next as u16 + 1, false))
    }

    /// Records that the client was told `alias` stands for `topic`
    fn set(&mut self, topic: &Bytes, alias: u16) {
        let i = usize::from(alias - 1);
        if i == self.topics.len() {
            self.topics.push(topic.clone());
        } else {
            let old = std::mem::replace(&mut self.topics[i], topic.clone());
            self.by_topic.remove(&old);
            self.next = (i + 1) % self.topics.len();
        }
        self.by_topic.insert(topic.clone(), alias);
    }
}

/// How a connection ended without an error
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closed {
    /// DISCONNECT with reason 0: the will is dropped
    Normal,
    /// DISCONNECT with another reason, such as 0x04: the will is published
    WithWill,
    /// The broker is stopping: the session is kept and its will is not published
    Shutdown,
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

    #[error("Protocol error: {0}")]
    Protocol(&'static str),

    #[error("Invalid topic alias {0}")]
    TopicAlias(u16),

    #[error("Keep alive timeout")]
    KeepAlive,

    #[error("Session taken over by a new connection")]
    TakenOver,

    #[error("The JWT it logged in with has expired")]
    AuthenticationExpired,
}

impl MqttError {
    /// The reason code of the DISCONNECT that tells an MQTT 5 client
    fn reason(&self) -> Option<u8> {
        match self {
            MqttError::Io(_) | MqttError::NotConnected => None,
            MqttError::Codec(e) => Some(e.reason()),
            MqttError::Topic(_) => Some(reason::TOPIC_NAME_INVALID),
            MqttError::Protocol(_) => Some(reason::PROTOCOL_ERROR),
            MqttError::TopicAlias(_) => Some(reason::TOPIC_ALIAS_INVALID),
            MqttError::KeepAlive => Some(reason::KEEP_ALIVE_TIMEOUT),
            MqttError::TakenOver => Some(reason::SESSION_TAKEN_OVER),
            MqttError::AuthenticationExpired => Some(reason::NOT_AUTHORIZED),
        }
    }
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
        let max_keepalive = broker.config.mqtt.as_ref().and_then(|m| m.max_keepalive);
        let session_queue = broker
            .config
            .mqtt
            .as_ref()
            .and_then(|m| m.max_queued_messages)
            .unwrap_or(SESSION_QUEUE);
        let session_queue_bytes = broker
            .config
            .mqtt
            .as_ref()
            .and_then(|m| m.max_queued_bytes)
            .unwrap_or(usize::MAX);
        let recent = |name: &str| {
            persistence
                .as_ref()
                .and_then(|p| Some(p.recent.as_ref()?.join(name)))
        };
        let state_file = persistence.as_ref().map(|p| p.dir.join("mqtt.dat"));
        let (journal, owed) = match &persistence {
            Some(p) => {
                match Journal::open(
                    &p.dir.join("mqtt-queue"),
                    recent("mqtt-queue").as_deref(),
                    p.sync_always,
                ) {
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
            Some(p) => RetainedStore::open(
                &p.dir.join("mqtt-retained"),
                recent("mqtt-retained").as_deref(),
                p.sync_always,
            )
            .unwrap_or_else(|e| {
                error!(
                    "Cannot open the retained MQTT messages; saving them periodically instead: {e}"
                );
                RetainedStore::default()
            }),
            None => RetainedStore::default(),
        };
        let logs = journal.iter().chain(retained.log()).cloned().collect();
        let message_log = broker
            .config
            .mqtt
            .as_ref()
            .and_then(|m| m.message_log.clone())
            .and_then(|dir| match message_log::MessageLog::start(dir.clone()) {
                Ok(log) => {
                    info!("Recording received MQTT messages in {dir}");
                    Some(log)
                }
                Err(e) => {
                    error!("Cannot record MQTT messages in {dir}: {e}");
                    None
                }
            });
        let mut mqtt = Mqtt {
            broker,
            retained: Mutex::new(retained),
            sessions: Mutex::new(HashMap::new()),
            persistent: Mutex::new(HashMap::new()),
            max_packet,
            max_keepalive,
            session_queue,
            session_queue_bytes,
            state_file,
            autosave,
            dirty: AtomicBool::new(false),
            stopping: CancellationToken::new(),
            security: Arc::new(Security { tls, auth }),
            journal: None,
            logs,
            sync_always: persistence.as_ref().is_some_and(|p| p.sync_always),
            rap_filters: Arc::new(AtomicUsize::new(0)),
            message_log,
        };
        mqtt.journal = journal;
        if let Some(path) = &mqtt.state_file {
            match Snapshot::load(path) {
                Ok(snapshot) => mqtt.restore(snapshot, owed),
                Err(e) => error!("Cannot read MQTT state from {path}; starting empty: {e}"),
            }
        }
        let mqtt = Arc::new(mqtt);
        // Restored sessions that expire end that long after the restart.
        let expiring: Vec<(String, Instant)> = mqtt
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, slot)| match slot {
                Slot::Offline(s) => s.expires_at.map(|at| (id.clone(), at)),
                Slot::Online { .. } => None,
            })
            .collect();
        for (client_id, at) in expiring {
            mqtt.schedule(client_id, 0, at);
        }
        mqtt
    }

    fn restore(&self, snapshot: Snapshot, mut owed: HashMap<String, Vec<journal::Owed>>) {
        let mut retained = self.retained.lock().unwrap();
        // Retained messages saved by a version without their own log, or
        // while it could not be opened
        if retained.is_empty() {
            for (subject, payload, qos) in snapshot.retained {
                retained.set(subject, payload, qos, None);
            }
        }
        let mut sessions = self.sessions.lock().unwrap();
        let mut persistent = self.persistent.lock().unwrap();
        let count = snapshot.sessions.len();
        let now = Instant::now();
        for saved in snapshot.sessions {
            let mut session = self.new_session(saved.client_id.clone(), true);
            session.expiry = saved.expiry;
            session.expires_at = expires_at(now, saved.expiry);
            for f in &saved.filters {
                let Ok((group, inner)) = shared(&f.filter) else {
                    continue;
                };
                if let Ok(subjects) = topic::filter_to_subjects(&inner) {
                    let request = FilterRequest {
                        options: f.options,
                        sub_id: f.sub_id,
                    };
                    session.subscribe(
                        &self.broker,
                        &self.rap_filters,
                        f.filter.clone(),
                        &subjects,
                        group,
                        request,
                    );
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
                    extra: (m.extra != Extra::default()).then(|| Box::new(m.extra)),
                })
                .collect();
            persistent.insert(saved.client_id.clone(), (saved.expiry, saved.filters));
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
        let journal = self.journal.clone().filter(|_| persistent);
        let (tx, rx) = mpsc::channel(self.session_queue);
        Session {
            client_id,
            level: codec::MQTT_3_1_1,
            user: None,
            deny: None,
            expiry: 0,
            persistent,
            handle: ClientHandle::limited(
                self.broker.next_client_id(),
                tx,
                true,
                self.session_queue_bytes,
            ),
            rx,
            filters: BTreeMap::new(),
            inflight: BTreeMap::new(),
            queued: VecDeque::new(),
            incoming_qos2: HashSet::new(),
            next_pid: 0,
            journal,
            acks: VecDeque::new(),
            next_ack: 0,
            ack_prefix: Bytes::new(),
            save_now: false,
            commit_now: false,
            committed_below: 0,
            blocked: Vec::new(),
            max_inflight: MAX_INFLIGHT,
            max_packet: usize::MAX,
            aliases_in: Vec::new(),
            aliases_out: Aliases::default(),
            epoch: 0,
            expires_at: None,
            will: None,
        }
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
        let persistent = self.persistent.lock().unwrap();
        let mut saved: Vec<SavedSession> = persistent
            .iter()
            .map(|(client_id, (expiry, filters))| SavedSession {
                client_id: client_id.clone(),
                expiry: *expiry,
                filters: filters.clone(),
                queued: Vec::new(),
            })
            .collect();
        // The same state is always the same file, which is then not written again
        saved.sort_by(|a, b| a.client_id.cmp(&b.client_id));
        Snapshot {
            retained,
            sessions: saved,
        }
    }

    /// Whether the state changed since it was last saved
    fn needs_saving(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Syncs what is at least `age` old in the journals, off the async runtime
    async fn sync_journal(&self, age: Duration) {
        for log in &self.logs {
            log.clone().sync(age).await;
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
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while Instant::now() < deadline {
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
        self.sync_journal(Duration::ZERO).await;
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
            .map(|(f, filter)| SavedFilter {
                filter: f.clone(),
                options: filter.options,
                sub_id: filter.sub_id,
            })
            .collect();
        self.persistent
            .lock()
            .unwrap()
            .insert(session.client_id.clone(), (session.expiry, filters));
        self.mark_dirty();
    }

    fn forget_session(&self, client_id: &str) {
        if self.persistent.lock().unwrap().remove(client_id).is_some() {
            self.mark_dirty();
        }
    }

    /// Who may connect to the main listener; MQTT clients on websockets
    /// connect as they would there
    pub(crate) fn auth(&self) -> &Authenticator {
        &self.security.auth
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
        // Records younger than half the interval wait for the next tick, half
        // an interval later: messages in delivery just now stay off the disk,
        // and no record waits longer than the interval.
        let age = self.autosave / 2;
        let mut autosave = tokio::time::interval(age.max(Duration::from_millis(1)));
        let acceptor = Acceptor::new(listener, self.broker.connections(), "an MQTT");
        loop {
            let (stream, peer, admission) = tokio::select! {
                accepted = acceptor.accept() => accepted,
                _ = autosave.tick(), if save && self.state_file.is_some() => {
                    if self.needs_saving() {
                        self.save().await;
                    }
                    self.sync_journal(age).await;
                    continue;
                }
                _ = shutdown.cancelled() => return,
            };
            // Without one, there are too many: the connection is closed
            if let Some(admission) = admission {
                let mqtt = self.clone();
                let security = security.clone();
                tokio::spawn(admission.serve(async move {
                    if let Err(e) = mqtt.serve_socket(stream, &security).await {
                        debug!("MQTT client {peer} closed: {e}");
                    }
                }));
            }
        }
    }

    /// Serves a TCP client, over TLS if it is configured
    async fn serve_socket(
        self: Arc<Self>,
        stream: tokio::net::TcpStream,
        security: &Security,
    ) -> Result<(), MqttError> {
        let peer = stream.peer_addr().ok();
        let Some(tls) = &security.tls else {
            return self
                .serve_connection(stream, peer, Vec::new(), &security.auth)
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
        self.serve_connection(stream, peer, identities, &security.auth)
            .await
    }

    /// Refuses a connection with a CONNACK
    async fn refuse<W: AsyncWrite + Unpin>(
        writer: &mut W,
        level: u8,
        code: u8,
    ) -> Result<(), MqttError> {
        let mut wbuf = BytesMut::new();
        codec::encode_connack(&mut wbuf, level, false, code, &Properties::default());
        writer.write_all(&wbuf).await?;
        writer.flush().await?;
        Ok(())
    }

    /// Serves a client connected over any transport, such as a websocket
    pub(crate) async fn serve_connection<S>(
        self: Arc<Self>,
        stream: S,
        peer: Option<std::net::SocketAddr>,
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
                if let Some(packet) = codec::decode(&mut rbuf, self.max_packet.min(MAX_CONNECT), 0)?
                {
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
        let level = connect.level;
        let v5 = level == MQTT_5;

        if level == 0 {
            return Self::refuse(&mut writer, 0, reason::UNSUPPORTED_PROTOCOL_VERSION).await;
        }
        if connect.props.auth_method.is_some() {
            debug!(
                "Refusing MQTT client {:?}: enhanced authentication is not supported",
                connect.client_id
            );
            return Self::refuse(&mut writer, level, reason::BAD_AUTHENTICATION_METHOD).await;
        }
        let mut props = Properties::default();
        if connect.client_id.is_empty() {
            if !connect.clean_start && !v5 {
                return Self::refuse(&mut writer, level, reason::CLIENT_ID_NOT_VALID).await;
            }
            connect.client_id = format!("tedge-{:016x}", fastrand::u64(..));
            if v5 {
                props.assigned_client_id = Some(connect.client_id.clone());
            }
        }
        let mut keep_alive = connect.keep_alive;
        if let Some(max) = self.max_keepalive {
            if keep_alive == 0 || keep_alive > max {
                if !v5 {
                    // MQTT 3.1.1 cannot tell the client, so it is refused, as by mosquitto.
                    info!(
                        "Refusing MQTT client {:?}: keep alive {keep_alive}s is not within max_keepalive {max}s",
                        connect.client_id
                    );
                    return Self::refuse(&mut writer, level, reason::CLIENT_ID_NOT_VALID).await;
                }
                keep_alive = max;
                props.server_keep_alive = Some(max);
            }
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
                return Self::refuse(&mut writer, level, reason::NOT_AUTHORIZED).await;
            }
        };
        connections::logged_in();
        let will = match connect.will.take() {
            Some(will) => self.check_will(&connect.client_id, &user, will),
            None => None,
        };
        let expiry = match (v5, connect.clean_start) {
            (true, _) => connect.props.session_expiry.unwrap_or(0),
            (false, true) => 0,
            (false, false) => NEVER,
        };

        let conn = self.broker.next_client_id();
        let kick = CancellationToken::new();
        let (mut session, present, ended_will) =
            self.take_session(&connect, conn, &kick, expiry).await;
        if let Some(will) = ended_will {
            self.publish_will(*will, session.handle.id);
        }
        session.deny = user.as_ref().and_then(|u| deny_list(u));
        session.handle.set_backpressure(true);
        session.user = user;
        session.level = level;
        session.expiry = expiry;
        session.persistent = expiry > 0;
        session.max_inflight = connect
            .props
            .receive_maximum
            .map_or(MAX_INFLIGHT, |n| usize::from(n).min(MAX_INFLIGHT));
        session.max_packet = connect
            .props
            .maximum_packet_size
            .map_or(usize::MAX, |n| n as usize);
        session.aliases_in = Vec::new();
        session.aliases_out = Aliases::new(
            connect
                .props
                .topic_alias_maximum
                .unwrap_or(0)
                .min(TOPIC_ALIAS_MAXIMUM),
        );
        self.set_persistent_filters(&session);
        // In the words of mosquitto's connection messages, which scripts look for
        info!(
            "New client connected from {} as {} (p{}, c{}, k{keep_alive}{}).",
            peer.map_or_else(|| "unknown".to_string(), |p| p.to_string()),
            connect.client_id,
            match level {
                3 => 1,
                4 => 2,
                other => other,
            },
            u8::from(connect.clean_start),
            connect
                .username
                .as_ref()
                .map_or(String::new(), |u| format!(", u'{u}'")),
        );
        debug!(
            "MQTT client {:?}: session expiry {expiry}, resumed: {present}",
            connect.client_id
        );
        if v5 {
            props.topic_alias_maximum = Some(TOPIC_ALIAS_MAXIMUM);
            let max_packet = self.max_packet + 2;
            if max_packet < codec::PROTOCOL_MAX_PACKET {
                props.maximum_packet_size = Some(max_packet as u32);
            }
        }
        codec::encode_connack(&mut wbuf, level, present, reason::SUCCESS, &props);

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
                keep_alive,
                &kick,
                &mut ack_rx,
                &mut reader,
                &mut writer,
                rbuf,
                wbuf,
            )
            .await;
        self.broker.remove_subscription(&ack_sub);
        match &result {
            Err(MqttError::Codec(CodecError::TooLarge(size))) => warn!(
                "Disconnecting MQTT client {:?}: it sent a packet of {size} bytes, more than the {} allowed",
                connect.client_id, self.max_packet
            ),
            Err(e @ (MqttError::Protocol(_) | MqttError::TopicAlias(_) | MqttError::Codec(_))) => {
                warn!("Disconnecting MQTT client {:?}: {e}", connect.client_id)
            }
            _ => {}
        }
        // An MQTT 5 client is told why the broker closes the connection.
        let code = match &result {
            Ok(Closed::Shutdown) => Some(reason::SERVER_SHUTTING_DOWN),
            Ok(_) => None,
            Err(e) => e.reason(),
        };
        if let (true, Some(code)) = (v5, code) {
            let mut out = BytesMut::new();
            codec::encode_disconnect(&mut out, code);
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                writer.write_all(&out).await?;
                writer.flush().await
            })
            .await;
        }

        let id = &connect.client_id;
        match &result {
            Ok(Closed::Normal | Closed::WithWill) => {
                info!("Received DISCONNECT from {id}");
                info!("Client {id} disconnected.");
            }
            Ok(Closed::Shutdown) => {}
            Err(MqttError::Io(_) | MqttError::NotConnected) => {
                info!("Client {id} closed its connection.")
            }
            Err(MqttError::KeepAlive) => info!("Client {id} has exceeded timeout, disconnecting."),
            Err(MqttError::TakenOver) => {
                info!("Client {id} already connected, closing old connection.")
            }
            Err(e) => info!("Client {id} disconnected: {e}."),
        }
        let will = match result {
            Ok(Closed::Normal | Closed::Shutdown) => None,
            Ok(Closed::WithWill) | Err(_) => will,
        };
        self.release(&connect.client_id, conn, session, will);
        result.map(|_| ())
    }

    /// The will of a connecting client, if it may publish it
    fn check_will(
        &self,
        client_id: &str,
        user: &Option<Arc<User>>,
        will: Publish,
    ) -> Option<Box<Will>> {
        let reply = match will.props.as_ref().and_then(|p| p.response_topic.as_ref()) {
            Some(topic) => {
                match topic::topic_to_subject(topic) {
                    Ok(subject) => Some(subject),
                    Err(e) => {
                        warn!("Ignoring the will of MQTT client {client_id}: invalid response topic: {e}");
                        return None;
                    }
                }
            }
            None => None,
        };
        match topic::topic_to_subject(&will.topic) {
            Ok(subject) => {
                let subject = self.broker.local_subject(subject);
                if !may_publish(user, &subject, &reply) {
                    warn!("Ignoring the will of MQTT client {client_id}: not allowed to publish to it");
                    return None;
                }
                Some(Box::new(Will {
                    publish: will,
                    subject,
                    reply,
                    at: None,
                }))
            }
            Err(e) => {
                warn!("Ignoring the will of MQTT client {client_id}: {e}");
                None
            }
        }
    }

    fn publish_will(&self, will: Will, from: u64) {
        self.route(&will.publish, will.subject, will.reply, from, None, None);
    }

    /// Publishes a message of the broker itself, as an MQTT client would:
    /// to MQTT and NATS subscribers and streams, and kept if `retain` is set.
    /// `from` is the broker's own client id for these messages.
    #[cfg(feature = "service")]
    pub(crate) fn publish_own(
        &self,
        topic: &str,
        payload: Bytes,
        qos: u8,
        retain: bool,
        from: u64,
    ) -> Result<(), TopicError> {
        let subject = topic::topic_to_subject(topic.as_bytes())?;
        let publish = Publish {
            topic: Bytes::copy_from_slice(topic.as_bytes()),
            payload,
            qos,
            retain,
            dup: false,
            pid: 0,
            props: None,
        };
        self.route(&publish, subject, None, from, None, None);
        Ok(())
    }

    /// Subscribes the broker itself to an MQTT topic filter: the messages
    /// published on it are sent to `client`
    #[cfg(feature = "service")]
    pub(crate) fn subscribe_own(
        &self,
        filter: &str,
        client: &Arc<ClientHandle>,
    ) -> Result<Vec<Arc<Subscription>>, TopicError> {
        let subjects = topic::filter_to_subjects(filter.as_bytes())?;
        Ok(subjects
            .into_iter()
            .map(|subject| {
                let sub = Subscription::new(client.clone(), subject, 0, None, None);
                self.broker.add_subscription(&sub);
                sub
            })
            .collect())
    }

    /// Whether a client, MQTT or NATS, is subscribed to an MQTT topic
    #[cfg(feature = "service")]
    pub(crate) fn has_subscribers(&self, topic: &str) -> bool {
        topic::topic_to_subject(topic.as_bytes())
            .is_ok_and(|subject| self.broker.has_interest(&subject))
    }

    /// The payload retained on an MQTT topic
    #[cfg(test)]
    #[cfg(feature = "service")]
    pub(crate) fn retained_payload(&self, topic: &str) -> Option<Bytes> {
        let subject = topic::topic_to_subject(topic.as_bytes()).ok()?;
        self.retained
            .lock()
            .unwrap()
            .iter()
            .find(|(s, _)| **s == subject)
            .map(|(_, r)| r.payload.clone())
    }

    /// The broker that routes the messages of the MQTT clients
    #[cfg(feature = "service")]
    pub(crate) fn broker(&self) -> &Arc<Broker> {
        &self.broker
    }

    /// Serves a connected client until it disconnects or the connection fails
    #[allow(clippy::too_many_arguments)]
    async fn run<R, W>(
        self: &Arc<Self>,
        session: &mut Session,
        keep_alive: u16,
        kick: &CancellationToken,
        store_acks: &mut mpsc::Receiver<Outbound>,
        reader: &mut R,
        writer: &mut W,
        mut rbuf: BytesMut,
        mut wbuf: BytesMut,
    ) -> Result<Closed, MqttError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        session.resend(&mut wbuf);
        session.pump(&mut wbuf);
        writer.write_all(&wbuf).await?;
        wbuf.clear();

        // The client must send something within 1.5 times its keep alive.
        let keep_alive_timeout = Duration::from_millis(u64::from(keep_alive) * 1500);
        let deadline = tokio::time::sleep(keep_alive_timeout);
        tokio::pin!(deadline);
        let mut commit: Option<tokio::task::JoinHandle<()>> = None;
        let mut committing_below = 0;
        let mut read_size = ReadSize::default();

        loop {
            if rbuf.capacity() - rbuf.len() < read_size.0 / 2 {
                rbuf.reserve(read_size.0.max(rbuf.len()));
            }
            let room = session.inflight.len() < session.max_inflight && session.queued.is_empty();
            tokio::select! {
                read = reader.read_buf(&mut rbuf) => {
                    let read = read?;
                    if read == 0 {
                        return Err(MqttError::Io(std::io::ErrorKind::UnexpectedEof.into()));
                    }
                    read_size.after_read(read);
                    if keep_alive > 0 {
                        deadline.as_mut().reset(Instant::now() + keep_alive_timeout);
                    }
                    let mut closed = None;
                    while let Some(packet) = codec::decode(&mut rbuf, self.max_packet, session.level)? {
                        if let Some(how) = self.handle(packet, session, &mut wbuf)? {
                            closed = Some(how);
                            break;
                        }
                    }
                    // Read no more until the subscribers have room
                    if !session.blocked.is_empty() {
                        for blocked in std::mem::take(&mut session.blocked) {
                            blocked.wait().await;
                        }
                        if keep_alive > 0 {
                            deadline.as_mut().reset(Instant::now() + keep_alive_timeout);
                        }
                    }
                    if std::mem::take(&mut session.save_now) {
                        self.save().await;
                    }
                    if let Some(closed) = closed {
                        if let Some(running) = commit.take() {
                            let _ = running.await;
                        }
                        if session.commit_now {
                            self.commit_logs().await;
                        }
                        session.committed_below = session.next_ack;
                        session.flush_acks(&mut wbuf);
                        writer.write_all(&wbuf).await?;
                        return Ok(closed);
                    }
                    if rbuf.is_empty() && rbuf.capacity() > SHRINK_ABOVE.max(read_size.0) {
                        rbuf = BytesMut::with_capacity(read_size.0);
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
                    session.handle.received(&out);
                    let now = meta::now_ms();
                    session.deliver(out, &mut wbuf, now);
                    while wbuf.len() < 64 * 1024 && session.inflight.len() < session.max_inflight {
                        let Ok(out) = session.rx.try_recv() else { break };
                        session.handle.received(&out);
                        session.deliver(out, &mut wbuf, now);
                    }
                    if session.rx.is_empty() {
                        session.handle.caught_up();
                    }
                }
                _ = &mut deadline, if keep_alive > 0 => return Err(MqttError::KeepAlive),
                _ = kick.cancelled() => return Err(MqttError::TakenOver),
                _ = expired(&session.user) => return Err(MqttError::AuthenticationExpired),
                _ = self.stopping.cancelled() => return Ok(Closed::Shutdown),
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

    /// Handles one packet from the client; returns how the connection
    /// ends for DISCONNECT
    fn handle(
        &self,
        packet: Packet,
        session: &mut Session,
        wbuf: &mut BytesMut,
    ) -> Result<Option<Closed>, MqttError> {
        let level = session.level;
        let v5 = level == MQTT_5;
        match packet {
            Packet::Connect(_) => return Err(MqttError::Protocol("second CONNECT")),
            Packet::Auth => return Err(MqttError::Protocol("AUTH without authentication method")),
            Packet::Publish(publish) => self.handle_publish(publish, session)?,
            Packet::PubAck(ack) | Packet::PubComp(ack) => {
                let seq = match session.inflight.remove(&ack.pid) {
                    Some(Inflight::Sent(m)) => m.seq,
                    Some(Inflight::Released(seq)) => seq,
                    None => 0,
                };
                session.forget(seq);
            }
            Packet::PubRec(ack) => {
                if !session.inflight.contains_key(&ack.pid) {
                    codec::encode_ack(
                        wbuf,
                        level,
                        Reply::PubRel,
                        ack.pid,
                        reason::PACKET_ID_NOT_FOUND,
                    );
                } else if ack.reason >= 0x80 {
                    // An error ends the exchange: no PUBREL.
                    if let Some(Inflight::Sent(m)) = session.inflight.remove(&ack.pid) {
                        session.forget(m.seq);
                    }
                } else {
                    if let Some(state) = session.inflight.get_mut(&ack.pid) {
                        if let Inflight::Sent(m) = state {
                            *state = Inflight::Released(m.seq);
                        }
                    }
                    codec::encode_ack(wbuf, level, Reply::PubRel, ack.pid, reason::SUCCESS);
                }
            }
            Packet::PubRel(ack) => {
                let code = match session.incoming_qos2.remove(&ack.pid) {
                    true => reason::SUCCESS,
                    false => reason::PACKET_ID_NOT_FOUND,
                };
                codec::encode_ack(wbuf, level, Reply::PubComp, ack.pid, code);
            }
            Packet::Subscribe(subscribe) => {
                let mut codes = Vec::with_capacity(subscribe.filters.len());
                let mut retained = Vec::new();
                for f in subscribe.filters {
                    let (group, inner) = match shared(&f.filter) {
                        Ok(parts) => parts,
                        Err(e) => {
                            debug!("Refusing subscription to {:?}: {e}", f.filter);
                            codes.push(reason::TOPIC_FILTER_INVALID);
                            continue;
                        }
                    };
                    if group.is_some() && f.no_local {
                        return Err(MqttError::Protocol("No Local on a shared subscription"));
                    }
                    let subjects = match topic::filter_to_subjects(&inner) {
                        Ok(subjects) => subjects,
                        Err(e) => {
                            if e == TopicError::NatsWildcard {
                                warn!("Refusing subscription to {:?}: {e}", f.filter);
                            } else {
                                debug!("Refusing subscription to {:?}: {e}", f.filter);
                            }
                            codes.push(reason::TOPIC_FILTER_INVALID);
                            continue;
                        }
                    };
                    if !subjects.iter().all(|s| may_subscribe(&session.user, s)) {
                        debug!("Refusing subscription to {:?}: not allowed", f.filter);
                        codes.push(reason::NOT_AUTHORIZED);
                        continue;
                    }
                    let qos = f.qos.min(2);
                    let sub_id = subscribe.id.unwrap_or(0);
                    let existed = session.filters.contains_key(&f.filter);
                    let send_retained = group.is_none()
                        && (f.retain_handling == 0 || (f.retain_handling == 1 && !existed));
                    let request = FilterRequest::new(&f, qos, sub_id);
                    session.subscribe(
                        &self.broker,
                        &self.rap_filters,
                        f.filter,
                        &subjects,
                        group,
                        request,
                    );
                    codes.push(qos);
                    if send_retained {
                        retained.push((subjects, qos, sub_id));
                    }
                }
                codec::encode_suback(wbuf, level, subscribe.pid, &codes);
                self.set_persistent_filters(session);
                session.save_now |= session.persistent && self.state_file.is_some();
                let now = meta::now_ms();
                for (subjects, qos, sub_id) in retained {
                    for message in self.retained_matching(&subjects, qos, sub_id, now) {
                        session.enqueue(message, wbuf);
                    }
                }
            }
            Packet::Unsubscribe { pid, filters } => {
                let codes: Vec<u8> = filters
                    .iter()
                    .map(|filter| match session.unsubscribe(&self.broker, filter) {
                        true => reason::SUCCESS,
                        false => reason::NO_SUBSCRIPTION_EXISTED,
                    })
                    .collect();
                codec::encode_unsuback(wbuf, level, pid, &codes);
                self.set_persistent_filters(session);
                session.save_now |= session.persistent && self.state_file.is_some();
            }
            Packet::PingReq => codec::encode_pingresp(wbuf),
            Packet::Disconnect(disconnect) => {
                if let (true, Some(expiry)) = (v5, disconnect.session_expiry) {
                    if session.expiry == 0 && expiry > 0 {
                        return Err(MqttError::Protocol(
                            "session expiry set at DISCONNECT after connecting without one",
                        ));
                    }
                    session.expiry = expiry;
                    session.persistent = expiry > 0;
                }
                return Ok(Some(match disconnect.reason {
                    reason::SUCCESS => Closed::Normal,
                    _ => Closed::WithWill,
                }));
            }
        }
        Ok(None)
    }

    fn handle_publish(&self, mut publish: Publish, session: &mut Session) -> Result<(), MqttError> {
        let v5 = session.level == MQTT_5;
        if let Some(alias) = publish.props.as_mut().and_then(|p| p.topic_alias.take()) {
            if alias == 0 || alias > TOPIC_ALIAS_MAXIMUM {
                return Err(MqttError::TopicAlias(alias));
            }
            let slot = usize::from(alias - 1);
            if session.aliases_in.len() <= slot {
                session.aliases_in.resize(slot + 1, None);
            }
            if publish.topic.is_empty() {
                publish.topic = session.aliases_in[slot]
                    .clone()
                    .ok_or(MqttError::Protocol("unknown topic alias"))?;
            } else {
                session.aliases_in[slot] = Some(publish.topic.clone());
            }
        }
        let subject = topic::topic_to_subject(&publish.topic).inspect_err(|e| {
            warn!(
                "Disconnecting MQTT client {}: invalid publish topic {:?}: {e}",
                session.client_id,
                String::from_utf8_lossy(&publish.topic)
            )
        })?;
        let reply = match publish
            .props
            .as_ref()
            .and_then(|p| p.response_topic.as_ref())
        {
            Some(topic) => Some(
                topic::topic_to_subject(topic)
                    .map_err(|_| MqttError::Protocol("invalid response topic"))?,
            ),
            None => None,
        };
        // MQTT 3.1.1 cannot refuse a publish: like mosquitto, the broker
        // acknowledges it and drops it. MQTT 5 is told.
        let subject = self.broker.local_subject(subject);
        let allowed = may_publish(&session.user, &subject, &reply);
        if !allowed {
            debug!("Dropping a publish to {subject:?}: not allowed");
        }
        let from = session.handle.id;
        if publish.qos == 0 {
            if allowed {
                self.log_message(&publish, session);
                let writes = self.log_writes();
                self.route(
                    &publish,
                    subject,
                    reply,
                    from,
                    None,
                    Some(&mut session.blocked),
                );
                // A retained message: written out soon, though not acknowledged
                session.commit_now |= self.log_writes() != writes;
            }
            return Ok(());
        }
        // QoS 2 is routed once; a resent duplicate is only acknowledged.
        let first = publish.qos == 1 || session.incoming_qos2.insert(publish.pid);
        let writes = self.log_writes();
        let n = session.next_ack;
        session.next_ack += 1;
        let ack_subject = Bytes::from(format!(
            "{}{n}",
            String::from_utf8_lossy(&session.ack_prefix)
        ));
        let mut code = reason::SUCCESS;
        if !allowed {
            code = reason::NOT_AUTHORIZED;
        } else if v5 && publish.qos == 1 && first && !self.has_interest(&subject) {
            // Told before routing, as the publisher's own subscription counts
            code = reason::NO_MATCHING_SUBSCRIBERS;
        }
        if allowed && first {
            self.log_message(&publish, session);
        }
        // Acknowledged once a stream has stored it, if one does.
        let waits = allowed
            && first
            && self.route(
                &publish,
                subject,
                reply,
                from,
                Some(ack_subject),
                Some(&mut session.blocked),
            );
        let journaled = self.log_writes() != writes;
        session.commit_now |= journaled;
        session.acks.push_back(PendingAck {
            n,
            pid: publish.pid,
            reply: if publish.qos == 1 {
                Reply::PubAck
            } else {
                Reply::PubRec
            },
            reason: code,
            ready: !waits,
            journaled,
        });
        Ok(())
    }

    /// Records a message received from a client, if received messages are recorded
    fn log_message(&self, publish: &Publish, session: &Session) {
        if let Some(log) = &self.message_log {
            log.record(message_log::Record {
                at: time::OffsetDateTime::now_utc(),
                client_id: session.client_id.clone(),
                topic: publish.topic.clone(),
                qos: publish.qos,
                retain: publish.retain,
                payload: publish.payload.clone(),
            });
        }
    }

    /// Whether anything takes a message on this subject
    fn has_interest(&self, subject: &[u8]) -> bool {
        self.broker.has_interest(subject)
            || self.broker.jetstream().is_some_and(|js| js.claims(subject))
    }

    /// Publishes an MQTT message (or will) to MQTT and NATS subscribers;
    /// returns whether a store ack will be sent to `store_ack`
    fn route(
        &self,
        publish: &Publish,
        subject: Bytes,
        reply: Option<Bytes>,
        from: u64,
        store_ack: Option<Bytes>,
        blocked: Option<&mut Vec<Blocked>>,
    ) -> bool {
        let none = Properties::default();
        let props = publish.props.as_deref().unwrap_or(&none);
        let now_ms = meta::now_ms();
        // The retain flag travels as a header only while an MQTT 5 filter
        // asks for Retain As Published: NATS clients that do not take
        // headers, and plain MQTT 3.1.1 traffic, stay without them.
        let rap = publish.retain && self.rap_filters.load(Ordering::Relaxed) > 0;
        let headers = meta::headers(props, rap, now_ms);
        if publish.retain {
            // A retained message is sent with the retain flag set anyway.
            let stored = if rap {
                meta::headers(props, false, now_ms)
            } else {
                headers.clone()
            };
            let extra = (stored.is_some() || reply.is_some()).then(|| {
                Box::new(Extra {
                    headers: stored,
                    reply: reply.clone(),
                    sub_id: 0,
                })
            });
            let mut retained = self.retained.lock().unwrap();
            retained.set(subject.clone(), publish.payload.clone(), publish.qos, extra);
            if retained.log().is_none() {
                self.mark_dirty();
            }
        }
        let msg = Message {
            subject,
            reply,
            headers,
            payload: publish.payload.clone(),
        };
        self.broker
            .publish_and_store(msg, from, false, publish.qos, store_ack, blocked)
    }

    /// The retained messages for a new subscription; drops those that expired
    fn retained_matching(
        &self,
        subjects: &[Bytes],
        qos: u8,
        sub_id: u32,
        now_ms: u64,
    ) -> Vec<Outgoing> {
        let mut retained = self.retained.lock().unwrap();
        let mut expired = Vec::new();
        let mut matching = Vec::new();
        for (subject, r) in retained.iter() {
            if !subjects.iter().any(|f| subject_matches(f, subject)) {
                continue;
            }
            let mut extra = r.extra.clone();
            if sub_id > 0 {
                extra.get_or_insert_with(Default::default).sub_id = sub_id;
            }
            let message = Outgoing {
                topic: topic::subject_to_topic(subject),
                payload: r.payload.clone(),
                qos: r.qos.min(qos),
                retain: true,
                seq: 0,
                extra,
            };
            if message.expired(now_ms) {
                expired.push(subject.clone());
            } else {
                matching.push(message);
            }
        }
        for subject in expired {
            retained.remove(&subject);
        }
        matching
    }

    /// Takes the client's session, starting a new one if needed and
    /// disconnecting a client still connected with the same client id;
    /// also returns whether an existing session was resumed, and the
    /// delayed will of a session that a clean start ended
    async fn take_session(
        &self,
        connect: &Connect,
        conn: u64,
        kick: &CancellationToken,
        expiry: u32,
    ) -> (Session, bool, Option<Box<Will>>) {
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
                        let new = || self.new_session(connect.client_id.clone(), expiry > 0);
                        return match previous {
                            Some(Slot::Offline(mut session)) if !connect.clean_start => {
                                // Reconnected in time: the delayed will is not sent.
                                session.will = None;
                                session.expires_at = None;
                                (*session, true, None)
                            }
                            Some(Slot::Offline(mut session)) => {
                                let will = session.will.take();
                                session.discard(&self.broker);
                                self.forget_session(&connect.client_id);
                                (new(), false, will)
                            }
                            _ => (new(), false, None),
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

    /// Keeps the session for the next connection unless it expires at
    /// once; publishes the will, or keeps it until its delay has passed
    fn release(
        self: &Arc<Self>,
        client_id: &str,
        conn: u64,
        mut session: Session,
        will: Option<Box<Will>>,
    ) {
        // Nobody drains an offline session's queue: drop what does not fit.
        session.handle.set_backpressure(false);
        let from = session.handle.id;
        let now = Instant::now();
        let mut publish_now = will;
        let mut timer = None;
        {
            let mut sessions = self.sessions.lock().unwrap();
            let ours = matches!(
                sessions.get(client_id),
                Some(Slot::Online { conn: c, .. }) if *c == conn
            );
            if !ours {
                session.discard(&self.broker);
            } else if let Some(Slot::Online { released, .. }) = sessions.remove(client_id) {
                if session.expiry == 0 {
                    session.discard(&self.broker);
                    self.forget_session(client_id);
                } else {
                    let delay = publish_now
                        .as_ref()
                        .and_then(|w| w.publish.props.as_ref()?.will_delay)
                        .unwrap_or(0);
                    if delay > 0 {
                        let mut will = publish_now.take().expect("checked");
                        will.at = Some(now + Duration::from_secs(u64::from(delay)));
                        session.will = Some(will);
                    }
                    session.epoch = conn;
                    session.expires_at = expires_at(now, session.expiry);
                    timer = [session.will.as_ref().and_then(|w| w.at), session.expires_at]
                        .into_iter()
                        .flatten()
                        .min();
                    self.set_persistent_filters(&session);
                    sessions.insert(client_id.to_string(), Slot::Offline(Box::new(session)));
                }
                released.notify_waiters();
            }
        }
        if let Some(will) = publish_now {
            self.publish_will(*will, from);
        }
        if let Some(at) = timer {
            self.schedule(client_id.to_string(), conn, at);
        }
    }

    /// Calls [Mqtt::expire] for an offline session at `at`
    fn schedule(self: &Arc<Self>, client_id: String, epoch: u64, at: Instant) {
        let mqtt = Arc::downgrade(self);
        let stopping = self.stopping.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep_until(at) => {}
                _ = stopping.cancelled() => return,
            }
            if let Some(mqtt) = mqtt.upgrade() {
                mqtt.expire(client_id, epoch);
            }
        });
    }

    /// Publishes the delayed will of an offline session once it is due, and
    /// ends the session once it expires (publishing its will if still held)
    fn expire(self: &Arc<Self>, client_id: String, epoch: u64) {
        let now = Instant::now();
        let mut will = None;
        let mut ended = false;
        let mut next = None;
        let from = {
            let mut sessions = self.sessions.lock().unwrap();
            let Some(Slot::Offline(session)) = sessions.get_mut(&client_id) else {
                return;
            };
            if session.epoch != epoch {
                return;
            }
            let from = session.handle.id;
            if session
                .will
                .as_ref()
                .and_then(|w| w.at)
                .is_some_and(|at| at <= now)
            {
                will = session.will.take();
            }
            if session.expires_at.is_some_and(|at| at <= now) {
                if let Some(Slot::Offline(mut session)) = sessions.remove(&client_id) {
                    will = will.or(session.will.take());
                    session.discard(&self.broker);
                    ended = true;
                }
            } else {
                next = [session.will.as_ref().and_then(|w| w.at), session.expires_at]
                    .into_iter()
                    .flatten()
                    .min();
            }
            from
        };
        if ended {
            debug!("MQTT session {client_id:?} expired");
            self.forget_session(&client_id);
        }
        if let Some(will) = will {
            self.publish_will(*will, from);
        }
        if let Some(at) = next {
            self.schedule(client_id, epoch, at);
        }
    }
}

/// When a session with this expiry interval ends, if it ever does
fn expires_at(now: Instant, expiry: u32) -> Option<Instant> {
    (expiry != NEVER).then(|| now + Duration::from_secs(u64::from(expiry)))
}

/// `subject` is the one the message is routed on, see [Broker::local_subject]
fn may_publish(user: &Option<Arc<User>>, subject: &[u8], reply: &Option<Bytes>) -> bool {
    !is_internal(subject)
        && !reply.as_ref().is_some_and(|r| is_reserved_reply(r))
        && user.as_ref().is_none_or(|u| u.may_publish(subject))
}

fn may_subscribe(user: &Option<Arc<User>>, subject: &[u8]) -> bool {
    user.as_ref().is_none_or(|u| u.may_subscribe(subject))
}

/// The topic filter without the `$share/<group>/` of a shared subscription
fn inner_filter(filter: &[u8]) -> &[u8] {
    filter
        .strip_prefix(b"$share/")
        .and_then(|rest| rest.iter().position(|b| *b == b'/').map(|i| &rest[i + 1..]))
        .unwrap_or(filter)
}

impl Session {
    /// The message with this journal sequence is no longer owed
    fn forget(&self, seq: u64) {
        if let (Some(journal), true) = (&self.journal, seq > 0) {
            if let Err(e) = journal.remove(seq) {
                error!("Failed to remove a delivered message from the MQTT queue: {e}");
            }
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

    /// JetStream stored one of the client's publishes, or refused it
    fn stored(&mut self, ack: &Outbound) {
        let subject = &ack.msg.subject;
        let Some(n) = subject
            .strip_prefix(&self.ack_prefix[..])
            .and_then(|n| std::str::from_utf8(n).ok())
            .and_then(|n| n.parse::<u64>().ok())
        else {
            return;
        };
        let mut code = reason::SUCCESS;
        if ack.msg.payload.windows(8).any(|w| w == b"\"error\"") {
            // MQTT 3.1.1 has no way to report it; the publish is acknowledged anyway.
            warn!(
                "A stream refused a publish from MQTT client {:?}: {}",
                self.client_id,
                String::from_utf8_lossy(&ack.msg.payload)
            );
            code = store_error_reason(&ack.msg.payload);
        }
        if let Some(pending) = self.acks.iter_mut().find(|a| a.n == n) {
            pending.ready = true;
            if pending.reason == reason::SUCCESS {
                pending.reason = code;
            }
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
                let code = if self.level == MQTT_5 { ack.reason } else { 0 };
                if ack.reply == Reply::PubRec && code >= 0x80 {
                    // The exchange ends here: no PUBREL will come.
                    self.incoming_qos2.remove(&ack.pid);
                }
                codec::encode_ack(wbuf, self.level, ack.reply, ack.pid, code);
            }
        }
    }

    /// Subscribes to `filter`, which maps to `subjects`. A shared
    /// subscription (`group` is set) is a NATS queue group named after the
    /// whole filter, `$share/<group>/<filter>`: members of a group with
    /// another filter are another shared subscription.
    fn subscribe(
        &mut self,
        broker: &Broker,
        rap_filters: &Arc<AtomicUsize>,
        filter: Bytes,
        subjects: &[Bytes],
        group: Option<Bytes>,
        request: FilterRequest,
    ) {
        self.unsubscribe(broker, &filter);
        let queue = group.map(|_| filter.clone());
        let log = self.journal.as_ref().map(|journal| {
            Arc::new(SessionLog {
                journal: journal.clone(),
                client_id: Bytes::from(self.client_id.clone()),
                sub_id: request.sub_id,
                retain_as_published: request.retain_as_published(),
            }) as Arc<dyn DeliveryLog>
        });
        let sid = sid(request.retain_as_published(), request.sub_id);
        // Counted before the subscriptions exist, so none misses the flag
        let rap = request
            .retain_as_published()
            .then(|| RapFilter::new(rap_filters));
        let subs: Vec<Arc<Subscription>> = subjects
            .iter()
            .map(|s| {
                Subscription::mqtt(
                    self.handle.clone(),
                    s.clone(),
                    queue.clone(),
                    sid.clone(),
                    request.no_local(),
                    request.options & 3,
                    self.deny.clone(),
                    log.clone(),
                )
            })
            .collect();
        for sub in &subs {
            broker.add_subscription(sub);
        }
        self.filters.insert(
            filter,
            Filter {
                options: request.options,
                sub_id: request.sub_id,
                subs,
                _rap: rap,
            },
        );
    }

    /// Removes a subscription; returns whether there was one
    fn unsubscribe(&mut self, broker: &Broker, filter: &Bytes) -> bool {
        match self.filters.remove(filter) {
            Some(old) => {
                for sub in &old.subs {
                    broker.remove_subscription(sub);
                }
                true
            }
            None => false,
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
    fn deliver(&mut self, out: Outbound, wbuf: &mut BytesMut, now_ms: u64) {
        if let Some(message) = self.outgoing(&out, now_ms) {
            self.enqueue(message, wbuf);
        }
    }

    fn outgoing(&self, out: &Outbound, now_ms: u64) -> Option<Outgoing> {
        // Only filters that start with `$` see `$JS...`, `$KV...` and the like.
        let subject = &out.msg.subject;
        if subject.first() == Some(&b'$')
            && !self
                .filters
                .keys()
                .any(|f| inner_filter(f).starts_with(b"$"))
        {
            self.forget(out.seq);
            return None;
        }
        let (retain_as_published, sub_id) = read_sid(out.sid());
        let mut retain = false;
        if let Some(headers) = &out.msg.headers {
            let meta = Meta::parse(headers);
            if meta.expired(now_ms) {
                self.forget(out.seq);
                return None;
            }
            retain = retain_as_published && meta.retain;
        }
        let extra =
            (out.msg.headers.is_some() || out.msg.reply.is_some() || sub_id > 0).then(|| {
                Box::new(Extra {
                    headers: out.msg.headers.clone(),
                    reply: out.msg.reply.clone(),
                    sub_id,
                })
            });
        Some(Outgoing {
            topic: topic::subject_to_topic(subject),
            payload: out.msg.payload.clone(),
            qos: out.qos,
            retain,
            seq: out.seq,
            extra,
        })
    }

    fn enqueue(&mut self, message: Outgoing, wbuf: &mut BytesMut) {
        if self.queued.is_empty() && (message.qos == 0 || self.inflight.len() < self.max_inflight) {
            self.send(message, wbuf);
        } else {
            self.queued.push_back(message);
        }
    }

    /// Sends queued messages while there is room in flight
    fn pump(&mut self, wbuf: &mut BytesMut) {
        while self.inflight.len() < self.max_inflight {
            let Some(message) = self.queued.pop_front() else {
                break;
            };
            self.send(message, wbuf);
        }
    }

    fn send(&mut self, message: Outgoing, wbuf: &mut BytesMut) {
        // Only messages with properties need the time.
        let now = if message.extra.is_some() {
            meta::now_ms()
        } else {
            0
        };
        // Expired while it waited for the client
        if message.extra.is_some() && message.expired(now) {
            self.forget(message.seq);
            return;
        }
        let pid = if message.qos > 0 { self.next_pid() } else { 0 };
        if !self.encode(&message, pid, false, wbuf, now) {
            // Larger than the client takes: dropped, as if delivered
            self.forget(message.seq);
            return;
        }
        if message.qos > 0 {
            self.inflight.insert(pid, Inflight::Sent(message));
        }
    }

    /// Writes a PUBLISH for the protocol level of the client; returns
    /// `false`, writing nothing, if it is larger than the client takes
    fn encode(
        &mut self,
        message: &Outgoing,
        pid: u16,
        dup: bool,
        wbuf: &mut BytesMut,
        now_ms: u64,
    ) -> bool {
        let start = wbuf.len();
        if self.level != MQTT_5 {
            codec::encode_publish(
                wbuf,
                &message.topic,
                &message.payload,
                message.qos,
                message.retain,
                dup,
                pid,
                None,
            );
            return true;
        }
        let mut props = message.properties(now_ms);
        let alias = if dup {
            None
        } else {
            self.aliases_out.pick(&message.topic)
        };
        let mut topic = &message.topic[..];
        if let Some((alias, known)) = alias {
            props.topic_alias = Some(alias);
            if known {
                topic = b"";
            }
        }
        codec::encode_publish(
            wbuf,
            topic,
            &message.payload,
            message.qos,
            message.retain,
            dup,
            pid,
            Some(&props),
        );
        if wbuf.len() - start > self.max_packet {
            wbuf.truncate(start);
            debug!(
                "Not sending a message on {:?} to MQTT client {:?}: larger than its maximum packet size {}",
                String::from_utf8_lossy(&message.topic),
                self.client_id,
                self.max_packet
            );
            return false;
        }
        if let Some((alias, false)) = alias {
            self.aliases_out.set(&message.topic, alias);
        }
        true
    }

    /// Sends everything still unacknowledged again, after a reconnect
    fn resend(&mut self, wbuf: &mut BytesMut) {
        let now = meta::now_ms();
        let mut inflight = std::mem::take(&mut self.inflight);
        inflight.retain(|pid, state| match state {
            Inflight::Sent(m) => {
                // Too large for what the client now takes: dropped
                let sent = self.encode(m, *pid, true, wbuf, now);
                if !sent {
                    self.forget(m.seq);
                }
                sent
            }
            Inflight::Released(_) => {
                codec::encode_ack(wbuf, self.level, Reply::PubRel, *pid, reason::SUCCESS);
                true
            }
        });
        self.inflight = inflight;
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

/// The PUBACK reason code for a publish a stream refused
fn store_error_reason(payload: &[u8]) -> u8 {
    let code = serde_json::from_slice::<serde_json::Value>(payload)
        .ok()
        .and_then(|v| v["error"]["err_code"].as_u64());
    match code {
        // The stream is full and discards new messages.
        Some(10077) => reason::QUOTA_EXCEEDED,
        _ => reason::UNSPECIFIED_ERROR,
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
    async fn records_each_received_message_once_when_asked_to() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = Utf8Path::from_path(dir.path()).unwrap().join("log");
        let config = BrokerConfig {
            mqtt: Some(crate::config::MqttConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                tls: None,
                auth: None,
                external: None,
                local_listener: None,
                websocket: None,
                max_keepalive: None,
                max_queued_messages: None,
                max_queued_bytes: None,
                message_log: Some(log_dir.clone()),
            }),
            ..BrokerConfig::default()
        };
        let mqtt = Mqtt::new(
            Broker::new(config),
            None,
            Duration::from_secs(1),
            None,
            Authenticator::open(),
        );
        let mut client = TestClient::connect(&mqtt, "sensor", true).await;
        client.read().await;
        client
            .publish("te/device/main///m/", "{\"t\":1}", 0, false, 0)
            .await;
        client.publish("status/main", "up", 1, true, 1).await;
        assert_eq!(client.read().await, Packet::PubAck(1));
        // A resent QoS 2 publish is only acknowledged: not routed, nor recorded, again
        client.publish("cmd/a", "x", 2, false, 2).await;
        client.publish("cmd/a", "x", 2, false, 2).await;
        client.disconnect().await;

        let mut records = Vec::new();
        for _ in 0..100 {
            records = std::fs::read_dir(&log_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .flat_map(|s| {
                    s.lines()
                        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            if records.len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let summary: Vec<_> = records
            .iter()
            .map(|r| {
                (
                    r["type"].as_str().unwrap().to_string(),
                    r["client_id"].as_str().unwrap().to_string(),
                    r["topic"].as_str().unwrap().to_string(),
                    r["qos"].as_u64().unwrap(),
                    r["retain"].as_u64().unwrap(),
                    r["payload"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let row = |topic: &str, qos, retain, payload: &str| {
            (
                "publish_in".to_string(),
                "sensor".to_string(),
                topic.to_string(),
                qos,
                retain,
                payload.to_string(),
            )
        };
        assert_eq!(
            summary,
            vec![
                row("te/device/main///m/", 0, 0, "{\"t\":1}"),
                row("status/main", 1, 1, "up"),
                row("cmd/a", 2, 0, "x"),
            ]
        );
        assert_eq!(records[0]["payload_json"], serde_json::json!({"t": 1}));
    }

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
    async fn an_offline_session_keeps_max_queued_messages_and_drops_the_rest() {
        let config = BrokerConfig {
            mqtt: Some(crate::config::MqttConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                tls: None,
                auth: None,
                external: None,
                local_listener: None,
                websocket: None,
                max_keepalive: None,
                max_queued_messages: Some(3),
                max_queued_bytes: None,
                message_log: None,
            }),
            ..BrokerConfig::default()
        };
        let mqtt = Mqtt::new(
            Broker::new(config),
            None,
            Duration::from_secs(1),
            None,
            Authenticator::open(),
        );
        let mut device = TestClient::connect(&mqtt, "device", false).await;
        device.read().await;
        device.subscribe(1, "cmd/+", 1).await;
        assert_eq!(device.read().await, Packet::SubAck(1, vec![1]));
        device.disconnect().await;

        let mut service = TestClient::connect(&mqtt, "service", true).await;
        service.read().await;
        for pid in 1..=5 {
            service
                .publish("cmd/x", &pid.to_string(), 1, false, pid)
                .await;
            assert_eq!(service.read().await, Packet::PubAck(pid));
        }

        let mut device = TestClient::connect(&mqtt, "device", false).await;
        assert_eq!(device.read().await, Packet::ConnAck(true, 0));
        for i in 1..=3 {
            assert_eq!(
                device.read().await,
                Packet::Publish("cmd/x".into(), i.to_string(), 1, false)
            );
        }
        assert!(device.nothing_for(Duration::from_millis(200)).await);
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
        let mqtt = memory_only();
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
    async fn refuses_other_protocol_versions_and_persistent_mqtt_3_sessions_without_client_id() {
        let mqtt = memory_only();
        let mut v6 = TestClient::open(&mqtt);
        v6.send(&[
            0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 6, 2, 0, 60, 0, 1, b'x',
        ])
        .await;
        assert_eq!(v6.read().await, Packet::ConnAck(false, 1));
        let mut anonymous = TestClient::connect(&mqtt, "", false).await;
        assert_eq!(anonymous.read().await, Packet::ConnAck(false, 2));
    }

    #[tokio::test]
    async fn an_mqtt_5_session_is_kept_until_it_expires() {
        let dir = tempfile::tempdir().unwrap();
        let mqtt = start(Utf8Path::from_path(dir.path()).unwrap());
        let mut device = TestClient::connect5(&mqtt, "device", true, 1, None).await;
        assert!(matches!(device.read().await, Packet::ConnAck5(false, 0, _)));
        device.subscribe5(1, "cmd/#", 1).await;
        assert_eq!(device.read().await, Packet::SubAck5(1, vec![1]));
        device.disconnect().await;

        let mut service = TestClient::connect(&mqtt, "service", true).await;
        service.read().await;
        service.publish("cmd/a", "1", 1, false, 1).await;
        assert_eq!(service.read().await, Packet::PubAck(1));

        // Back within the second: resumed, with the message queued for it
        let mut device = TestClient::connect5(&mqtt, "device", false, 1, None).await;
        assert!(matches!(device.read().await, Packet::ConnAck5(true, 0, _)));
        assert_eq!(
            device.read().await,
            Packet::Publish("cmd/a".into(), "1".into(), 1, false)
        );
        device.disconnect().await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut device = TestClient::connect5(&mqtt, "device", false, 0, None).await;
        assert!(matches!(device.read().await, Packet::ConnAck5(false, 0, _)));
    }

    #[tokio::test]
    async fn a_delayed_will_is_sent_unless_the_client_comes_back() {
        let mqtt = memory_only();
        let mut watcher = TestClient::connect(&mqtt, "watcher", true).await;
        watcher.read().await;
        watcher.subscribe(1, "gone/+", 0).await;
        watcher.read().await;

        let will = |delay: u32| (&b"gone/dev"[..], &b"bye"[..], delay);
        let mut dev = TestClient::connect5(&mqtt, "dev", true, 60, Some(will(1))).await;
        dev.read().await;
        drop(dev);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut dev = TestClient::connect5(&mqtt, "dev", false, 60, Some(will(1))).await;
        assert!(matches!(dev.read().await, Packet::ConnAck5(true, 0, _)));
        drop(dev);
        // Not back this time
        let started = tokio::time::Instant::now();
        assert_eq!(
            watcher.read().await,
            Packet::Publish("gone/dev".into(), "bye".into(), 0, false)
        );
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert!(watcher.nothing_for(Duration::from_millis(300)).await);
    }

    #[tokio::test]
    async fn mqtt_5_clients_get_reason_codes_and_assigned_client_ids() {
        let mqtt = memory_only();
        let mut c = TestClient::connect5(&mqtt, "", true, 0, None).await;
        let Packet::ConnAck5(false, 0, props) = c.read().await else {
            panic!("expected CONNACK");
        };
        assert!(props.assigned_client_id.unwrap().starts_with("tedge-"));
        assert_eq!(props.topic_alias_maximum, Some(TOPIC_ALIAS_MAXIMUM));
        // No subscriber: 0x10
        c.publish("nobody/home", "x", 1, false, 1).await;
        assert_eq!(c.read().await, Packet::Ack5(4, 1, 0x10));
        // Unknown packet id in PUBREL: PUBCOMP 0x92
        c.send(&[0x62, 2, 0, 9]).await;
        assert_eq!(c.read().await, Packet::Ack5(7, 9, 0x92));
        // No Local on a shared subscription is a protocol error.
        c.send(&[
            0x82, 13, 0, 1, 0, 0, 7, b'$', b's', b'h', b'a', b'r', b'e', b'/', 4,
        ])
        .await;
        // `$share/` without group and filter: refused, not a protocol error
        assert_eq!(c.read().await, Packet::SubAck5(1, vec![0x8f]));
        c.send(&[
            0x82, 12, 0, 2, 0, 0, 7, b'$', b's', b'h', b'a', b'r', b'e', b'/',
        ])
        .await;
        // (truncated filter: malformed)
        assert_eq!(c.read().await, Packet::Disconnect(0x81));
    }

    #[tokio::test]
    async fn the_broker_tells_an_mqtt_5_client_why_it_closes_the_connection() {
        let mqtt = memory_only();
        let mut first = TestClient::connect5(&mqtt, "dev", true, 0, None).await;
        first.read().await;
        let mut second = TestClient::connect5(&mqtt, "dev", true, 0, None).await;
        second.read().await;
        assert_eq!(first.read().await, Packet::Disconnect(0x8e));
        // Topic alias above the maximum
        second
            .send(&[0x30, 8, 0, 1, b'a', 3, 0x23, 0, 11, b'x'])
            .await;
        assert_eq!(second.read().await, Packet::Disconnect(0x94));
        mqtt.shutdown().await;
    }

    #[test]
    fn topic_aliases_for_a_client_are_reused_and_reassigned_in_turn() {
        let mut aliases = Aliases::new(2);
        let topic = |s: &str| Bytes::from(s.to_string());
        assert_eq!(
            aliases.pick(&topic("a/b")),
            None,
            "short topics have no alias"
        );
        assert_eq!(aliases.pick(&topic("te/one")), Some((1, false)));
        aliases.set(&topic("te/one"), 1);
        assert_eq!(aliases.pick(&topic("te/one")), Some((1, true)));
        aliases.set(&topic("te/two"), 2);
        assert_eq!(aliases.pick(&topic("te/three")), Some((1, false)));
        aliases.set(&topic("te/three"), 1);
        assert_eq!(aliases.pick(&topic("te/one")), Some((2, false)));
        assert_eq!(aliases.pick(&topic("te/three")), Some((1, true)));
        assert_eq!(Aliases::new(0).pick(&topic("te/one")), None);
    }

    #[test]
    fn splits_shared_subscriptions() {
        let f = |s: &'static str| shared(&Bytes::from_static(s.as_bytes()));
        assert_eq!(f("a/b"), Ok((None, Bytes::from_static(b"a/b"))));
        assert_eq!(
            f("$share/g/a/#"),
            Ok((Some(Bytes::from_static(b"g")), Bytes::from_static(b"a/#")))
        );
        for bad in [
            "$share/g",
            "$share//a",
            "$share/g/",
            "$share/g+/a",
            "$share/g.x/a",
        ] {
            assert!(f(bad).is_err(), "{bad}");
        }
        assert_eq!(inner_filter(b"$share/g/$SYS/#"), b"$SYS/#");
        assert_eq!(inner_filter(b"$SYS/#"), b"$SYS/#");
    }

    #[test]
    fn the_sid_carries_retain_as_published_and_the_subscription_identifier() {
        assert_eq!(sid(false, 0), Bytes::new());
        assert_eq!(read_sid(&sid(false, 0)), (false, 0));
        assert_eq!(read_sid(&sid(true, 0)), (true, 0));
        assert_eq!(read_sid(&sid(false, 268_435_455)), (false, 268_435_455));
        assert_eq!(
            store_error_reason(br#"{"error":{"code":503,"err_code":10077,"description":"maximum messages exceeded"}}"#),
            reason::QUOTA_EXCEEDED
        );
        assert_eq!(
            store_error_reason(b"{\"error\":{}}"),
            reason::UNSPECIFIED_ERROR
        );
    }

    #[test]
    fn retain_as_published_filters_are_counted_while_they_exist() {
        let count = Arc::new(AtomicUsize::new(0));
        let a = RapFilter::new(&count);
        let b = RapFilter::new(&count);
        assert_eq!(count.load(Ordering::Relaxed), 2);
        drop(a);
        assert_eq!(count.load(Ordering::Relaxed), 1);
        drop(b);
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn retain_as_published_filters_of_sessions_are_counted() {
        let mqtt = memory_only();
        let rap = || mqtt.rap_filters.load(Ordering::Relaxed);
        let mut sub = TestClient::connect5(&mqtt, "rap", true, 0, None).await;
        sub.read().await;
        assert_eq!(rap(), 0);
        // SUBSCRIBE t with Retain As Published (options 0x08)
        sub.packet(0x82, &[0, 1, 0, 0, 1, b't', 0x08]).await;
        assert_eq!(sub.read().await, Packet::SubAck5(1, vec![0]));
        sub.packet(0x82, &[0, 2, 0, 0, 1, b'u', 0x08]).await;
        assert_eq!(sub.read().await, Packet::SubAck5(2, vec![0]));
        assert_eq!(rap(), 2);
        // UNSUBSCRIBE t
        sub.packet(0xa2, &[0, 3, 0, 0, 1, b't']).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(rap(), 1);
        // The session ends with the connection
        sub.disconnect().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(rap(), 0);
    }

    fn memory_only() -> Arc<Mqtt> {
        Mqtt::new(
            Broker::new(BrokerConfig::default()),
            None,
            Duration::from_secs(1),
            None,
            Authenticator::open(),
        )
    }

    fn start(state: &Utf8Path) -> Arc<Mqtt> {
        Mqtt::new(
            Broker::new(BrokerConfig::default()),
            Some(Persistence {
                dir: state.to_owned(),
                recent: Some(state.join("recent")),
                sync_always: false,
            }),
            Duration::from_secs(1),
            None,
            Authenticator::open(),
        )
    }

    #[tokio::test]
    async fn clients_can_not_acknowledge_in_the_name_of_the_broker() {
        let mqtt = in_memory(BrokerConfig::default(), Authenticator::open());
        let mut sub = TestClient::connect(&mqtt, "sub", true).await;
        sub.read().await;
        sub.subscribe(1, "$MQTT/#", 0).await;
        sub.subscribe(2, "ok", 0).await;
        sub.read().await;
        sub.read().await;
        let mut client = TestClient::connect5(&mqtt, "dev", true, 0, None).await;
        client.read().await;
        client.publish("$MQTT/ack/1/1", "x", 1, false, 7).await;
        assert_eq!(
            client.read().await,
            Packet::Ack5(4, 7, reason::NOT_AUTHORIZED)
        );
        // As a response topic
        for (topic, reply, want) in [
            ("a", "$MQTT/ack/1/1", reason::NOT_AUTHORIZED),
            ("a", "$JS/API/STREAM/DELETE/X", reason::NOT_AUTHORIZED),
            ("ok", "answers/here", 0),
        ] {
            let mut out = BytesMut::new();
            let props = Properties {
                response_topic: Some(Bytes::from(reply)),
                ..Properties::default()
            };
            codec::encode_publish(
                &mut out,
                topic.as_bytes(),
                b"x",
                1,
                false,
                false,
                8,
                Some(&props),
            );
            client.send(&out).await;
            match client.read().await {
                Packet::Ack5(4, 8, code) => assert_eq!(code, want, "{reply}"),
                // Without a reason code for a success
                other => assert_eq!((other, want), (Packet::PubAck(8), 0)),
            }
        }
        assert_eq!(
            sub.read().await,
            Packet::Publish("ok".into(), "x".into(), 0, false)
        );
    }

    #[tokio::test]
    async fn a_domain_does_not_get_around_a_denied_api() {
        let auth = Authenticator::open().for_extra_listener();
        let mqtt = in_memory(BrokerConfig::default(), auth);
        mqtt.broker.set_leaf(crate::leaf::Leaf::new(
            crate::leaf::LeafConfig {
                domain: Some("dev".into()),
                ..Default::default()
            },
            true,
            || 100,
        ));
        let mut client = TestClient::connect5(&mqtt, "dev", true, 0, None).await;
        client.read().await;
        for topic in [
            "$JS/API/STREAM/DELETE/X",
            "$JS/dev/API/STREAM/DELETE/X",
            "$JS/hub/API/STREAM/DELETE/X",
        ] {
            client.publish(topic, "", 1, false, 7).await;
            assert_eq!(
                client.read().await,
                Packet::Ack5(4, 7, reason::NOT_AUTHORIZED),
                "{topic}"
            );
        }
    }

    #[tokio::test]
    async fn a_client_is_disconnected_when_its_login_expires() {
        let expires = crate::auth::jwt::now() + 1;
        let mqtt = in_memory(BrokerConfig::default(), Authenticator::expiring_at(expires));
        let will: (&[u8], &[u8], u32) = (b"gone", b"dev", 0);
        let mut client = TestClient::connect5(&mqtt, "dev", true, 0, Some(will)).await;
        assert!(matches!(client.read().await, Packet::ConnAck5(_, 0, _)));
        assert_eq!(
            client.read().await,
            Packet::Disconnect(reason::NOT_AUTHORIZED)
        );
        assert!(client.closed().await);
    }

    fn in_memory(config: BrokerConfig, auth: Authenticator) -> Arc<Mqtt> {
        let broker = Broker::new(config);
        Mqtt::new(broker, None, Duration::from_secs(1), None, auth)
    }

    /// Packets a client receives, simplified for comparison
    #[derive(Debug, PartialEq, Eq)]
    enum Packet {
        ConnAck(bool, u8),
        ConnAck5(bool, u8, Box<Properties>),
        SubAck(u16, Vec<u8>),
        SubAck5(u16, Vec<u8>),
        PubAck(u16),
        /// packet type, packet id, reason code
        Ack5(u8, u16, u8),
        /// topic, payload, QoS, retain
        Publish(String, String, u8, bool),
        Disconnect(u8),
        Other(u8),
    }

    struct TestClient {
        stream: DuplexStream,
        buf: BytesMut,
        v5: bool,
    }

    impl TestClient {
        fn open(mqtt: &Arc<Mqtt>) -> TestClient {
            let (client, server) = duplex(64 * 1024);
            let mqtt = mqtt.clone();
            tokio::spawn(async move {
                let security = mqtt.security.clone();
                let _ = mqtt
                    .serve_connection(server, None, Vec::new(), &security.auth)
                    .await;
            });
            TestClient {
                stream: client,
                buf: BytesMut::new(),
                v5: false,
            }
        }

        /// An MQTT 5 client with a session expiry interval and a will
        /// (topic, payload, delay)
        async fn connect5(
            mqtt: &Arc<Mqtt>,
            id: &str,
            clean: bool,
            expiry: u32,
            will: Option<(&[u8], &[u8], u32)>,
        ) -> TestClient {
            let mut client = TestClient::open(mqtt);
            client.v5 = true;
            let flags = (u8::from(clean) << 1) | if will.is_some() { 4 } else { 0 };
            let mut body = vec![0, 4, b'M', b'Q', b'T', b'T', 5, flags, 0, 0];
            body.push(5);
            body.push(0x11);
            body.extend_from_slice(&expiry.to_be_bytes());
            body.extend_from_slice(&(id.len() as u16).to_be_bytes());
            body.extend_from_slice(id.as_bytes());
            if let Some((topic, payload, delay)) = will {
                body.push(5);
                body.push(0x18);
                body.extend_from_slice(&delay.to_be_bytes());
                for s in [topic, payload] {
                    body.extend_from_slice(&(s.len() as u16).to_be_bytes());
                    body.extend_from_slice(s);
                }
            }
            client.packet(0x10, &body).await;
            client
        }

        async fn subscribe5(&mut self, pid: u16, filter: &str, qos: u8) {
            let mut body = pid.to_be_bytes().to_vec();
            body.push(0);
            body.extend_from_slice(&(filter.len() as u16).to_be_bytes());
            body.extend_from_slice(filter.as_bytes());
            body.push(qos);
            self.packet(0x82, &body).await;
        }

        /// Whether nothing arrives for `d`
        async fn nothing_for(&mut self, d: Duration) -> bool {
            timeout(d, self.stream.read_buf(&mut self.buf))
                .await
                .is_err()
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
            let props = Properties::default();
            codec::encode_publish(
                &mut out,
                topic.as_bytes(),
                payload.as_bytes(),
                qos,
                retain,
                false,
                pid,
                self.v5.then_some(&props),
            );
            self.send(&out).await;
        }

        async fn disconnect(&mut self) {
            self.send(&[0xe0, 0]).await;
            // Handled before the next connection with the same client id
            tokio::time::sleep(Duration::from_millis(50)).await;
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
            if self.v5 {
                // Parsed with the broker's own decoder, as if a client sent it
                let mut packet = BytesMut::from(&self.buf.split_to(2 + len)[..]);
                if first >> 4 == 2 {
                    let body = &packet[2..];
                    let props = connack_properties(&body[2..]);
                    return Some(Packet::ConnAck5(body[0] == 1, body[1], Box::new(props)));
                }
                if first >> 4 == 9 {
                    let body = &packet[2..];
                    let pid = u16::from_be_bytes([body[0], body[1]]);
                    return Some(Packet::SubAck5(pid, body[3..].to_vec()));
                }
                return Some(match codec::decode(&mut packet, 1 << 20, MQTT_5).unwrap() {
                    Some(codec::Packet::Publish(p)) => Packet::Publish(
                        String::from_utf8(p.topic.to_vec()).unwrap(),
                        String::from_utf8(p.payload.to_vec()).unwrap(),
                        p.qos,
                        p.retain,
                    ),
                    Some(codec::Packet::PubAck(a)) => Packet::Ack5(4, a.pid, a.reason),
                    Some(codec::Packet::PubComp(a)) => Packet::Ack5(7, a.pid, a.reason),
                    Some(codec::Packet::Disconnect(d)) => Packet::Disconnect(d.reason),
                    _ => Packet::Other(first >> 4),
                });
            }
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

    /// The CONNACK properties the tests look at
    fn connack_properties(mut block: &[u8]) -> Properties {
        let mut props = Properties::default();
        let len = usize::from(block[0]);
        assert!(len < 128);
        block = &block[1..1 + len];
        while let [id, rest @ ..] = block {
            let (value, rest): (&[u8], &[u8]) = match id {
                0x12 => {
                    let n = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    props.assigned_client_id =
                        Some(String::from_utf8(rest[2..2 + n].to_vec()).unwrap());
                    (&rest[..2 + n], &rest[2 + n..])
                }
                0x13 | 0x21 | 0x22 => rest.split_at(2),
                0x27 | 0x11 => rest.split_at(4),
                other => panic!("unexpected CONNACK property {other:#x}"),
            };
            match id {
                0x22 => props.topic_alias_maximum = Some(u16::from_be_bytes([value[0], value[1]])),
                0x27 => {
                    props.maximum_packet_size =
                        Some(u32::from_be_bytes([value[0], value[1], value[2], value[3]]))
                }
                _ => {}
            }
            block = rest;
        }
        props
    }
}
