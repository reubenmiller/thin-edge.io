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
#[cfg(test)]
mod session_tests;
mod snapshot;
mod topic;

use crate::connections;
use crate::connections::Acceptor;
use crate::connections::Io;
use crate::jetstream;
use crate::jetstream::api::subject_matches;
use crate::jetstream::Router;
use crate::limits::Budget;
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
use crate::server::wait_for_room;
use crate::server::Blocked;
use crate::server::Broker;
use crate::server::ClientHandle;
use crate::server::DeliveryLog;
use crate::server::Outbound;
use crate::server::ReadSize;
use crate::server::Storing;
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
use portable_atomic::AtomicU64;
use retained::Cursor;
use retained::Next;
use retained::RetainedStore;
use snapshot::Exchanges;
use snapshot::SavedFilter;
use snapshot::SavedInflight;
use snapshot::SavedSession;
use snapshot::Snapshot;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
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
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;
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
/// How long a client waits for the previous connection with its client id to
/// end. That takes no time unless the disk hangs.
const TAKEOVER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a client that is to be disconnected gets to take what is left
const FAREWELL_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a client may take none of what is sent to it before it is
/// disconnected. NATS clients get 10 seconds. MQTT clients have a keep alive
/// to tell whether they are there, and may pause for longer while they handle
/// a message; this is for those without one, or that only write.
#[cfg(not(test))]
const WRITE_DEADLINE: Duration = Duration::from_secs(60);
#[cfg(test)]
const WRITE_DEADLINE: Duration = Duration::from_secs(20);
/// Messages are encoded for a client while less than this waits to be written
const WRITE_BUFFER: usize = 64 * 1024;
/// Answers a client may leave unread before nothing more is read from it
const MAX_UNREAD_ANSWERS: usize = 256 * 1024;
/// Refused filters that are logged as warnings, per connection
const MAX_REFUSALS_LOGGED: usize = 10;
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
    /// What clients published before they disconnected and subscribers still
    /// have no room for, by client id. It goes first if the client is back.
    held_up: Mutex<HashMap<String, JoinHandle<()>>>,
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
    /// Bytes queued for all sessions
    budget: Arc<Budget>,
    state_file: Option<Utf8PathBuf>,
    autosave: Duration,
    /// Changes to the saved state so far
    changes: AtomicU64,
    /// Those of them that are saved
    saved: AtomicU64,
    /// One save at a time, as they write the same file. Holds the changes
    /// that the last one covered, whether it failed or not.
    saving: Arc<tokio::sync::Mutex<u64>>,
    /// Closes every connection, on shutdown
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
        /// Ends the connection that waits to take the session over
        waiting: Option<CancellationToken>,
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
    /// What they take, and the most that is sent before the client acknowledges
    /// some of it, though one message always is
    inflight_bytes: usize,
    max_inflight_bytes: usize,
    /// Those of them still to be sent again on this connection, oldest first
    resending: VecDeque<u16>,
    /// Messages sent so far, to send them again in the same order
    sent: u64,
    /// Waiting for an inflight slot
    queued: VecDeque<Outgoing>,
    /// How many at the front of `queued` count towards the limits of the
    /// session's queue ([ClientHandle::set_kept]), and their size
    kept: (usize, usize),
    /// Retained messages still to be sent for its filters, by the number in
    /// [Filter::retained], each once `received` has reached the number next
    /// to it. Also kept while the client is offline: it may take the session
    /// up again without subscribing again.
    retained: BTreeMap<u64, (u64, Cursor)>,
    /// Messages taken out of `rx` so far
    received: u64,
    /// Messages at the front of `rx` that were routed before the user of this
    /// connection was known, who may not be allowed to receive them
    unchecked: usize,
    /// QoS 2 publishes received and not yet released, to drop duplicates.
    /// Not those that were refused: the client may send them again
    incoming_qos2: HashSet<u16>,
    /// Those of them that a stream is still to answer, by the number that the
    /// answer comes with. It may come after the client reconnected.
    unanswered: VecDeque<(u64, u16)>,
    next_pid: u16,
    /// Holds the messages owed to a persistent session
    journal: Option<Arc<Journal>>,
    /// PUBACKs and PUBRECs for the client's publishes, sent in order once
    /// each publish is stored
    acks: VecDeque<PendingAck>,
    next_ack: u64,
    /// Set from the client's first publish to a subject that a stream stores:
    /// it takes memory, and most clients never need it
    store_acks: Option<StoreAcks>,
    /// A stream refused the last publish, which was logged
    refused: bool,
    /// Filters refused on this connection because the broker, unlike others,
    /// does not support them
    refused_filters: usize,
    /// Subscriptions changed: save them before answering
    save_now: bool,
    /// A publish added records to the journal since the last commit started
    commit_now: bool,
    /// Acks numbered below this have their journal records committed
    committed_below: u64,
    /// Journal sequences of messages that the client acknowledged, to be deleted
    /// together once all that it sent is handled
    acknowledged: Vec<u64>,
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
    /// Ends the task that waits for the next of the two below, when the
    /// client is back or the session ends
    timer: Option<DropGuard>,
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
    /// The store ack it waits for, if a stream stores the message
    waits_for: Option<u64>,
    /// Routing it added journal records, which must be committed first
    journaled: bool,
}

/// Where JetStream sends the store acks for the publishes of a session
struct StoreAcks {
    /// `$MQTT.ack.<id>.`, followed by the number of the publish
    prefix: Bytes,
    sub: Arc<Subscription>,
    rx: mpsc::Receiver<Outbound>,
}

impl StoreAcks {
    fn new(broker: &Broker) -> StoreAcks {
        let (tx, rx) = mpsc::channel(STORE_ACK_QUEUE);
        let handle = ClientHandle::new(broker.next_client_id(), tx, true);
        let prefix = Bytes::from(format!("$MQTT.ack.{}.", handle.id));
        let subject = Bytes::from([&prefix[..], b"*"].concat());
        let sub = Subscription::new(handle, subject, 0, None, None);
        broker.add_subscription(&sub);
        StoreAcks { prefix, sub, rx }
    }

    /// The next one, or nothing for as long as no publish was stored
    async fn next(acks: &mut Option<StoreAcks>) -> Option<Outbound> {
        match acks {
            Some(acks) => acks.rx.recv().await,
            None => std::future::pending().await,
        }
    }

    fn try_next(acks: &mut Option<StoreAcks>) -> Option<Outbound> {
        acks.as_mut()?.rx.try_recv().ok()
    }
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
                debug!(
                    "Failed to queue a message for MQTT session {:?}: {e}",
                    self.client_id
                );
                None
            }
        }
    }

    fn forget(&self, seq: u64) {
        if let Err(e) = self.journal.remove(seq) {
            debug!("Failed to remove a delivered message from the MQTT queue: {e}");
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
    /// What its subscriptions do not deliver ([Session::deny])
    deny: Option<Arc<Vec<Bytes>>>,
    /// The entry in [Session::retained] with its retained messages, if any
    /// are still to be sent
    retained: u64,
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
    // Leaf nodes send it to the hub as part of a line
    if !topic::is_text(group) {
        return Err(TopicError::InvalidCharacter);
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
    /// About how much memory it takes while it is queued
    fn size(&self) -> usize {
        let headers = self.extra.as_ref().and_then(|e| e.headers.as_ref());
        self.topic.len() + self.payload.len() + headers.map_or(0, |h| h.len()) + 128
    }

    /// Copies it out of the buffer it was read into, which it is a slice of and
    /// keeps in memory
    fn compact(&mut self) {
        let copy = |bytes: &mut Bytes| *bytes = Bytes::copy_from_slice(bytes);
        copy(&mut self.payload);
        if let Some(extra) = &mut self.extra {
            extra.headers.iter_mut().for_each(copy);
            extra.reply.iter_mut().for_each(copy);
        }
    }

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
            if topic::is_valid_topic(&topic) {
                props.response_topic = Some(topic);
            }
        }
        if extra.sub_id > 0 {
            props.subscription_ids.push(extra.sub_id);
        }
        props
    }
}

/// A QoS 1 or 2 message that the client has not fully acknowledged
struct Inflight {
    /// Its place in the order in which messages were sent. Packet ids do not
    /// tell, as they start again from 1.
    n: u64,
    state: Exchange,
}

enum Exchange {
    /// Waiting for PUBACK (QoS 1) or PUBREC (QoS 2)
    Sent(Outgoing),
    /// PUBREL sent, waiting for PUBCOMP; holds the journal sequence
    Released(u64),
}

impl Inflight {
    /// About how much memory it takes besides its entry
    fn size(&self) -> usize {
        match &self.state {
            Exchange::Sent(m) => m.size(),
            Exchange::Released(_) => 0,
        }
    }

    fn seq(&self) -> u64 {
        match &self.state {
            Exchange::Sent(m) => m.seq,
            Exchange::Released(seq) => *seq,
        }
    }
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
    /// The broker is stopping: the session is kept, and the will is published,
    /// as by mosquitto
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

    #[error("It took no data for {WRITE_DEADLINE:?}")]
    Stalled,

    #[error("The previous connection with this client id did not end")]
    SessionBusy,

    /// The client is not to take its publish for stored. It sends it again
    /// when it reconnects
    #[error("Its messages cannot be stored")]
    NotStored,

    #[error("The JWT it logged in with has expired")]
    AuthenticationExpired,
}

impl MqttError {
    /// The reason code of the DISCONNECT that tells an MQTT 5 client
    fn reason(&self) -> Option<u8> {
        match self {
            MqttError::Io(_)
            | MqttError::NotConnected
            | MqttError::Stalled
            | MqttError::SessionBusy => None,
            MqttError::Codec(e) => Some(e.reason()),
            MqttError::Topic(_) => Some(reason::TOPIC_NAME_INVALID),
            MqttError::Protocol(_) => Some(reason::PROTOCOL_ERROR),
            MqttError::TopicAlias(_) => Some(reason::TOPIC_ALIAS_INVALID),
            MqttError::KeepAlive => Some(reason::KEEP_ALIVE_TIMEOUT),
            MqttError::TakenOver => Some(reason::SESSION_TAKEN_OVER),
            MqttError::NotStored => Some(reason::QUOTA_EXCEEDED),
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
            .unwrap_or(SESSION_QUEUE)
            // More than that makes the queue panic
            .min(tokio::sync::Semaphore::MAX_PERMITS);
        let limits = broker.limits;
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
        let logs: Vec<Arc<Journal>> = journal.iter().chain(retained.log()).cloned().collect();
        for log in &logs {
            log.keep_recent(limits.recent);
        }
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
            held_up: Mutex::new(HashMap::new()),
            persistent: Mutex::new(HashMap::new()),
            max_packet,
            max_keepalive,
            session_queue,
            session_queue_bytes: limits.session,
            budget: Arc::new(Budget::new(limits.sessions)),
            state_file,
            autosave,
            changes: AtomicU64::new(0),
            saved: AtomicU64::new(0),
            saving: Arc::default(),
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
                Ok(snapshot) => {
                    let mid_exchange = snapshot.sessions.iter().any(|s| s.exchanges.is_some());
                    mqtt.restore(snapshot, owed);
                    // The packet ids in use are out of date from now on, and
                    // would do harm if they were read again after a crash.
                    if mid_exchange {
                        if let Err(e) = mqtt.snapshot(false).save(path) {
                            error!("Failed to save MQTT state: {e}");
                            mqtt.mark_dirty();
                        }
                    }
                }
                Err(e) => error!("Cannot read MQTT state from {path}; starting empty: {e}"),
            }
        }
        let mqtt = Arc::new(mqtt);
        // Restored sessions that expire end that long after the restart.
        for slot in mqtt.sessions.lock().unwrap().values_mut() {
            if let Slot::Offline(session) = slot {
                mqtt.schedule(session);
            }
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
            session.handle.set_online(false);
            for f in &saved.filters {
                let Ok((subjects, group)) = filter_subjects(&f.filter) else {
                    warn!(
                        "Dropping the subscription of MQTT session {:?} to an invalid filter",
                        saved.client_id
                    );
                    continue;
                };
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
            let owed = owed.remove(&saved.client_id).unwrap_or_default();
            session.restore(owed, saved.exchanges);
            persistent.insert(
                saved.client_id.clone(),
                (saved.expiry, session.saved_filters()),
            );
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
            handle: ClientHandle::session(
                self.broker.next_client_id(),
                tx,
                self.session_queue_bytes,
                self.budget.clone(),
            ),
            rx,
            filters: BTreeMap::new(),
            inflight: BTreeMap::new(),
            inflight_bytes: 0,
            max_inflight_bytes: self.session_queue_bytes,
            resending: VecDeque::new(),
            sent: 0,
            queued: VecDeque::new(),
            kept: (0, 0),
            retained: BTreeMap::new(),
            received: 0,
            unchecked: 0,
            incoming_qos2: HashSet::new(),
            unanswered: VecDeque::new(),
            next_pid: 0,
            journal,
            acks: VecDeque::new(),
            next_ack: 0,
            store_acks: None,
            refused: false,
            refused_filters: 0,
            save_now: false,
            commit_now: false,
            committed_below: 0,
            acknowledged: Vec::new(),
            blocked: Vec::new(),
            max_inflight: MAX_INFLIGHT,
            max_packet: usize::MAX,
            aliases_in: Vec::new(),
            aliases_out: Aliases::default(),
            timer: None,
            expires_at: None,
            will: None,
        }
    }

    /// The state to save; queued and retained messages have their own logs.
    /// The packet ids in use are included when the broker is `stopping`: they
    /// change with every message, so at any other time they would be out of
    /// date when they are read.
    fn snapshot(&self, stopping: bool) -> Snapshot {
        let mut exchanges: HashMap<String, Exchanges> = HashMap::new();
        if stopping {
            for (client_id, slot) in self.sessions.lock().unwrap().iter() {
                if let Slot::Offline(session) = slot {
                    exchanges.extend(session.exchanges().map(|e| (client_id.clone(), e)));
                }
            }
        }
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
                exchanges: exchanges.remove(client_id),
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
        self.changes.load(Ordering::Acquire) != self.saved.load(Ordering::Acquire)
    }

    /// Syncs what is at least `age` old in the journals, off the async runtime
    async fn sync_journal(&self, age: Duration) {
        for log in &self.logs {
            log.clone().sync(age).await;
            // What was acknowledged is deleted, but the store may still have
            // that in memory only: the message would come back
            log.clone().commit().await;
        }
    }

    /// Commits every journal; see [Journal::commit]. Returns whether publishers
    /// may be told that their messages are stored.
    ///
    /// Without `sync_always` they are, whatever happens: a full disk would
    /// otherwise stop the device from working, where mosquitto goes on.
    fn commit_logs(&self) -> impl std::future::Future<Output = bool> + Send + 'static {
        let logs = self.logs.clone();
        let sync_always = self.sync_always;
        async move {
            let mut stored = true;
            for log in logs {
                stored &= log.commit().await;
            }
            stored || !sync_always
        }
    }

    /// Records that the journals did not take so far
    fn log_refusals(&self) -> u64 {
        self.logs.iter().map(|log| log.refused()).sum()
    }

    /// Writes to the journals so far, to tell whether routing a message wrote any
    fn log_writes(&self) -> u64 {
        self.logs.iter().map(|log| log.writes()).sum()
    }

    /// Saves the state with every change made so far. If a save that covers
    /// them ran while this one waited for its turn, that is enough: many
    /// clients that subscribe at once share a few saves.
    ///
    /// A failure is logged, and saving is tried again on the next tick: a
    /// client gets its SUBACK even when the disk is full.
    async fn save(self: &Arc<Self>) {
        let wanted = self.changes.load(Ordering::Acquire);
        self.save_unless(|tried| tried >= wanted, false).await
    }

    async fn save_unless(self: &Arc<Self>, enough: impl Fn(u64) -> bool, stopping: bool) {
        let Some(path) = self.state_file.clone() else {
            return;
        };
        let mut tried = self.saving.clone().lock_owned().await;
        if enough(*tried) {
            return;
        }
        let mqtt = self.clone();
        // It keeps the lock until the file is written, even if nobody waits
        // for it any more
        let saved = tokio::task::spawn_blocking(move || {
            // Counted before the state is read, so it has all these changes
            let changes = mqtt.changes.load(Ordering::Acquire);
            *tried = changes;
            mqtt.snapshot(stopping).save(&path)?;
            mqtt.saved.store(changes, Ordering::Release);
            Ok::<(), snapshot::SnapshotError>(())
        })
        .await;
        match saved {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!("Failed to save MQTT state: {e}"),
            Err(e) => error!("Failed to save MQTT state: {e}"),
        }
    }

    /// Closes every connection, publishes the wills and saves the state
    pub async fn shutdown(self: &Arc<Self>) {
        self.stopping.cancel();
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while Instant::now() < deadline {
            let busy = self
                .sessions
                .lock()
                .unwrap()
                .values_mut()
                // All of them, as the time may be over before the first is settled
                .fold(false, |busy, slot| {
                    busy | match slot {
                        Slot::Online { .. } => true,
                        Slot::Offline(session) => session.settle(self.sync_always),
                    }
                });
            if !busy {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Wills whose delay has not passed yet: as mosquitto, sent now, as
        // nothing would send them after the restart
        let delayed: Vec<(Box<Will>, u64)> = self
            .sessions
            .lock()
            .unwrap()
            .values_mut()
            .filter_map(|slot| match slot {
                Slot::Offline(session) => Some((session.will.take()?, session.handle.id)),
                Slot::Online { .. } => None,
            })
            .collect();
        for (will, from) in delayed {
            self.publish_will(*will, from);
        }
        self.save_unless(|_| false, true).await;
        self.sync_journal(Duration::ZERO).await;
    }

    fn mark_dirty(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }

    fn set_persistent_filters(&self, session: &Session) {
        if !session.persistent {
            return;
        }
        let state = (session.expiry, session.saved_filters());
        let mut persistent = self.persistent.lock().unwrap();
        if persistent.get(&session.client_id) != Some(&state) {
            persistent.insert(session.client_id.clone(), state);
            self.mark_dirty();
        }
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
    /// the sessions and retained messages of the main listener. Its clients may
    /// not administrate the broker, see [Authenticator::for_extra_listener]
    pub async fn serve_external(
        self: Arc<Self>,
        listener: TcpListener,
        tls: Option<Tls>,
        auth: Authenticator,
        shutdown: CancellationToken,
    ) {
        let auth = auth.for_extra_listener();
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
        if save && self.state_file.is_some() {
            // Not in the loop below, as nobody could connect while the disk is slow
            tokio::spawn(self.clone().save_periodically(shutdown.clone()));
        }
        let acceptor = Acceptor::new(listener, self.broker.connections(), "an MQTT");
        loop {
            let (stream, peer, admission) = tokio::select! {
                accepted = acceptor.accept() => accepted,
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

    /// Saves the state, and moves what is still owed from RAM to the disk
    async fn save_periodically(self: Arc<Self>, shutdown: CancellationToken) {
        // Records younger than half the interval wait for the next tick, half
        // an interval later: messages in delivery just now stay off the disk,
        // and no record waits longer than the interval.
        let age = self.autosave / 2;
        let mut autosave = tokio::time::interval(age.max(Duration::from_millis(1)));
        autosave.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = autosave.tick() => {}
                // Saved once more when the connections are closed
                _ = shutdown.cancelled() => return,
            }
            if self.needs_saving() {
                self.save_unless(|_| false, false).await;
            }
            self.sync_journal(age).await;
        }
    }

    /// Serves a TCP client, over TLS if it is configured
    async fn serve_socket(
        self: Arc<Self>,
        mut stream: tokio::net::TcpStream,
        security: &Security,
    ) -> Result<(), MqttError> {
        let peer = stream.peer_addr().ok();
        let Some(tls) = &security.tls else {
            return self
                .serve_connection(&mut stream, peer, Vec::new(), &security.auth)
                .await;
        };
        // Boxed, as connections without TLS would take the memory for it too
        Box::pin(async move {
            let mut stream = tokio::time::timeout(tls.timeout, tls.acceptor.accept(stream))
                .await
                .map_err(|_| MqttError::NotConnected)??;
            let identities = stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|cert| certificate_identities(cert))
                .unwrap_or_default();
            self.serve_connection(&mut stream, peer, identities, &security.auth)
                .await
        })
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
    pub(crate) async fn serve_connection(
        self: Arc<Self>,
        stream: &mut dyn Io,
        peer: Option<std::net::SocketAddr>,
        certificate: Vec<String>,
        auth: &Authenticator,
    ) -> Result<(), MqttError> {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut rbuf = BytesMut::with_capacity(READ_BUFFER);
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
        // As mosquitto. They end up in the log, where a line break could
        // pass off the rest as another message
        if !topic::is_text(connect.client_id.as_bytes()) {
            return Self::refuse(&mut writer, level, reason::CLIENT_ID_NOT_VALID).await;
        }
        let user_name = connect.username.as_deref().unwrap_or_default();
        if !topic::is_text(user_name.as_bytes()) {
            return Self::refuse(&mut writer, level, reason::BAD_USER_NAME_OR_PASSWORD).await;
        }
        if connect.props.auth_method.is_some() {
            debug!(
                "Refusing MQTT client {:?}: enhanced authentication is not supported",
                brief(&connect.client_id)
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
        let id = brief(&connect.client_id);
        let mut keep_alive = connect.keep_alive;
        if let Some(max) = self.max_keepalive {
            if keep_alive == 0 || keep_alive > max {
                if !v5 {
                    // MQTT 3.1.1 cannot tell the client, so it is refused, as by mosquitto.
                    info!(
                        "Refusing MQTT client {id:?}: keep alive {keep_alive}s is not within max_keepalive {max}s"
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
                    "MQTT client {id:?} failed to authenticate as {:?}",
                    brief(connect.username.as_deref().unwrap_or_default())
                );
                return Self::refuse(&mut writer, level, reason::NOT_AUTHORIZED).await;
            }
        };
        connections::logged_in();
        let will = match connect.will.take() {
            Some(will) => self.check_will(id, &user, will),
            None => None,
        };
        let expiry = match (v5, connect.clean_start) {
            (true, _) => connect.props.session_expiry.unwrap_or(0),
            (false, true) => 0,
            (false, false) => NEVER,
        };

        let conn = self.broker.next_client_id();
        let kick = CancellationToken::new();
        let taken = self
            .take_session(&connect, conn, &kick, expiry, &mut reader, &mut rbuf)
            .await;
        let (mut session, present, ended_will) = match taken {
            Err(e @ MqttError::SessionBusy) => {
                warn!("Refusing MQTT client {id:?}: {e}");
                return Self::refuse(&mut writer, level, reason::SERVER_UNAVAILABLE).await;
            }
            taken => taken?,
        };
        if let Some(will) = ended_will {
            self.publish_will(*will, session.handle.id);
        }
        session.handle.set_online(true);
        session.set_user(&self.broker, &self.rap_filters, user);
        session.resume_retained(&self.retained);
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
        session.refused_filters = 0;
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
            "New client connected from {} as {id} (p{}, c{}, k{keep_alive}{}).",
            peer.map_or_else(|| "unknown".to_string(), |p| p.to_string()),
            match level {
                3 => 1,
                4 => 2,
                other => other,
            },
            u8::from(connect.clean_start),
            connect
                .username
                .as_ref()
                .map_or(String::new(), |u| format!(", u'{}'", brief(u))),
        );
        debug!("MQTT client {id:?}: session expiry {expiry}, resumed: {present}");
        if v5 {
            props.topic_alias_maximum = Some(TOPIC_ALIAS_MAXIMUM);
            let max_packet = self.max_packet + 2;
            if max_packet < codec::PROTOCOL_MAX_PACKET {
                props.maximum_packet_size = Some(max_packet as u32);
            }
        }
        // Written, or being written, to the client
        let mut out = BytesMut::new();
        codec::encode_connack(&mut out, level, present, reason::SUCCESS, &props);

        session.acks.clear();
        session.settle(self.sync_always);

        let mut waiting = self.held_up.lock().unwrap().remove(&connect.client_id);
        let result = self
            .run(
                &mut session,
                &mut waiting,
                keep_alive,
                &kick,
                &mut reader,
                &mut writer,
                rbuf,
                &mut out,
            )
            .await;
        // Held for subscribers when a later packet ended the connection
        if !session.blocked.is_empty() {
            let blocked = std::mem::take(&mut session.blocked);
            waiting = Some(tokio::spawn(wait_for_room(blocked)));
        }
        if let Some(waiting) = waiting {
            let mut held_up = self.held_up.lock().unwrap();
            // Those of clients that did not come back
            held_up.retain(|_, waiting| !waiting.is_finished());
            held_up.insert(connect.client_id.clone(), waiting);
        }
        match &result {
            Err(MqttError::Codec(CodecError::TooLarge(size))) => warn!(
                "Disconnecting MQTT client {id:?}: it sent a packet of {size} bytes, more than the {} allowed",
                self.max_packet
            ),
            Err(e @ (MqttError::Protocol(_) | MqttError::TopicAlias(_) | MqttError::Codec(_))) => {
                warn!("Disconnecting MQTT client {id:?}: {e}")
            }
            _ => {}
        }
        // An MQTT 5 client is told why the broker closes the connection.
        let code = match &result {
            Ok(Closed::Shutdown) => Some(reason::SERVER_SHUTTING_DOWN),
            Ok(_) => None,
            Err(e) => e.reason(),
        };
        let farewell = async {
            if let (true, Some(code)) = (v5, code) {
                // After the packet that is being written, if any
                codec::encode_disconnect(&mut out, code);
                let mut written = 0;
                let send = drain(&mut writer, &mut out, &mut written);
                let _ = tokio::time::timeout(FAREWELL_TIMEOUT, send).await;
            }
        };

        match &result {
            Ok(Closed::Normal | Closed::WithWill) => {
                info!("Received DISCONNECT from {id}");
                info!("Client {id} disconnected.");
            }
            Ok(Closed::Shutdown) => {}
            Err(MqttError::Io(_) | MqttError::NotConnected) => {
                info!("Client {id} closed its connection.")
            }
            Err(MqttError::KeepAlive | MqttError::Stalled) => {
                info!("Client {id} has exceeded timeout, disconnecting.")
            }
            Err(MqttError::TakenOver) => {
                info!("Client {id} already connected, closing old connection.")
            }
            Err(e) => info!("Client {id} disconnected: {e}."),
        }
        let will = match result {
            Ok(Closed::Normal) => None,
            Ok(Closed::WithWill | Closed::Shutdown) | Err(_) => will,
        };
        if matches!(result, Ok(Closed::Shutdown)) {
            // The broker does not wait for connections without a session
            farewell.await;
            self.release(&connect.client_id, conn, session, will);
        } else {
            // A new connection does not have to wait for a client that is gone
            self.release(&connect.client_id, conn, session, will);
            farewell.await;
        }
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
    ///
    /// Something is `waiting` while subscribers have no room for what the
    /// client published, maybe before it reconnected. It is not read from,
    /// nor are its publishes acknowledged. A task, as the messages must reach
    /// the subscribers whatever becomes of the client.
    ///
    /// Everything that can take long is a branch of the loop: writing to a
    /// client that does not read, waiting for subscribers without room, and
    /// saving the subscriptions. So the connection always notices when its
    /// client reconnects or is silent for too long, and when the broker stops.
    #[allow(clippy::too_many_arguments)]
    async fn run<R, W>(
        self: &Arc<Self>,
        session: &mut Session,
        waiting: &mut Option<JoinHandle<()>>,
        keep_alive: u16,
        kick: &CancellationToken,
        reader: &mut R,
        writer: &mut W,
        mut rbuf: BytesMut,
        out: &mut BytesMut,
    ) -> Result<Closed, MqttError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        // Encoded for the client; moved to `out` once it may be sent
        let mut wbuf = BytesMut::new();
        session.resend(&mut wbuf);

        // The client must send something within 1.5 times its keep alive.
        let keep_alive_timeout = Duration::from_millis(u64::from(keep_alive) * 1500);
        let deadline = tokio::time::sleep(keep_alive_timeout);
        tokio::pin!(deadline);
        let mut read_size = ReadSize::default();
        // Packets that came along with the CONNECT are not read again
        let mut received = !rbuf.is_empty();

        // `out` is not yet written and flushed, and the client must have taken
        // some of it by the write deadline
        let mut writing = true;
        let (mut written, mut written_before) = (0, 0);
        let write_deadline = tokio::time::sleep(WRITE_DEADLINE);
        tokio::pin!(write_deadline);
        // Bytes answered to the client since it last took everything
        let mut answers = 0;

        // Its subscriptions are being saved: the SUBACK has to wait
        let mut saving: Option<JoinHandle<()>> = None;
        let mut commit: Option<JoinHandle<bool>> = None;
        let mut committing_below = 0;

        loop {
            if waiting.is_none() && std::mem::take(&mut received) {
                let before = wbuf.len();
                let handled = self.handle_all(&mut rbuf, session, &mut wbuf);
                session.forget_acknowledged();
                let closed = handled?;
                answers += wbuf.len() - before;
                if !session.blocked.is_empty() {
                    let blocked = std::mem::take(&mut session.blocked);
                    *waiting = Some(tokio::spawn(wait_for_room(blocked)));
                }
                if std::mem::take(&mut session.save_now) {
                    let mqtt = self.clone();
                    saving = Some(tokio::spawn(async move { mqtt.save().await }));
                }
                if let Some(closed) = closed {
                    let commit_now = session.commit_now.then(|| self.commit_logs());
                    let settled = tokio::spawn(async move {
                        if let Some(saving) = saving {
                            let _ = saving.await;
                        }
                        let mut stored = true;
                        if let Some(commit) = commit {
                            stored = matches!(commit.await, Ok(true));
                        }
                        if let Some(commit) = commit_now {
                            stored &= commit.await;
                        }
                        stored
                    });
                    let settled = async {
                        if let Some(task) = waiting {
                            let _ = task.await;
                            *waiting = None;
                        }
                        settled.await
                    };
                    tokio::select! {
                        stored = settled => {
                            if !matches!(stored, Ok(true)) {
                                return Err(MqttError::NotStored);
                            }
                            session.committed_below = session.next_ack;
                            session.flush_acks(&mut wbuf);
                            out.extend_from_slice(&wbuf);
                            // It may well be gone, which is fine after a DISCONNECT
                            let send = drain(writer, out, &mut written);
                            let _ = tokio::time::timeout(FAREWELL_TIMEOUT, send).await;
                        }
                        _ = kick.cancelled() => {}
                        _ = self.stopping.cancelled() => {}
                    }
                    return Ok(closed);
                }
                if rbuf.is_empty() && rbuf.capacity() > SHRINK_ABOVE.max(read_size.0) {
                    rbuf = BytesMut::with_capacity(read_size.0);
                }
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
                    // Always true: only `sync_always` holds an ack back
                    self.commit_logs().await;
                    session.committed_below = committing_below;
                }
            }

            if saving.is_none() {
                if waiting.is_none() {
                    let before = wbuf.len();
                    session.flush_acks(&mut wbuf);
                    answers += wbuf.len() - before;
                }
                if out.len() < WRITE_BUFFER {
                    session.pump(&self.retained, &mut wbuf);
                }
                if !wbuf.is_empty() {
                    if out.is_empty() {
                        std::mem::swap(out, &mut wbuf);
                    } else {
                        out.extend_from_slice(&wbuf);
                    }
                    wbuf.clear();
                    if !writing {
                        writing = true;
                        written_before = written;
                        write_deadline
                            .as_mut()
                            .reset(Instant::now() + WRITE_DEADLINE);
                    }
                }
            }
            if writing {
                // Mostly there is room, so this is all it takes
                tokio::select! {
                    biased;
                    done = drain(writer, out, &mut written) => {
                        done?;
                        writing = false;
                    }
                    _ = std::future::ready(()) => {}
                }
            }
            if !writing {
                answers = 0;
                for buf in [&mut *out, &mut wbuf] {
                    if buf.is_empty() && buf.capacity() > SHRINK_ABOVE {
                        *buf = BytesMut::new();
                    }
                }
            }

            if rbuf.capacity() - rbuf.len() < read_size.0 / 2 {
                rbuf.reserve(read_size.0.max(rbuf.len()));
            }
            // A client that takes nothing gets nothing more to answer to
            let answered = answers < MAX_UNREAD_ANSWERS;
            let reading = waiting.is_none() && saving.is_none();
            let room = out.len() < WRITE_BUFFER && answered;
            tokio::select! {
                read = reader.read_buf(&mut rbuf), if reading && answered => {
                    let read = read?;
                    if read == 0 {
                        return Err(MqttError::Io(std::io::ErrorKind::UnexpectedEof.into()));
                    }
                    read_size.after_read(read, self.broker.limits.read);
                    received = true;
                    if keep_alive > 0 {
                        deadline.as_mut().reset(Instant::now() + keep_alive_timeout);
                    }
                }
                done = drain(writer, out, &mut written), if writing => {
                    done?;
                    writing = false;
                }
                _ = &mut write_deadline, if writing => {
                    if written == written_before {
                        return Err(MqttError::Stalled);
                    }
                    written_before = written;
                    write_deadline
                        .as_mut()
                        .reset(Instant::now() + WRITE_DEADLINE);
                }
                _ = async { waiting.as_mut().expect("checked").await }, if waiting.is_some() => {
                    *waiting = None;
                    // It was not read from
                    deadline.as_mut().reset(Instant::now() + keep_alive_timeout);
                }
                _ = async { saving.as_mut().expect("checked").await }, if saving.is_some() => {
                    saving = None;
                    deadline.as_mut().reset(Instant::now() + keep_alive_timeout);
                }
                stored = async { commit.as_mut().expect("checked").await }, if commit.is_some() => {
                    commit = None;
                    if !matches!(stored, Ok(true)) {
                        return Err(MqttError::NotStored);
                    }
                    session.committed_below = committing_below;
                }
                Some(ack) = StoreAcks::next(&mut session.store_acks) => {
                    session.stored(&ack, self.sync_always)?;
                    while let Some(ack) = StoreAcks::try_next(&mut session.store_acks) {
                        session.stored(&ack, self.sync_always)?;
                    }
                }
                Some(out) = session.rx.recv(), if room && saving.is_none() && session.has_room() => {
                    let now = meta::now_ms();
                    session.deliver(out, &mut wbuf, now);
                    while wbuf.len() < WRITE_BUFFER && session.has_room() {
                        let Ok(out) = session.rx.try_recv() else { break };
                        session.deliver(out, &mut wbuf, now);
                    }
                    if session.rx.is_empty() {
                        session.handle.caught_up();
                    }
                }
                // More of what is queued can be encoded
                _ = std::future::ready(()), if room && saving.is_none() && session.can_pump() => {}
                _ = &mut deadline, if keep_alive > 0 && reading => return Err(MqttError::KeepAlive),
                _ = kick.cancelled() => return Err(MqttError::TakenOver),
                _ = expired(&session.user) => return Err(MqttError::AuthenticationExpired),
                _ = self.stopping.cancelled() => {
                    // The subscribers are going offline too, so it does not take long
                    if let Some(task) = waiting {
                        if tokio::time::timeout(FAREWELL_TIMEOUT, task).await.is_ok() {
                            *waiting = None;
                        }
                    }
                    return Ok(Closed::Shutdown);
                }
            }
        }
    }

    /// Handles the packets that were received in full, up to a DISCONNECT
    fn handle_all(
        &self,
        rbuf: &mut BytesMut,
        session: &mut Session,
        wbuf: &mut BytesMut,
    ) -> Result<Option<Closed>, MqttError> {
        while let Some(packet) = codec::decode(rbuf, self.max_packet, session.level)? {
            if let Some(how) = self.handle(packet, session, wbuf)? {
                return Ok(Some(how));
            }
        }
        Ok(None)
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
                session.complete(ack.pid);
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
                    session.complete(ack.pid);
                } else {
                    session.release(ack.pid);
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
                // After what waits for the client already
                let after = session.received + session.rx.len() as u64;
                for f in subscribe.filters {
                    let (subjects, group) = match filter_subjects(&f.filter) {
                        Ok(parts) => parts,
                        Err(e) => {
                            // Fine for other brokers, so the user has to know
                            if matches!(e, TopicError::NatsWildcard | TopicError::TooManyLevels) {
                                session.refused_filters += 1;
                                if session.refused_filters <= MAX_REFUSALS_LOGGED {
                                    warn!(
                                        "Refusing the subscription of MQTT client {:?} to {:?}: {e}",
                                        brief(&session.client_id),
                                        brief(&String::from_utf8_lossy(&f.filter))
                                    );
                                }
                            } else {
                                debug!("Refusing subscription to {:?}: {e}", f.filter);
                            }
                            codes.push(reason::TOPIC_FILTER_INVALID);
                            continue;
                        }
                    };
                    if group.is_some() && f.no_local {
                        return Err(MqttError::Protocol("No Local on a shared subscription"));
                    }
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
                        f.filter.clone(),
                        &subjects,
                        group,
                        request,
                    );
                    codes.push(qos);
                    if send_retained {
                        // Read now that the subscription is there: what is
                        // retained from now on is delivered by it
                        let missed = session.handle.missed();
                        let store = self.retained.lock().unwrap();
                        let cursor = store.cursor(f.filter, subjects, missed);
                        drop(store);
                        session.send_retained(cursor, after);
                    }
                }
                codec::encode_suback(wbuf, level, subscribe.pid, &codes);
                self.set_persistent_filters(session);
                session.save_now |= session.persistent && self.state_file.is_some();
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
                "Disconnecting MQTT client {:?}: invalid publish topic {:?}: {e}",
                brief(&session.client_id),
                brief(&String::from_utf8_lossy(&publish.topic))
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
        let first = publish.qos == 1 || !session.incoming_qos2.contains(&publish.pid);
        let writes = self.log_writes();
        let refusals = self.log_refusals();
        let n = session.next_ack;
        session.next_ack += 1;
        if session.store_acks.is_none() && self.broker.stores(&subject) {
            session.store_acks = Some(StoreAcks::new(&self.broker));
        }
        let ack_subject = session
            .store_acks
            .as_ref()
            .map(|acks| Bytes::from([&acks.prefix[..], n.to_string().as_bytes()].concat()));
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
        let storing = match allowed && first {
            true => self.route(
                &publish,
                subject,
                reply,
                from,
                ack_subject,
                Some(&mut session.blocked),
            ),
            false => Storing::No,
        };
        if storing == Storing::Refused {
            code = reason::QUOTA_EXCEEDED;
        }
        // MQTT 3.1.1 cannot be told that JetStream has no room, but sends the
        // message again when it is back
        let not_stored = (storing == Storing::Refused && !v5)
            || (self.sync_always && self.log_refusals() != refusals);
        // The first one of a duplicate, or of a retained message that is there
        // already, may not have been acknowledged because it could not be stored
        let journaled = self.log_writes() != writes || !first || publish.retain;
        session.commit_now |= journaled;
        if not_stored {
            return Err(MqttError::NotStored);
        }
        let mut waits_for = (storing == Storing::Acked).then_some(n);
        if !first {
            // A stream may still have to answer the first one
            let mut unanswered = session.unanswered.iter().rev();
            waits_for = unanswered
                .find(|(_, pid)| *pid == publish.pid)
                .map(|(n, _)| *n);
            // One answer is enough on the same connection
            if waits_for.is_some() && session.acks.iter().any(|a| a.waits_for == waits_for) {
                return Ok(());
            }
        } else if publish.qos == 2 && allowed && storing != Storing::Refused {
            session.incoming_qos2.insert(publish.pid);
            session
                .unanswered
                .extend(waits_for.map(|n| (n, publish.pid)));
        }
        session.acks.push_back(PendingAck {
            n,
            pid: publish.pid,
            reply: if publish.qos == 1 {
                Reply::PubAck
            } else {
                Reply::PubRec
            },
            reason: code,
            waits_for,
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
    ) -> Storing {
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

    /// Takes the client's session, starting a new one if needed and
    /// disconnecting a client still connected with the same client id;
    /// also returns whether an existing session was resumed, and the
    /// delayed will of a session that a clean start ended
    ///
    /// Only the latest client that asks for a session gets it. One that gave
    /// up while it waited, or that connected again meanwhile, does not take
    /// the session away from a later one.
    async fn take_session<R: AsyncRead + Unpin>(
        &self,
        connect: &Connect,
        conn: u64,
        kick: &CancellationToken,
        expiry: u32,
        reader: &mut R,
        rbuf: &mut BytesMut,
    ) -> Result<(Session, bool, Option<Box<Will>>), MqttError> {
        let deadline = Instant::now() + TAKEOVER_TIMEOUT;
        loop {
            let released = {
                let mut sessions = self.sessions.lock().unwrap();
                match sessions.get_mut(&connect.client_id) {
                    Some(Slot::Online {
                        conn: other_conn,
                        kick: other,
                        released,
                        waiting,
                    }) => {
                        if *other_conn > conn {
                            return Err(MqttError::TakenOver);
                        }
                        if let Some(earlier) = waiting.replace(kick.clone()) {
                            earlier.cancel();
                        }
                        other.cancel();
                        released.clone().notified_owned()
                    }
                    _ => {
                        let previous = sessions.insert(
                            connect.client_id.clone(),
                            Slot::Online {
                                conn,
                                kick: kick.clone(),
                                released: Arc::new(Notify::new()),
                                waiting: None,
                            },
                        );
                        let new = || self.new_session(connect.client_id.clone(), expiry > 0);
                        return Ok(match previous {
                            Some(Slot::Offline(mut session)) if !connect.clean_start => {
                                // Reconnected in time: the delayed will is not sent.
                                session.will = None;
                                session.expires_at = None;
                                session.timer = None;
                                (*session, true, None)
                            }
                            Some(Slot::Offline(mut session)) => {
                                let will = session.will.take();
                                session.discard(&self.broker);
                                self.forget_session(&connect.client_id);
                                (new(), false, will)
                            }
                            _ => (new(), false, None),
                        });
                    }
                }
            };
            debug!(
                "MQTT client {:?} connected again; closing the old connection",
                connect.client_id
            );
            tokio::pin!(released);
            loop {
                tokio::select! {
                    _ = &mut released => break,
                    _ = kick.cancelled() => return Err(MqttError::TakenOver),
                    _ = self.stopping.cancelled() => return Err(MqttError::NotConnected),
                    _ = tokio::time::sleep_until(deadline) => return Err(MqttError::SessionBusy),
                    // To notice when the client gives up
                    read = reader.read_buf(rbuf), if rbuf.len() < WRITE_BUFFER => {
                        if read? == 0 {
                            return Err(MqttError::NotConnected);
                        }
                    }
                }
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
        session.handle.set_online(false);
        let from = session.handle.id;
        let now = Instant::now();
        let mut publish_now = will;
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
                    if delay > 0 && !self.stopping.is_cancelled() {
                        let mut will = publish_now.take().expect("checked");
                        will.at = Some(now + Duration::from_secs(u64::from(delay)));
                        session.will = Some(will);
                    }
                    session.park();
                    session.expires_at = expires_at(now, session.expiry);
                    self.schedule(&mut session);
                    self.set_persistent_filters(&session);
                    sessions.insert(client_id.to_string(), Slot::Offline(Box::new(session)));
                }
                released.notify_waiters();
            }
        }
        if let Some(will) = publish_now {
            self.publish_will(*will, from);
        }
    }

    /// Calls [Mqtt::expire] for an offline session when its will is due or it
    /// ends, if it still waits for that then
    fn schedule(self: &Arc<Self>, session: &mut Session) {
        let will_at = session.will.as_ref().and_then(|w| w.at);
        let Some(at) = will_at.into_iter().chain(session.expires_at).min() else {
            session.timer = None;
            return;
        };
        let cancelled = self.stopping.child_token();
        session.timer = Some(cancelled.clone().drop_guard());
        let client_id = session.client_id.clone();
        let mqtt = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep_until(at) => {}
                _ = cancelled.cancelled() => return,
            }
            if let Some(mqtt) = mqtt.upgrade() {
                mqtt.expire(client_id, &cancelled);
            }
        });
    }

    /// Publishes the delayed will of an offline session once it is due, and
    /// ends the session once it expires (publishing its will if still held)
    fn expire(self: &Arc<Self>, client_id: String, cancelled: &CancellationToken) {
        let now = Instant::now();
        let mut will = None;
        let mut ended = false;
        let from = {
            let mut sessions = self.sessions.lock().unwrap();
            let Some(Slot::Offline(session)) = sessions.get_mut(&client_id) else {
                return;
            };
            // Under the lock, as the client may have come back just now
            if cancelled.is_cancelled() {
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
                    // Under the lock, or it would forget what a client that
                    // connects just now subscribes to
                    self.forget_session(&client_id);
                    ended = true;
                }
            } else {
                self.schedule(session);
            }
            from
        };
        if ended {
            debug!("MQTT session {client_id:?} expired");
        }
        if let Some(will) = will {
            self.publish_will(*will, from);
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

/// `topic` is that of a message, which a NATS client may have published on a
/// subject with a literal `*` or `>`
fn may_receive(user: &Option<Arc<User>>, topic: &[u8]) -> bool {
    user.as_ref()
        .is_none_or(|u| u.may_receive(&topic::convert(topic)))
}

/// The start of a name that a client chose, which can be 64 KiB long, for the log
fn brief(name: &str) -> &str {
    name.char_indices()
        .nth(100)
        .map_or(name, |(end, _)| &name[..end])
}

/// The subjects of a topic filter, and the queue group if it is that of a
/// shared subscription
fn filter_subjects(filter: &Bytes) -> Result<(Vec<Bytes>, Option<Bytes>), TopicError> {
    let (group, inner) = shared(filter)?;
    let subjects = topic::filter_to_subjects(&inner)?;
    // Named after the whole filter, `$share/<group>/<filter>`: members of a
    // group with another filter are another shared subscription
    Ok((subjects, group.map(|_| topic::queue_group(filter))))
}

/// Writes `out` to the client, counting the bytes in `written`. Can be
/// cancelled: what it has not written is left in `out`.
async fn drain<W>(writer: &mut W, out: &mut BytesMut, written: &mut u64) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    while !out.is_empty() {
        match writer.write_buf(out).await? {
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            n => *written += n as u64,
        }
    }
    writer.flush().await
}

fn forget(journal: &Option<Arc<Journal>>, seq: u64) {
    if let (Some(journal), true) = (journal, seq > 0) {
        if let Err(e) = journal.remove(seq) {
            debug!("Failed to remove a delivered message from the MQTT queue: {e}");
        }
    }
}

impl Session {
    /// The message with this journal sequence is no longer owed
    fn forget(&self, seq: u64) {
        forget(&self.journal, seq)
    }

    /// Ends the session: removes its subscriptions and what it was owed
    fn discard(mut self, broker: &Broker) {
        self.remove_subscriptions(broker);
        if let Some(acks) = &self.store_acks {
            broker.remove_subscription(&acks.sub);
        }
        self.rx.close();
        while let Ok(out) = self.rx.try_recv() {
            self.forget(out.seq);
        }
        for m in &self.queued {
            self.forget(m.seq);
        }
        for m in self.inflight.values() {
            self.forget(m.seq());
        }
    }

    fn saved_filters(&self) -> Vec<SavedFilter> {
        self.filters
            .iter()
            .map(|(f, filter)| SavedFilter {
                filter: f.clone(),
                options: filter.options,
                sub_id: filter.sub_id,
            })
            .collect()
    }

    /// The packet ids in use, if there are any
    fn exchanges(&self) -> Option<Exchanges> {
        let mut inflight: Vec<_> = self.inflight.iter().collect();
        inflight.sort_by_key(|(_, m)| m.n);
        // Whether these are stored will not be known after a restart
        let unanswered: HashSet<u16> = self.unanswered.iter().map(|(_, pid)| *pid).collect();
        let exchanges = Exchanges {
            last_pid: self.next_pid,
            incoming: self
                .incoming_qos2
                .difference(&unanswered)
                .copied()
                .collect(),
            outgoing: inflight
                .into_iter()
                .map(|(pid, m)| SavedInflight {
                    pid: *pid,
                    seq: m.seq(),
                    released: matches!(m.state, Exchange::Released(_)),
                })
                .collect(),
        };
        (exchanges != Exchanges::default()).then_some(exchanges)
    }

    /// Queues the messages that the session was owed when the broker stopped,
    /// and takes up the exchanges that were not finished
    fn restore(&mut self, owed: Vec<journal::Owed>, exchanges: Option<Exchanges>) {
        let mut owed: BTreeMap<u64, Outgoing> = owed
            .into_iter()
            .map(|m| {
                let message = Outgoing {
                    topic: m.topic,
                    payload: m.payload,
                    qos: m.qos,
                    retain: m.retain,
                    seq: m.seq,
                    extra: (m.extra != Extra::default()).then(|| Box::new(m.extra)),
                };
                (m.seq, message)
            })
            .collect();
        match exchanges {
            Some(exchanges) => {
                self.next_pid = exchanges.last_pid;
                self.incoming_qos2.extend(exchanges.incoming);
                for m in exchanges.outgoing {
                    let message = owed.remove(&m.seq);
                    let state = match (m.released, message) {
                        (true, _) => Exchange::Released(m.seq),
                        (false, Some(message)) => Exchange::Sent(message),
                        // A retained message, which is not in the journal
                        (false, None) => continue,
                    };
                    self.track(m.pid, state);
                }
            }
            // After a crash, the client may still hold QoS 2 messages under
            // ids that are not known any more, and would take another message
            // with one of these for the same. There are 100 at most, so start
            // anywhere rather than again at 1, where the last ones may be.
            None => self.next_pid = fastrand::u16(..),
        }
        self.queued = owed.into_values().collect();
        self.count_kept();
    }

    /// The client went offline: keeps what waits for it, except for QoS 0
    /// messages, which would take the room of others
    fn park(&mut self) {
        for _ in 0..self.rx.len() {
            let Ok(out) = self.rx.try_recv() else { break };
            if let Some(message) = self.receive(out, meta::now_ms()) {
                self.queued.push_back(message);
            }
        }
        self.queued.retain(|m| m.qos > 0);
        self.queued.iter_mut().for_each(Outgoing::compact);
        for m in self.inflight.values_mut() {
            if let Exchange::Sent(message) = &mut m.state {
                message.compact();
            }
        }
        self.count_kept();
    }

    /// Counts everything in `queued` towards the limits of the session's queue
    fn count_kept(&mut self) {
        let bytes = self.queued.iter().map(|m| m.size()).sum();
        self.kept = (self.queued.len(), bytes);
        self.handle.set_kept(self.kept.0, self.kept.1);
    }

    /// Sets who is connected, and makes sure that a session that is resumed,
    /// maybe by another user or with other permissions, or after a restart,
    /// delivers only what this user may receive
    fn set_user(
        &mut self,
        broker: &Broker,
        rap_filters: &Arc<AtomicUsize>,
        user: Option<Arc<User>>,
    ) {
        self.deny = user.as_ref().and_then(|u| deny_list(u));
        self.user = user;
        for saved in self.saved_filters() {
            let parts = filter_subjects(&saved.filter)
                .ok()
                .filter(|(subjects, _)| subjects.iter().all(|s| may_subscribe(&self.user, s)));
            let Some((subjects, group)) = parts else {
                info!(
                    "Ending the subscription of MQTT client {:?} to {:?}: it is not allowed any more",
                    self.client_id, saved.filter
                );
                self.unsubscribe(broker, &saved.filter);
                continue;
            };
            let request = FilterRequest {
                options: saved.options,
                sub_id: saved.sub_id,
            };
            self.subscribe(broker, rap_filters, saved.filter, &subjects, group, request);
        }
        if self.user.is_none() {
            return;
        }
        let (user, journal) = (self.user.clone(), self.journal.clone());
        let allowed = |m: &Outgoing| {
            let allowed = may_receive(&user, &m.topic);
            if !allowed {
                forget(&journal, m.seq);
            }
            allowed
        };
        self.queued.retain(&allowed);
        self.inflight.retain(|_, m| match &m.state {
            Exchange::Sent(m) => allowed(m),
            Exchange::Released(_) => true,
        });
        self.set_inflight_bytes(self.inflight.values().map(Inflight::size).sum());
        self.count_kept();
        self.unchecked = self.rx.len();
    }

    /// Notes a message as sent with this packet id
    fn track(&mut self, pid: u16, state: Exchange) {
        self.sent += 1;
        let message = Inflight {
            n: self.sent,
            state,
        };
        self.set_inflight_bytes(self.inflight_bytes + message.size());
        self.inflight.insert(pid, message);
    }

    fn set_inflight_bytes(&mut self, bytes: usize) {
        self.inflight_bytes = bytes;
        self.handle.set_unacknowledged(bytes);
    }

    /// The client acknowledged a message, or refused it
    fn complete(&mut self, pid: u16) {
        if let Some(m) = self.inflight.remove(&pid) {
            self.set_inflight_bytes(self.inflight_bytes - m.size());
            self.resending.retain(|p| *p != pid);
            if m.seq() > 0 {
                self.acknowledged.push(m.seq());
            }
        }
    }

    /// Deletes the messages that the client acknowledged
    fn forget_acknowledged(&mut self) {
        if let (Some(journal), false) = (&self.journal, self.acknowledged.is_empty()) {
            journal.remove_all(self.acknowledged.drain(..));
        }
        // Without a journal, no message has a sequence
    }

    /// The client has a QoS 2 message: it only has to be released
    fn release(&mut self, pid: u16) {
        if let Some(m) = self.inflight.get_mut(&pid) {
            let size = m.size();
            m.state = Exchange::Released(m.seq());
            self.resending.retain(|p| *p != pid);
            self.set_inflight_bytes(self.inflight_bytes - size);
        }
    }

    /// Whether the client takes another QoS 1 or 2 message now
    fn has_slot(&self) -> bool {
        let sent = self.inflight.len() - self.resending.len();
        sent < self.max_inflight && (sent == 0 || self.inflight_bytes < self.max_inflight_bytes)
    }

    /// Whether a message can be sent without overtaking another
    fn has_room(&self) -> bool {
        self.has_slot()
            && self.queued.is_empty()
            && self.resending.is_empty()
            && !self.retained_due()
    }

    /// Whether [Self::pump] has something to send
    fn can_pump(&self) -> bool {
        match self.queued.is_empty() && self.resending.is_empty() {
            true => self.retained_due() && (self.has_slot() || self.retained_at_qos_0()),
            false => self.has_slot(),
        }
    }

    /// Whether the next retained messages take no slot. A client may wait for
    /// them before it acknowledges others.
    fn retained_at_qos_0(&self) -> bool {
        let next = self.retained.first_key_value();
        next.and_then(|(_, (_, cursor))| self.filters.get(&cursor.filter))
            .is_some_and(|filter| filter.options & 3 == 0)
    }

    /// Whether retained messages are to be sent before the next one in `rx`. That one
    /// may be waiting for a slot, which those that need none do not wait for.
    fn retained_due(&self) -> bool {
        self.retained
            .first_key_value()
            .is_some_and(|(_, (after, _))| *after <= self.received)
            || (!self.has_slot() && self.retained_at_qos_0())
    }

    /// Sends the retained messages for a filter, from the start if it was at
    /// it already, once `after` messages were received
    fn send_retained(&mut self, cursor: Cursor, after: u64) {
        let n = self.retained.last_key_value().map_or(1, |(n, _)| n + 1);
        if let Some(filter) = self.filters.get_mut(&cursor.filter) {
            self.retained.remove(&filter.retained);
            filter.retained = n;
            self.retained.insert(n, (after, cursor));
        }
    }

    /// Goes on with the retained messages that the last connection did not
    /// get, after what was queued since
    fn resume_retained(&mut self, store: &Mutex<RetainedStore>) {
        let now = self.received + self.rx.len() as u64;
        let store = store.lock().unwrap();
        for (after, cursor) in self.retained.values_mut() {
            *after = now;
            store.resume(cursor, self.handle.missed());
        }
    }

    /// The next retained message to send, or `None` at the end of those for
    /// one filter, or if others go first. Drops those that expired.
    fn next_retained(&mut self, store: &Mutex<RetainedStore>) -> Option<Outgoing> {
        let mut entry = self.retained.first_entry()?;
        let (after, cursor) = entry.get_mut();
        let filter = self.filters.get_mut(&cursor.filter);
        let mut store = store.lock().unwrap();
        while let Some(filter) = &filter {
            let (subject, r) = match store.next(cursor, self.handle.missed()) {
                Next::Message(subject, r) => (subject, r),
                Next::Changed => {
                    *after = self.received + self.rx.len() as u64;
                    return None;
                }
                Next::End => break,
            };
            let mut deny = self.deny.iter().flat_map(|deny| deny.iter());
            if deny.any(|d| subject_matches(d, subject)) {
                continue;
            }
            let mut extra = r.extra.clone();
            if filter.sub_id > 0 {
                extra.get_or_insert_with(Default::default).sub_id = filter.sub_id;
            }
            let message = Outgoing {
                topic: topic::subject_to_topic(subject),
                payload: r.payload.clone(),
                qos: r.qos.min(filter.options & 3),
                retain: true,
                seq: 0,
                extra,
            };
            if message.extra.is_some() && message.expired(meta::now_ms()) {
                let subject = subject.clone();
                store.remove(&subject);
                continue;
            }
            return Some(message);
        }
        if let Some(filter) = filter {
            filter.retained = 0;
        }
        entry.remove();
        None
    }

    /// Takes the answers of streams that came while the client was offline;
    /// returns whether more are to come
    fn settle(&mut self, sync_always: bool) -> bool {
        while let Some(ack) = StoreAcks::try_next(&mut self.store_acks) {
            // No publish of a connection waits for it
            let _ = self.stored(&ack, sync_always);
        }
        !self.unanswered.is_empty()
    }

    /// JetStream stored one of the client's publishes, or refused it
    fn stored(&mut self, ack: &Outbound, sync_always: bool) -> Result<(), MqttError> {
        let subject = &ack.msg.subject;
        let Some(n) = self
            .store_acks
            .as_ref()
            .and_then(|acks| subject.strip_prefix(&acks.prefix[..]))
            .and_then(|n| std::str::from_utf8(n).ok())
            .and_then(|n| n.parse::<u64>().ok())
        else {
            return Ok(());
        };
        let payload = &ack.msg.payload;
        let not_stored = payload == jetstream::NOT_STORED;
        let disconnect = not_stored && sync_always;
        let exchange = self.unanswered.iter().position(|(m, _)| *m == n);
        if let Some((_, pid)) = exchange.and_then(|i| self.unanswered.remove(i)) {
            // Not a duplicate when the client sends it again, unless it is
            // acknowledged anyway, see below
            if disconnect || (self.level == MQTT_5 && (not_stored || is_refusal(payload))) {
                self.incoming_qos2.remove(&pid);
            }
        }
        // One of an earlier connection is no reason to end this one
        let pending = self.acks.iter_mut().find(|a| a.waits_for == Some(n));
        if disconnect && pending.is_some() {
            return Err(MqttError::NotStored);
        }
        let mut code = reason::SUCCESS;
        if not_stored || is_refusal(payload) {
            // MQTT 3.1.1 has no way to report it; the publish is acknowledged anyway.
            // Said once, not for each message a full stream or disk refuses
            if !std::mem::replace(&mut self.refused, true) {
                warn!(
                    "A stream refused a publish from MQTT client {:?}: {}",
                    self.client_id,
                    String::from_utf8_lossy(payload)
                );
            }
            code = match not_stored {
                true => reason::QUOTA_EXCEEDED,
                false => store_error_reason(payload),
            };
        } else {
            self.refused = false;
        }
        if let Some(pending) = pending {
            pending.waits_for = None;
            if pending.reason == reason::SUCCESS {
                pending.reason = code;
            }
        }
        Ok(())
    }

    /// Sends the acks that are due, in the order the publishes arrived
    fn flush_acks(&mut self, wbuf: &mut BytesMut) {
        let committed_below = self.committed_below;
        while self
            .acks
            .front()
            .is_some_and(|a| a.waits_for.is_none() && (!a.journaled || a.n < committed_below))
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

    /// Subscribes to `filter`, which maps to `subjects`, and for a shared
    /// subscription to a queue `group`. A subscription to the same filter is
    /// replaced in one step, so no message is missed ([MQTT-3.8.4-4]).
    fn subscribe(
        &mut self,
        broker: &Broker,
        rap_filters: &Arc<AtomicUsize>,
        filter: Bytes,
        subjects: &[Bytes],
        group: Option<Bytes>,
        request: FilterRequest,
    ) {
        if self.filters.get(&filter).is_some_and(|old| {
            old.options == request.options && old.sub_id == request.sub_id && old.deny == self.deny
        }) {
            return;
        }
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
                    group.clone(),
                    sid.clone(),
                    request.no_local(),
                    request.options & 3,
                    self.deny.clone(),
                    log.clone(),
                )
            })
            .collect();
        let old = self.filters.get(&filter);
        let retained = old.map_or(0, |old| old.retained);
        broker.replace_subscriptions(old.map_or(&[][..], |old| &old.subs), &subs);
        self.filters.insert(
            filter,
            Filter {
                options: request.options,
                sub_id: request.sub_id,
                subs,
                deny: self.deny.clone(),
                retained,
                _rap: rap,
            },
        );
    }

    /// Removes a subscription; returns whether there was one
    fn unsubscribe(&mut self, broker: &Broker, filter: &Bytes) -> bool {
        match self.filters.remove(filter) {
            Some(old) => {
                self.retained.remove(&old.retained);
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
        if let Some(message) = self.receive(out, now_ms) {
            self.enqueue(message, wbuf);
        }
    }

    /// Takes a message out of the session's queue; `None` if the client is
    /// not to get it
    fn receive(&mut self, out: Outbound, now_ms: u64) -> Option<Outgoing> {
        self.handle.received(&out);
        self.received += 1;
        let checked = self.unchecked == 0;
        self.unchecked = self.unchecked.saturating_sub(1);
        let user = self.user.as_ref().filter(|_| !checked);
        if user.is_some_and(|u| !u.may_receive(&out.msg.subject)) {
            self.forget(out.seq);
            return None;
        }
        self.outgoing(&out, now_ms)
    }

    fn outgoing(&self, out: &Outbound, now_ms: u64) -> Option<Outgoing> {
        let topic = topic::subject_to_topic(&out.msg.subject);
        if !topic::is_valid_topic(&topic) {
            // Published by a NATS client. An MQTT client would disconnect.
            debug!(
                "Not sending a message on {:?} to MQTT clients: not a valid topic",
                out.msg.subject
            );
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
            topic,
            payload: out.msg.payload.clone(),
            qos: out.qos,
            retain,
            seq: out.seq,
            extra,
        })
    }

    fn enqueue(&mut self, message: Outgoing, wbuf: &mut BytesMut) {
        // Beyond that, messages are queued: they share their payload, where
        // `wbuf` has copies
        let first = self.queued.is_empty() && self.resending.is_empty();
        if first && wbuf.len() < WRITE_BUFFER && (message.qos == 0 || self.has_slot()) {
            self.send(message, wbuf);
        } else {
            self.queued.push_back(message);
        }
    }

    /// Sends queued and retained messages while there is room in flight
    fn pump(&mut self, retained: &Mutex<RetainedStore>, wbuf: &mut BytesMut) {
        while self.can_pump() && wbuf.len() < WRITE_BUFFER {
            if let Some(pid) = self.resending.pop_front() {
                self.send_again(pid, wbuf);
                continue;
            }
            let Some(message) = self.queued.pop_front() else {
                if let Some(message) = self.next_retained(retained) {
                    self.send(message, wbuf);
                }
                continue;
            };
            if self.kept.0 > 0 {
                self.kept = (self.kept.0 - 1, self.kept.1 - message.size());
                self.handle.set_kept(self.kept.0, self.kept.1);
            }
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
            self.track(pid, Exchange::Sent(message));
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

    /// Starts to send everything still unacknowledged again, after a
    /// reconnect; [Self::pump] sends as much of it at a time as the client takes
    fn resend(&mut self, wbuf: &mut BytesMut) {
        let mut inflight: Vec<_> = self.inflight.iter().collect();
        inflight.sort_by_key(|(_, m)| m.n);
        self.resending.clear();
        for (pid, m) in inflight {
            match m.state {
                Exchange::Sent(_) => self.resending.push_back(*pid),
                Exchange::Released(_) => {
                    codec::encode_ack(wbuf, self.level, Reply::PubRel, *pid, reason::SUCCESS)
                }
            }
        }
    }

    fn send_again(&mut self, pid: u16, wbuf: &mut BytesMut) {
        let Some(m) = self.inflight.remove(&pid) else {
            return;
        };
        if let Exchange::Sent(message) = &m.state {
            if !self.encode(message, pid, true, wbuf, meta::now_ms()) {
                // Too large for what the client now takes: dropped
                self.forget(message.seq);
                self.set_inflight_bytes(self.inflight_bytes - m.size());
                return;
            }
        }
        self.inflight.insert(pid, m);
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

/// Whether a stream answered a publish with an error, which comes first
fn is_refusal(payload: &[u8]) -> bool {
    payload.starts_with(b"{\"error\":")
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
                max_total_queued_bytes: None,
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
                max_total_queued_bytes: None,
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

    #[test]
    fn a_share_name_cannot_hold_control_characters() {
        for filter in [
            &b"$share/g\t1\r\nLMSG\tsecret\t5\r\nhello\r\nLS-\tzz/x"[..],
            b"$share/g\nh/x",
            b"$share/g\x01/x",
            b"$share/g\xc2\x85/x",
        ] {
            assert_eq!(
                filter_subjects(&Bytes::from_static(filter)),
                Err(TopicError::InvalidCharacter),
                "{:?}",
                String::from_utf8_lossy(filter)
            );
        }
    }

    #[tokio::test]
    async fn names_that_could_forge_lines_in_the_log_are_refused() {
        let mqtt = memory_only();
        for id in ["evil\nforged line", "evil\u{85}", "evil\u{1b}[31m"] {
            let mut client = TestClient::connect(&mqtt, id, true).await;
            assert_eq!(client.read().await, Packet::ConnAck(false, 2), "{id:?}");
            let mut client = TestClient::connect5(&mqtt, id, true, 0, None).await;
            assert!(matches!(
                client.read().await,
                Packet::ConnAck5(false, 0x85, _)
            ));
        }
        let mut client = TestClient::open(&mqtt);
        let connect = b"\x00\x04MQTT\x04\x82\x00\x00\x00\x01c\x00\x03a\nb";
        client.packet(0x10, connect).await;
        assert_eq!(client.read().await, Packet::ConnAck(false, 4));
        assert_eq!(brief("sensor"), "sensor");
        assert_eq!(brief(&"\u{e9}".repeat(200)), "\u{e9}".repeat(100));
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
            let (client, mut server) = duplex(64 * 1024);
            let mqtt = mqtt.clone();
            tokio::spawn(async move {
                let security = mqtt.security.clone();
                let _ = mqtt
                    .serve_connection(&mut server, None, Vec::new(), &security.auth)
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
