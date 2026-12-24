//! Connection handling and message routing
//!
//! Each client connection is served by a single tokio task that reads client
//! operations and writes outbound messages; there is no extra writer task, to
//! keep the memory cost of an idle connection small. Messages are routed by
//! pushing them into the bounded channel of each subscriber's connection task.

use crate::auth::account::jetstream_not_enabled;
use crate::auth::account::Account;
use crate::auth::account::Accounts;
use crate::config::BrokerConfig;
use crate::jetstream::api::subject_matches;
use crate::jetstream::JetStream;
use crate::jetstream::Router;
use crate::leaf::Leaf;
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
use bytes::Bytes;
use bytes::BytesMut;
use portable_atomic::AtomicU64;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;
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

/// How long a publisher waits, at most, for the subscribers whose queues are
/// filling up, all together, each time it has read a batch of messages:
/// nats-server's total stall per read
const STALL: Duration = Duration::from_millis(10);

/// How long a write to a NATS client may take before the client is
/// disconnected as a slow consumer: nats-server's default write_deadline.
/// Without it a client that stops reading would hold its connection, and
/// the publishers it stalls, until TCP gives up.
#[cfg(not(test))]
const WRITE_DEADLINE: Duration = Duration::from_secs(10);
#[cfg(test)]
const WRITE_DEADLINE: Duration = Duration::from_millis(300);

/// Messages queued for a NATS subscriber beyond which a publisher waits
/// (up to [STALL]) for it to catch up. Well below [OUTBOUND_QUEUE], so a
/// subscriber that keeps up on average holds about 2 MiB of 128-byte
/// messages at most, instead of the whole queue's worth.
const STALL_QUEUE: usize = 8192;

/// How long a publisher waits for room in an online MQTT session's queue.
/// After that the message is dropped and the session counts as lagging:
/// its messages are dropped without waiting until it empties its queue.
const BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Smallest and largest read of a connection. Like nats-server, a
/// connection reads more at a time while its reads fill the buffer and less
/// once they do not, so a busy publisher needs few system calls and an idle
/// connection keeps a small buffer.
const READ_BUFFER: usize = 512;
const MAX_READ: usize = 64 * 1024;
const SHRINK_ABOVE: usize = 16 * 1024;

const PING_INTERVAL: Duration = Duration::from_secs(120);
const MAX_PINGS_OUT: u32 = 2;

/// nats-server version reported to clients. Client libraries pick API
/// variants by server version (nats.go needs 2.10 for consumers with several
/// filter subjects), so the broker reports the version whose JetStream API
/// it follows rather than its own.
pub(crate) const COMPATIBLE_NATS_VERSION: &str = "2.11.0";

/// Client id used for messages the broker itself sends
const SERVER_CLIENT_ID: u64 = 0;

/// Most hops a message takes between accounts through imports and responses
const MAX_ACCOUNT_HOPS: u8 = 4;

/// Reply subjects a client with `allow_responses` may answer, kept before
/// the expired ones are dropped (nats-server's limit)
const MAX_TRACKED_REPLIES: usize = 4096;

pub(crate) struct Broker {
    pub(crate) config: BrokerConfig,
    server_id: String,
    /// The last lookup of [Router::route] in the home account, which
    /// JetStream calls for every message it delivers, mostly to the same
    /// reply subject in a row
    route_cache: Mutex<RouteCache>,
    /// Subscriptions are per account; MQTT and JetStream use the home account
    accounts: Arc<Accounts>,
    next_client_id: AtomicU64,
    jetstream: OnceLock<JetStream>,
    tls: Option<Tls>,
    auth: Arc<Authenticator>,
    /// Leafnode remotes and the JetStream domain, in the home account
    leaf: OnceLock<Arc<Leaf>>,
}

/// The subscribers of one subject, as found at one generation of the index
#[derive(Default)]
struct RouteCache {
    subject: Vec<u8>,
    generation: u64,
    matches: Vec<Arc<Subscription>>,
}

thread_local! {
    /// Matching subscriptions of the message being routed, reused from
    /// message to message
    static MATCHES: RefCell<Vec<Arc<Subscription>>> = const { RefCell::new(Vec::new()) };
}

/// Larger scratch vectors are freed after use rather than kept
const KEEP_MATCHES: usize = 1024;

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
    /// Not delivered the subscriber's own messages (MQTT 5 No Local)
    no_local: bool,
    /// Of an MQTT session: a filter that starts with a wildcard does not
    /// match topics that start with `$`
    mqtt: bool,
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
            no_local: false,
            mqtt: false,
        })
    }

    /// An MQTT subscription: `queue` is the group of a shared subscription,
    /// `sid` comes back with each delivery ([Outbound::sid]), and with
    /// `no_local` the client's own messages are not delivered to it
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mqtt(
        client: Arc<ClientHandle>,
        subject: Bytes,
        queue: Option<Bytes>,
        sid: Bytes,
        no_local: bool,
        qos: u8,
        deny: Option<Arc<Vec<Bytes>>>,
        log: Option<Arc<dyn DeliveryLog>>,
    ) -> Arc<Self> {
        Arc::new(Subscription {
            client,
            subject,
            queue,
            sid,
            qos,
            deny,
            log,
            delivered: AtomicU64::new(0),
            max: AtomicU64::new(0),
            no_local,
            mqtt: true,
        })
    }

    /// Whether the subscription does not get messages on `subject` although
    /// its own subject matches: MQTT's rule for topics that start with `$`
    fn skips(&self, subject: &[u8]) -> bool {
        self.mqtt && hides_dollar(&self.subject, subject)
    }
}

/// Whether an MQTT filter, given as a subject, does not match `subject`
/// because that starts with `$` and the filter with a wildcard
pub(crate) fn hides_dollar(filter: &[u8], subject: &[u8]) -> bool {
    subject.first() == Some(&b'$')
        && matches!(filter.split(|b| *b == b'.').next(), Some(b"*" | b">"))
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
    /// Publishers wait for room in a full queue instead of dropping the
    /// message: set while an MQTT session is online
    backpressure: AtomicBool,
    /// An MQTT session without a connection: QoS 0 messages are not kept for
    /// it, as mosquitto does (`queue_qos0_messages false`)
    offline: AtomicBool,
    /// Did not make room within [BACKPRESSURE_TIMEOUT]; set until it catches up
    lagging: AtomicBool,
    /// Dropping messages for a full queue; set from the first drop until a
    /// message fits again, so that each episode is logged once
    dropping: AtomicBool,
    /// Bytes this client's queue takes at most; counted only if limited
    max_queued_bytes: usize,
    queued_bytes: AtomicUsize,
    /// Messages, and their bytes, that wait for the client outside of its
    /// queue, but count towards its limits: see [Self::set_kept]
    kept: AtomicUsize,
    kept_bytes: AtomicUsize,
}

impl ClientHandle {
    pub(crate) fn new(id: u64, tx: mpsc::Sender<Outbound>, drop_when_full: bool) -> Arc<Self> {
        ClientHandle::limited(id, tx, drop_when_full, usize::MAX)
    }

    /// A client whose queue is also full once it holds `max_queued_bytes`.
    /// Its receiver has to report each message with [Self::received].
    pub(crate) fn limited(
        id: u64,
        tx: mpsc::Sender<Outbound>,
        drop_when_full: bool,
        max_queued_bytes: usize,
    ) -> Arc<Self> {
        Arc::new(ClientHandle {
            id,
            tx,
            echo: AtomicBool::new(true),
            closed: CancellationToken::new(),
            drop_when_full,
            backpressure: AtomicBool::new(false),
            offline: AtomicBool::new(false),
            lagging: AtomicBool::new(false),
            dropping: AtomicBool::new(false),
            max_queued_bytes,
            queued_bytes: AtomicUsize::new(0),
            kept: AtomicUsize::new(0),
            kept_bytes: AtomicUsize::new(0),
        })
    }

    /// Queues a message, if there is room for it
    fn try_send(&self, out: Outbound) -> Result<(), mpsc::error::TrySendError<Outbound>> {
        let size = out.size();
        if !self.has_room(size) {
            return Err(mpsc::error::TrySendError::Full(out));
        }
        if self.max_queued_bytes == usize::MAX {
            return self.tx.try_send(out);
        }
        self.queued_bytes.fetch_add(size, Ordering::Relaxed);
        self.tx.try_send(out).inspect_err(|_| {
            self.queued_bytes.fetch_sub(size, Ordering::Relaxed);
        })
    }

    /// Whether a message of this size fits, given what is
    /// [kept](Self::set_kept) and the limit on bytes. One always fits an
    /// empty queue, however large it is.
    fn has_room(&self, size: usize) -> bool {
        let kept = self.kept.load(Ordering::Relaxed);
        if kept > 0 && kept + queued(self) >= self.tx.max_capacity() {
            return false;
        }
        if self.max_queued_bytes == usize::MAX {
            return true;
        }
        match self.queued_bytes.load(Ordering::Relaxed) + self.kept_bytes.load(Ordering::Relaxed) {
            0 => true,
            queued => queued.saturating_add(size) <= self.max_queued_bytes,
        }
    }

    /// Whether a message would be dropped now, because the queue is full and
    /// no publisher waits for it
    fn drops(&self, msg: &Message) -> bool {
        self.drop_when_full
            && !self.backpressure.load(Ordering::Relaxed)
            && (self.tx.capacity() == 0 || !self.has_room(queued_size(msg)))
    }

    /// Logs that messages are being dropped, once until there is room again
    fn report_dropping(&self) {
        if !self.dropping.swap(true, Ordering::Relaxed) {
            warn!(
                "Queue of client {} is full ({} messages); dropping new messages for it \
                 until it has room (see max_queued_messages and max_queued_bytes)",
                self.id,
                queued(self) + self.kept.load(Ordering::Relaxed)
            );
        }
    }

    /// Whether messages pile up in the queue of a client that is offline or
    /// cannot keep up
    fn keeps_long(&self) -> bool {
        self.max_queued_bytes != usize::MAX
            && !self.backpressure.load(Ordering::Relaxed)
            && queued(self) + self.kept.load(Ordering::Relaxed) >= COMPACT_BACKLOG
    }

    /// A message was taken out of the queue
    pub(crate) fn received(&self, out: &Outbound) {
        if self.max_queued_bytes != usize::MAX {
            self.queued_bytes.fetch_sub(out.size(), Ordering::Relaxed);
        }
    }

    /// Messages for an MQTT session wait outside of its queue: restored
    /// after a restart, or taken out of it when the client went offline.
    /// They count towards the limits, or the queue would grow by another
    /// full queue each time.
    pub(crate) fn set_kept(&self, messages: usize, bytes: usize) {
        self.kept_bytes.store(bytes, Ordering::Relaxed);
        self.kept.store(messages, Ordering::Relaxed);
    }

    /// The client of an MQTT session connected or disconnected. While it is
    /// online, publishers wait for room in its queue. Offline, messages that
    /// do not fit are dropped, and QoS 0 messages too.
    pub(crate) fn set_online(&self, online: bool) {
        self.offline.store(!online, Ordering::Relaxed);
        self.backpressure.store(online, Ordering::Relaxed);
        self.lagging.store(false, Ordering::Relaxed);
    }

    /// The client emptied its queue
    pub(crate) fn caught_up(&self) {
        if self.lagging.load(Ordering::Relaxed) {
            self.lagging.store(false, Ordering::Relaxed);
        }
    }
}

/// What a publisher's connection waits on after a read, before it reads
/// again
pub(crate) enum Blocked {
    /// A message for a full queue of an online MQTT session: the publisher
    /// stops reading until there is room (back-pressure)
    Held(Held),
    /// Subscribers whose queues are filling up, which the publisher gives a
    /// moment to catch up, all of them together within one [STALL]. A read
    /// batch has at most one, however many subscribers lag.
    Stall(Vec<Arc<ClientHandle>>),
}

pub(crate) struct Held {
    client: Arc<ClientHandle>,
    out: Option<Outbound>,
    log: Option<Arc<dyn DeliveryLog>>,
}

/// Waits for the subscribers that a read batch of a publisher is blocked on.
/// The time a subscriber gets to make room is for the whole batch: with one
/// for each message, a stuck subscriber would hold up the publisher for as
/// many times 5 seconds as the batch has messages for it.
pub(crate) async fn wait_for_room(blocked: Vec<Blocked>) {
    let deadline = tokio::time::Instant::now() + BACKPRESSURE_TIMEOUT;
    for blocked in blocked {
        blocked.wait(deadline).await;
    }
}

impl Blocked {
    /// Waits for room in the queue or for the lagging subscribers
    async fn wait(self, deadline: tokio::time::Instant) {
        match self {
            Blocked::Held(held) => held.wait(deadline).await,
            Blocked::Stall(clients) => stall(&clients).await,
        }
    }

    /// Whether this holds a message for `client`
    fn holds_for(&self, client: u64) -> bool {
        matches!(self, Blocked::Held(held) if held.client.id == client)
    }
}

impl Held {
    /// Waits for room in the queue. Drops the message if the client goes
    /// offline or makes no room by `deadline`, or is known to be lagging.
    async fn wait(mut self, deadline: tokio::time::Instant) {
        let client = self.client.clone();
        let size = self.out.as_ref().map_or(0, |out| out.size());
        while !client.lagging.load(Ordering::Relaxed) {
            if !client.has_room(size)
                && client.backpressure.load(Ordering::Relaxed)
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            }
            let retry = tokio::time::Instant::now() + Duration::from_millis(100);
            match tokio::time::timeout_at(retry.min(deadline), client.tx.reserve()).await {
                Ok(Ok(permit)) if client.has_room(size) => {
                    if let Some(out) = self.out.take() {
                        if client.max_queued_bytes != usize::MAX {
                            client.queued_bytes.fetch_add(size, Ordering::Relaxed);
                        }
                        permit.send(out);
                    }
                    return;
                }
                Ok(Err(_)) => return,
                _ if !client.backpressure.load(Ordering::Relaxed) => break,
                _ if tokio::time::Instant::now() >= deadline => {
                    warn!(
                        "Client {} made no room for {BACKPRESSURE_TIMEOUT:?}; dropping its messages until it catches up",
                        client.id
                    );
                    client.lagging.store(true, Ordering::Relaxed);
                    break;
                }
                _ => {}
            }
        }
        // Offline by now: as when a QoS 0 message is routed to it
        let kept = !client.offline.load(Ordering::Relaxed);
        if let Some(out) = self.out.take_if(|out| kept || out.qos > 0) {
            match client.try_send(out) {
                Ok(()) => {}
                Err(e) => {
                    debug!("Queue of client {} is full; dropping a message", client.id);
                    self.out = Some(e.into_inner());
                }
            }
        }
    }
}

/// Waits up to [STALL] in all for subscribers to get their queues down to
/// [STALL_QUEUE] messages, as nats-server slows a fast producer down instead
/// of disconnecting a subscriber that falls behind at once. The messages
/// are queued already. Like nats-server, which stops stalling a producer
/// once its stalls in one read add up to 10 ms, the bound is for the whole
/// read batch, not for each lagging subscriber.
async fn stall(clients: &[Arc<ClientHandle>]) {
    let deadline = tokio::time::Instant::now() + STALL;
    let lagging = |client: &Arc<ClientHandle>| {
        queued(client) > stall_queue(client)
            && !client.tx.is_closed()
            && !client.closed.is_cancelled()
    };
    while clients.iter().any(lagging) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Adds `client` to the read batch's one stall
fn add_stall(blocked: &mut Vec<Blocked>, client: &Arc<ClientHandle>) {
    let stalled = blocked.iter_mut().find_map(|b| match b {
        Blocked::Stall(clients) => Some(clients),
        Blocked::Held(_) => None,
    });
    match stalled {
        Some(clients) if clients.iter().any(|c| c.id == client.id) => {}
        Some(clients) => clients.push(client.clone()),
        None => blocked.push(Blocked::Stall(vec![client.clone()])),
    }
}

/// Whether a publisher should give this subscriber a moment to catch up:
/// a connected subscriber with more than [STALL_QUEUE] messages queued
fn should_stall(client: &ClientHandle) -> bool {
    !client.drop_when_full && queued(client) > stall_queue(client)
}

fn queued(client: &ClientHandle) -> usize {
    client.tx.max_capacity() - client.tx.capacity()
}

/// [STALL_QUEUE], or a quarter of a smaller queue
fn stall_queue(client: &ClientHandle) -> usize {
    STALL_QUEUE.min(client.tx.max_capacity() / 4)
}

impl Drop for Held {
    /// A message that was not queued is no longer owed
    fn drop(&mut self) {
        if let (Some(log), Some(out)) = (&self.log, &self.out) {
            if out.seq > 0 {
                log.forget(out.seq);
            }
        }
    }
}

/// Messages queued for an MQTT session that is offline from which further ones
/// are copied out of the buffer they were read into. A message is a slice of
/// that buffer and keeps all of it, up to [MAX_READ], in memory.
const COMPACT_BACKLOG: usize = 64;

/// A copy of a message that takes only the memory it needs
fn compacted(msg: &Message) -> Message {
    let reply = msg.reply.as_ref().map_or(0, |r| r.len());
    let headers = msg.headers.as_ref().map_or(0, |h| h.len());
    let mut all = BytesMut::with_capacity(msg.subject.len() + reply + headers + msg.payload.len());
    let mut copy = |part: &Bytes| {
        all.extend_from_slice(part);
        all.split().freeze()
    };
    Message {
        subject: copy(&msg.subject),
        reply: msg.reply.as_ref().map(&mut copy),
        headers: msg.headers.as_ref().map(&mut copy),
        payload: copy(&msg.payload),
    }
}

/// About how much memory a message takes while it is queued
fn queued_size(msg: &Message) -> usize {
    msg.subject.len() + msg.payload.len() + msg.headers.as_ref().map_or(0, |h| h.len()) + 128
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

impl Outbound {
    fn size(&self) -> usize {
        queued_size(&self.msg)
    }

    /// The sid of the subscription the message was delivered to
    pub(crate) fn sid(&self) -> &Bytes {
        &self.sid
    }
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
            route_cache: Mutex::new(RouteCache::default()),
            accounts: auth.accounts().clone(),
            next_client_id: AtomicU64::new(1),
            jetstream: OnceLock::new(),
            tls,
            auth: Arc::new(auth),
            leaf: OnceLock::new(),
        })
    }

    /// Who may connect to the NATS listener, and as whom
    pub(crate) fn auth(&self) -> &Arc<Authenticator> {
        &self.auth
    }

    pub(crate) fn set_leaf(&self, leaf: Arc<Leaf>) {
        if self.leaf.set(leaf).is_err() {
            warn!("Leafnodes were already started");
        }
    }

    pub(crate) fn server_id(&self) -> &str {
        &self.server_id
    }

    /// Whether `account` is the home account, the one of leafnode remotes
    fn is_home(&self, account: &Account) -> bool {
        std::ptr::eq(account, &**self.home())
    }

    /// Adds a subscription to an account, telling the hubs about new
    /// interest in the home account
    fn index_insert(&self, account: &Account, sub: &Arc<Subscription>) {
        account.subs_write().insert(&sub.subject, sub.clone());
        if let Some(leaf) = self.leaf.get().filter(|_| self.is_home(account)) {
            leaf.interest(&sub.subject, sub.queue.as_ref(), 1);
        }
    }

    /// Removes a subscription from an account, telling the hubs about lost
    /// interest in the home account
    fn index_remove(&self, account: &Account, sub: &Arc<Subscription>) {
        if account.subs_write().remove(&sub.subject, sub) {
            if let Some(leaf) = self.leaf.get().filter(|_| self.is_home(account)) {
                leaf.interest(&sub.subject, sub.queue.as_ref(), -1);
            }
        }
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

    /// The account of MQTT clients and JetStream
    pub(crate) fn home(&self) -> &Arc<Account> {
        self.accounts.home()
    }

    /// Replaces subscriptions of the home account in one step, so that no
    /// message published meanwhile misses both or gets to both
    pub(crate) fn replace_subscriptions(
        &self,
        old: &[Arc<Subscription>],
        new: &[Arc<Subscription>],
    ) {
        let home = self.home();
        let mut removed = Vec::with_capacity(old.len());
        {
            let mut subs = home.subs_write();
            for sub in new {
                subs.insert(&sub.subject, sub.clone());
            }
            for sub in old {
                if subs.remove(&sub.subject, sub) {
                    removed.push(sub);
                }
            }
        }
        if let Some(leaf) = self.leaf.get().filter(|_| self.is_home(home)) {
            for sub in new {
                leaf.interest(&sub.subject, sub.queue.as_ref(), 1);
            }
            for sub in removed {
                leaf.interest(&sub.subject, sub.queue.as_ref(), -1);
            }
        }
    }

    /// Subscribes in the home account
    pub(crate) fn add_subscription(&self, sub: &Arc<Subscription>) {
        self.index_insert(self.home(), sub);
    }

    pub(crate) fn remove_subscription(&self, sub: &Arc<Subscription>) {
        self.index_remove(self.home(), sub);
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
    async fn serve_socket(self: Arc<Self>, stream: TcpStream, peer: String) {
        let id = self.next_client_id();
        let auth = self.auth.clone();
        if self.tls.is_none() {
            return self
                .serve_connection(stream, peer, id, true, Vec::new(), auth)
                .await;
        }
        // Boxed: a TLS connection's state is several times larger than a plain
        // one's, and every connection task would otherwise be allocated at
        // the larger size
        Box::pin(self.serve_tls(stream, peer, id)).await
    }

    async fn serve_tls(self: Arc<Self>, mut stream: TcpStream, peer: String, id: u64) {
        let auth = self.auth.clone();
        let Some(tls) = &self.tls else {
            return;
        };
        // As nats-server: INFO in plain text, then the client starts TLS.
        if let Err(e) = stream.write_all(self.info(id, &peer).as_bytes()).await {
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
        self.serve_connection(stream, peer, id, false, identities, auth)
            .await
    }

    pub async fn serve_connection<S>(
        self: Arc<Self>,
        stream: S,
        peer: String,
        id: u64,
        send_info: bool,
        certificate: Vec<String>,
        auth: Arc<Authenticator>,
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
            authenticated: !auth.required(),
            auth,
            user: None,
            account: self.accounts.global().clone(),
            deny: None,
            certificate,
            nonce: self.auth.nonce_required().then(|| self.auth.nonce(id)),
            replies: HashMap::new(),
            blocked: Vec::new(),
        };
        debug!("Client {id} connected from {peer}");
        let info = send_info.then(|| self.info(id, &peer));
        match conn.run(stream, info).await {
            Ok(()) => debug!("Client {id} ({peer}) disconnected"),
            Err(e) => debug!("Client {id} ({peer}) closed: {e}"),
        }
        conn.remove_all_subscriptions();
    }

    /// Routes a message; `qos` is the MQTT QoS it was published with (0 for NATS)
    #[cfg(test)]
    pub(crate) fn publish(&self, msg: Message, from: u64, from_wants_no_responders: bool, qos: u8) {
        self.publish_and_store(msg, from, from_wants_no_responders, qos, None, None);
    }

    /// Routes a message, and asks JetStream to send its publish ack to
    /// `store_ack` (instead of the message's own reply subject) if a stream
    /// stores it; returns whether such an ack will come. Messages for full
    /// queues of online MQTT sessions are put in `blocked`, if given, for the
    /// publisher to wait on.
    ///
    /// The publisher is not stalled for NATS subscribers that fall behind:
    /// an MQTT connection reads a few packets at a time, so even 10 ms per
    /// read would slow it down to a crawl.
    pub(crate) fn publish_and_store(
        &self,
        msg: Message,
        from: u64,
        from_wants_no_responders: bool,
        qos: u8,
        store_ack: Option<Bytes>,
        blocked: Option<&mut Vec<Blocked>>,
    ) -> bool {
        self.publish_in(
            self.home(),
            msg,
            from,
            from_wants_no_responders,
            qos,
            store_ack,
            blocked,
            false,
        )
    }

    /// Routes a message from a NATS connection: as [Self::publish_and_store],
    /// and in addition puts NATS subscribers whose queues are filling up in
    /// `blocked`, for the publisher to give them a moment (a stall) after
    /// reading its batch
    fn publish_from_nats(
        &self,
        account: &Account,
        msg: Message,
        from: u64,
        wants_no_responders: bool,
        blocked: &mut Vec<Blocked>,
    ) {
        self.publish_in(
            account,
            msg,
            from,
            wants_no_responders,
            0,
            None,
            Some(blocked),
            true,
        );
    }

    /// Routes a message published in `account`, as [Broker::publish_and_store]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_in(
        &self,
        account: &Account,
        msg: Message,
        from: u64,
        from_wants_no_responders: bool,
        qos: u8,
        store_ack: Option<Bytes>,
        blocked: Option<&mut Vec<Blocked>>,
        stall: bool,
    ) -> bool {
        let msg = match self.leaf.get().filter(|_| self.is_home(account)) {
            Some(leaf) => leaf.map_domain(msg),
            None => msg,
        };
        // JetStream answers API requests and acks, and stores messages on
        // stream subjects; for no-responders it counts as a subscriber.
        let mut claimed = false;
        let mut acked = false;
        if let Some(js) = self.jetstream.get() {
            if self.accounts.has_jetstream(account) {
                if js.claims(&msg.subject) {
                    let mut stored = msg.clone();
                    let wants_ack = store_ack.is_some();
                    if wants_ack {
                        stored.reply = store_ack;
                    }
                    acked = js.submit(stored) && wants_ack && stored_ack_expected(&msg.subject);
                    claimed = true;
                }
            } else if msg.subject.starts_with(b"$JS.API.")
                && !account
                    .service_imports
                    .iter()
                    .any(|r| r.matches(&msg.subject))
            {
                // As nats-server for an account without JetStream
                if let Some(reply) = &msg.reply {
                    let answer = Message {
                        subject: reply.clone(),
                        reply: None,
                        headers: None,
                        payload: jetstream_not_enabled(&msg.subject),
                    };
                    self.deliver_in(account, answer, SERVER_CLIENT_ID, 0);
                }
                claimed = true;
            }
        }
        let subject = msg.subject.clone();
        let reply = msg.reply.clone();
        let msg = Arc::new(msg);
        let delivered = self.fan_out(account, &subject, msg.clone(), from, qos, blocked, stall)
            + usize::from(claimed)
            + self.forward(account, &msg, from, 0);

        if delivered == 0 && from_wants_no_responders {
            if let Some(reply) = reply {
                self.send_no_responders(account, reply, from);
            }
        }
        acked
    }

    /// Delivers a message published in `account` to the accounts that
    /// import it: stream imports, service imports, and responses to the
    /// requests of other accounts; returns how many subscribers got it
    fn forward(&self, account: &Account, msg: &Arc<Message>, from: u64, hops: u8) -> usize {
        if hops >= MAX_ACCOUNT_HOPS || !self.accounts.configured() {
            return 0;
        }
        let mut delivered = 0;
        for route in account.stream_routes.iter() {
            if route.matches(&msg.subject) {
                let mapped = Message {
                    subject: route.map(&msg.subject),
                    ..Message::clone(msg)
                };
                delivered +=
                    self.deliver_in(self.accounts.get(route.to_account), mapped, from, hops + 1);
            }
        }
        for route in account.service_imports.iter() {
            if route.matches(&msg.subject) {
                let exporter = self.accounts.get(route.to_account);
                // The exporter answers on a reply subject of its own account.
                let reply = msg
                    .reply
                    .clone()
                    .map(|reply| exporter.response_subject(route, account.index, reply));
                let request = Message {
                    subject: route.map(&msg.subject),
                    reply: reply.clone(),
                    ..Message::clone(msg)
                };
                let n = self.deliver_in(exporter, request, from, hops + 1);
                if let (0, Some(reply)) = (n, reply) {
                    exporter.forget_response(&reply);
                }
                delivered += n;
            }
        }
        if let Some((to, reply)) = account.take_response(&msg.subject) {
            let response = Message {
                subject: reply,
                ..Message::clone(msg)
            };
            delivered += self.deliver_in(self.accounts.get(to), response, from, hops + 1);
        }
        delivered
    }

    /// Delivers a message that comes from another account (or from the
    /// broker) into `account`, including to its JetStream streams
    fn deliver_in(&self, account: &Account, msg: Message, from: u64, hops: u8) -> usize {
        let mut stored = 0;
        if let Some(js) = self.jetstream.get() {
            if self.accounts.has_jetstream(account) && js.claims(&msg.subject) {
                stored = usize::from(js.submit(msg.clone()));
            }
        }
        let subject = msg.subject.clone();
        let msg = Arc::new(msg);
        stored
            + self.fan_out(account, &subject, msg.clone(), from, 0, None, false)
            + self.forward(account, &msg, from, hops)
    }

    /// Delivers a message from a leafnode hub, routed there on `route`, to
    /// the local plain subscribers and to one member of each of `queues`
    pub(crate) fn publish_from_leaf(
        &self,
        msg: Message,
        route: Bytes,
        from: u64,
        queues: &[Bytes],
    ) {
        let routed_on_subject = route == msg.subject;
        let msg = match self.leaf.get() {
            Some(leaf) => leaf.map_domain(msg),
            None => msg,
        };
        // A JetStream API request through the domain is routed on its new subject.
        let route = if routed_on_subject {
            msg.subject.clone()
        } else {
            route
        };
        if let Some(js) = self.jetstream.get() {
            if routed_on_subject
                && self.accounts.has_jetstream(self.home())
                && js.claims(&msg.subject)
            {
                js.submit(msg.clone());
            }
        }
        let home = self.home();
        self.fan_out_to(
            home,
            &route,
            Arc::new(msg),
            from,
            0,
            None,
            Some(queues),
            false,
        );
    }

    /// Delivers `msg` to the subscribers of `route`, which is usually but not
    /// always the message's own subject; returns how many got it
    #[allow(clippy::too_many_arguments)]
    fn fan_out(
        &self,
        account: &Account,
        route: &[u8],
        msg: Arc<Message>,
        from: u64,
        qos: u8,
        blocked: Option<&mut Vec<Blocked>>,
        stall: bool,
    ) -> usize {
        self.fan_out_to(account, route, msg, from, qos, blocked, None, stall)
    }

    /// [Broker::fan_out], delivering only to the queue groups in `queues`
    /// if given (a message from a leafnode hub)
    #[allow(clippy::too_many_arguments)]
    fn fan_out_to(
        &self,
        account: &Account,
        route: &[u8],
        msg: Arc<Message>,
        from: u64,
        qos: u8,
        blocked: Option<&mut Vec<Blocked>>,
        queues: Option<&[Bytes]>,
        stall: bool,
    ) -> usize {
        MATCHES.with(|scratch| match scratch.try_borrow_mut() {
            Ok(mut matches) => {
                account
                    .subs
                    .read()
                    .unwrap()
                    .matches_into(route, &mut matches);
                let delivered = self.deliver_all(
                    account, route, &matches, &msg, from, qos, blocked, queues, stall,
                );
                matches.clear();
                if matches.capacity() > KEEP_MATCHES {
                    *matches = Vec::new();
                }
                delivered
            }
            // Routing from within a delivery: not done today, but safe
            Err(_) => {
                let matches = account.subs.read().unwrap().matches(route);
                self.deliver_all(
                    account, route, &matches, &msg, from, qos, blocked, queues, stall,
                )
            }
        })
    }

    /// Delivers `msg` to the matching subscriptions: to each plain one, and
    /// to one member of each queue group (of those in `queues`, if given),
    /// and forwards it to the hubs that want it; returns how many got it
    #[allow(clippy::too_many_arguments)]
    fn deliver_all(
        &self,
        account: &Account,
        route: &[u8],
        matches: &[Arc<Subscription>],
        msg: &Arc<Message>,
        from: u64,
        qos: u8,
        mut blocked: Option<&mut Vec<Blocked>>,
        queues: Option<&[Bytes]>,
        stall: bool,
    ) -> usize {
        let mut delivered = 0usize;
        let mut groups: HashMap<&Bytes, Vec<&Arc<Subscription>>> = HashMap::new();

        for sub in matches {
            if sub.client.id == from && (sub.no_local || !sub.client.echo.load(Ordering::Relaxed)) {
                continue;
            }
            match &sub.queue {
                Some(queue) if queues.is_some_and(|q| !q.contains(queue)) => {}
                Some(queue) => groups.entry(queue).or_default().push(sub),
                None => {
                    delivered += usize::from(self.deliver(
                        account,
                        sub,
                        msg,
                        qos,
                        from,
                        blocked.as_deref_mut(),
                        stall,
                    ))
                }
            }
        }
        for members in groups.values() {
            // One member of each queue group gets the message. Picking at
            // random spreads the load without shared counters.
            let start = fastrand::usize(..members.len());
            let rotated = members[start..].iter().chain(&members[..start]);
            for sub in rotated {
                if self.deliver(account, sub, msg, qos, from, blocked.as_deref_mut(), stall) {
                    delivered += 1;
                    break;
                }
            }
        }
        if let Some(leaf) = self.leaf.get().filter(|_| self.is_home(account)) {
            let local_group = |q: &[u8]| groups.keys().any(|g| g.as_ref() == q);
            delivered += leaf.forward(route, msg, from, &local_group);
        }
        delivered
    }

    /// Tells a requester that nobody is subscribed to the request subject
    fn send_no_responders(&self, account: &Account, reply: Bytes, to: u64) {
        let status = Arc::new(Message {
            subject: reply,
            reply: None,
            headers: Some(Bytes::from_static(NO_RESPONDERS_HEADER)),
            payload: Bytes::new(),
        });
        let matches = account.subs.read().unwrap().matches(&status.subject);
        for sub in matches.iter().filter(|s| s.client.id == to) {
            self.deliver(account, sub, &status, 0, SERVER_CLIENT_ID, None, false);
        }
    }

    /// Queues `msg` for one subscription (or holds it in `blocked`); returns
    /// whether it was queued. With `stall`, a NATS subscriber whose queue is
    /// filling up is added to the publisher's stall in `blocked`.
    #[allow(clippy::too_many_arguments)]
    fn deliver(
        &self,
        account: &Account,
        sub: &Arc<Subscription>,
        msg: &Arc<Message>,
        qos: u8,
        from: u64,
        blocked: Option<&mut Vec<Blocked>>,
        stall: bool,
    ) -> bool {
        if sub.skips(&msg.subject) {
            return false;
        }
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
                self.index_remove(account, sub);
            }
        }
        let qos = qos.min(sub.qos);
        // Kept for a client that is offline, it could take the room of a
        // QoS 1 message
        if qos == 0 && sub.client.offline.load(Ordering::Relaxed) {
            return false;
        }
        // A client offline for long: nothing is recorded for a full queue,
        // rather than recorded and deleted again with every message
        if sub.log.is_some() && sub.client.drops(msg) {
            sub.client.report_dropping();
            return false;
        }
        let seq = match &sub.log {
            Some(log) if qos > 0 => log.record(msg, qos).unwrap_or(0),
            _ => 0,
        };
        let out = Outbound {
            msg: match sub.client.keeps_long() {
                true => Arc::new(compacted(msg)),
                false => msg.clone(),
            },
            sid: sub.sid.clone(),
            qos,
            seq,
        };
        let forget = || {
            if let (Some(log), true) = (&sub.log, seq > 0) {
                log.forget(seq);
            }
        };
        // The publisher waits for an online MQTT session, but never for itself.
        let client = &sub.client;
        let held = client.backpressure.load(Ordering::Relaxed)
            && !client.lagging.load(Ordering::Relaxed)
            && client.id != from;
        let blocked = match blocked {
            Some(blocked) if held => {
                return self.hold_or_queue(sub, out, blocked, forget);
            }
            blocked => blocked,
        };
        match sub.client.try_send(out) {
            Ok(()) => {
                if sub.client.dropping.load(Ordering::Relaxed) {
                    sub.client.dropping.store(false, Ordering::Relaxed);
                    info!(
                        "Queue of client {} has room again; no longer dropping messages",
                        sub.client.id
                    );
                }
                // Not for itself: a client reading its own messages would wait on itself
                if let Some(blocked) = blocked.filter(|_| client.id != from) {
                    if stall && should_stall(client) {
                        add_stall(blocked, client);
                    }
                }
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) if sub.client.drop_when_full => {
                sub.client.report_dropping();
                forget();
                false
            }
            // Already being disconnected
            Err(mpsc::error::TrySendError::Full(_)) if sub.client.closed.is_cancelled() => false,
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

    /// Queues `out` for an online MQTT session, or holds it for the
    /// publisher to wait on if the session's queue is full
    fn hold_or_queue(
        &self,
        sub: &Arc<Subscription>,
        out: Outbound,
        blocked: &mut Vec<Blocked>,
        forget: impl Fn(),
    ) -> bool {
        let client = &sub.client;
        let hold = |out| {
            Blocked::Held(Held {
                client: client.clone(),
                out: Some(out),
                log: sub.log.clone(),
            })
        };
        // Behind a message already held for this client, to keep the order
        if blocked.iter().any(|b| b.holds_for(client.id)) {
            blocked.push(hold(out));
            return true;
        }
        match client.try_send(out) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(out)) => {
                blocked.push(hold(out));
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                forget();
                false
            }
        }
    }

    fn info(&self, client_id: u64, peer: &str) -> String {
        let mut info = self.info_json(client_id);
        if let Ok(peer) = peer.parse::<std::net::SocketAddr>() {
            info["client_ip"] = peer.ip().to_canonical().to_string().into();
        }
        format!("INFO {info}\r\n")
    }

    /// The fields of INFO; websocket clients get it with their listener's
    pub(crate) fn info_json(&self, client_id: u64) -> serde_json::Value {
        let mut info = serde_json::json!({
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
        if self.auth.nonce_required() {
            info["nonce"] = self.auth.nonce(client_id).into();
        }
        if let Some(domain) = self.leaf.get().and_then(|l| l.domain()) {
            info["domain"] = serde_json::json!(domain);
        }
        info
    }
}

impl Router for Broker {
    /// Looks the subscribers up once for messages to the same subject in a
    /// row, as long as no subscription changes in between: a pull request
    /// gets a batch of messages on one reply subject.
    fn route(&self, to: &[u8], msg: Message) -> usize {
        let home = self.home();
        let msg = Arc::new(msg);
        let mut delivered = {
            let generation = home.generation.load(Ordering::Acquire);
            let mut cache = self.route_cache.lock().unwrap();
            if cache.generation != generation || cache.subject != to {
                let RouteCache {
                    subject, matches, ..
                } = &mut *cache;
                matches.clear();
                home.subs.read().unwrap().matches_into(to, matches);
                subject.clear();
                subject.extend_from_slice(to);
                cache.generation = generation;
            }
            self.deliver_all(
                home,
                to,
                &cache.matches,
                &msg,
                SERVER_CLIENT_ID,
                0,
                None,
                None,
                false,
            )
        };
        // Such as the answer to an API request from another account
        if to == msg.subject {
            delivered += self.forward(home, &msg, SERVER_CLIENT_ID, 0);
        }
        delivered
    }

    fn has_interest(&self, subject: &[u8]) -> bool {
        self.home().subs.read().unwrap().has_match(subject)
            || self.leaf.get().is_some_and(|l| l.has_interest(subject))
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
    /// The user's account, or the global account
    account: Arc<Account>,
    /// Subjects the user may not receive, given to its subscriptions
    deny: Option<Arc<Vec<Bytes>>>,
    /// Who may connect, and as whom: the broker's authenticator, or a
    /// websocket listener's
    auth: Arc<Authenticator>,
    /// Names from the client certificate, for `verify_and_map`
    certificate: Vec<String>,
    /// Sent in INFO for NKEY users to sign
    nonce: Option<String>,
    /// With `allow_responses`: the reply subjects of the requests the
    /// client received, with how many responses it sent and when
    replies: HashMap<Bytes, (i64, Instant)>,
    /// Published messages waiting for room in a subscriber's queue
    blocked: Vec<Blocked>,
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
    async fn run<S>(&mut self, stream: S, info: Option<String>) -> Result<(), ConnectionError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let parser = Parser {
            max_payload: self.broker.config.max_payload,
        };
        let mut rbuf = BytesMut::with_capacity(READ_BUFFER);
        let mut read_size = ReadSize::default();
        let mut wbuf = BytesMut::new();
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);

        if let Some(info) = info {
            writer.write_all(info.as_bytes()).await?;
        }
        let auth_deadline = tokio::time::sleep(self.auth.timeout);
        tokio::pin!(auth_deadline);

        let result = loop {
            if rbuf.capacity() - rbuf.len() < read_size.0 / 2 {
                rbuf.reserve(read_size.0.max(rbuf.len()));
            }
            tokio::select! {
                read = reader.read_buf(&mut rbuf) => {
                    let read = read?;
                    if read == 0 {
                        break Ok(());
                    }
                    read_size.after_read(read);
                    let processed = self.process(&parser, &mut rbuf, &mut wbuf).await;
                    // Read no more until the subscribers have room
                    if !self.blocked.is_empty() {
                        wait_for_room(std::mem::take(&mut self.blocked)).await;
                    }
                    if let Err(e) = processed {
                        wbuf.extend_from_slice(format!("-ERR '{e}'\r\n").as_bytes());
                        break Err(e);
                    }
                    if rbuf.is_empty() && rbuf.capacity() > SHRINK_ABOVE.max(read_size.0) {
                        rbuf = BytesMut::with_capacity(read_size.0);
                    }
                }
                Some(out) = self.rx.recv() => {
                    self.write_out(&mut wbuf, &out);
                    // Batch whatever else is already queued into the same write.
                    while wbuf.len() < 64 * 1024 {
                        let Ok(out) = self.rx.try_recv() else { break };
                        self.write_out(&mut wbuf, &out);
                    }
                }
                _ = ping.tick() => {
                    // A connection quiet since the last ping goes back to a small buffer
                    if rbuf.is_empty() && rbuf.capacity() > READ_BUFFER {
                        rbuf = BytesMut::with_capacity(READ_BUFFER);
                        read_size = ReadSize::default();
                    }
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
                match tokio::time::timeout(WRITE_DEADLINE, writer.write_all(&wbuf)).await {
                    Ok(written) => written?,
                    Err(_) => {
                        warn!(
                            "Client {} is a slow consumer (could not write to it for {WRITE_DEADLINE:?}); disconnecting",
                            self.client.id
                        );
                        self.client.closed.cancel();
                        wbuf.clear();
                        break Err(ConnectionError::SlowConsumer);
                    }
                }
                wbuf.clear();
                if wbuf.capacity() > SHRINK_ABOVE {
                    wbuf = BytesMut::new();
                }
            }
        };

        // Best effort: tell the client why it is being disconnected.
        if !wbuf.is_empty() {
            match tokio::time::timeout(WRITE_DEADLINE, writer.write_all(&wbuf)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => debug!(
                    "Could not send the final error to client {}: {e}",
                    self.client.id
                ),
                Err(_) => debug!(
                    "Could not send the final error to client {}: write timed out",
                    self.client.id
                ),
            }
        }
        result
    }

    async fn process(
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
                    self.authenticate(&options).await?;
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
                        self.write_out(wbuf, &out);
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
                    self.broker.publish_from_nats(
                        &self.account,
                        msg,
                        self.client.id,
                        no_responders,
                        &mut self.blocked,
                    );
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

    async fn authenticate(&mut self, options: &ConnectOptions) -> Result<(), ConnectionError> {
        if !self.auth.required() {
            return Ok(());
        }
        let creds = Credentials {
            user: options.user.as_deref(),
            password: options.pass.as_ref().map(|s| s.0.as_str()),
            token: options.auth_token.as_ref().map(|s| s.0.as_str()),
            certificate: &self.certificate,
            nkey: options.nkey.as_deref(),
            signature: options.sig.as_deref(),
            jwt: options.jwt.as_deref(),
            nonce: self.nonce.as_deref(),
        };
        match self.auth.authenticate(&creds).await {
            Ok(user) => {
                if self.authenticated {
                    // As nats-server: a client that logs in again, possibly
                    // as another user or into another account, loses its
                    // subscriptions, which belong to the earlier login.
                    debug!("Client {} logs in again", self.client.id);
                    self.remove_all_subscriptions();
                    self.replies.clear();
                }
                self.deny = user.as_ref().and_then(|u| deny_list(u));
                self.account = match &user {
                    Some(user) => {
                        debug!(
                            "Client {} authenticated as {:?} in account {}",
                            self.client.id, user.name, user.account.name
                        );
                        user.account.clone()
                    }
                    None => self.broker.accounts.global().clone(),
                };
                self.user = user;
                self.authenticated = true;
                Ok(())
            }
            Err(_) => {
                info!(
                    "Client {} failed to authenticate as {:?}",
                    self.client.id,
                    options
                        .user
                        .as_deref()
                        .or(options.nkey.as_deref())
                        .unwrap_or_default()
                );
                Err(ConnectionError::Authorization)
            }
        }
    }

    /// Whether the user may publish to `subject`: by its permissions, or
    /// as a response it is allowed to send (`allow_responses`)
    fn may_publish(&mut self, subject: &[u8]) -> bool {
        let Some(user) = &self.user else {
            return true;
        };
        if user.may_publish(subject) {
            return true;
        }
        let (Some(allowed), Some(reply)) = (user.responses(), self.replies.get_mut(subject)) else {
            return false;
        };
        // As nats-server: count the response, then check the limits
        reply.0 += 1;
        if (allowed.max > 0 && reply.0 > allowed.max)
            || (!allowed.expires.is_zero() && reply.1.elapsed() > allowed.expires)
        {
            self.replies.remove(subject);
            return false;
        }
        true
    }

    /// Writes a message to the client, and notes its reply subject if the
    /// client may respond to it
    fn write_out(&mut self, wbuf: &mut BytesMut, out: &Outbound) {
        encode_msg(wbuf, &out.msg, &out.sid);
        let Some(reply) = &out.msg.reply else {
            return;
        };
        let Some(allowed) = self.user.as_ref().and_then(|u| u.responses()) else {
            return;
        };
        if self.replies.len() >= MAX_TRACKED_REPLIES {
            self.replies
                .retain(|_, (_, at)| allowed.expires.is_zero() || at.elapsed() <= allowed.expires);
        }
        self.replies.insert(reply.clone(), (0, Instant::now()));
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
            no_local: false,
            mqtt: false,
        });
        self.broker.index_insert(&self.account, &sub);
        // A client reusing a sid replaces its earlier subscription.
        if let Some(old) = self.subs.insert(sid, sub) {
            self.broker.index_remove(&self.account, &old);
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
            self.broker.index_remove(&self.account, &sub);
        }
    }

    fn remove_all_subscriptions(&mut self) {
        for (_, sub) in self.subs.drain() {
            self.broker.index_remove(&self.account, &sub);
        }
    }
}

/// How much a connection reads at a time
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReadSize(pub(crate) usize);

impl Default for ReadSize {
    fn default() -> Self {
        ReadSize(READ_BUFFER)
    }
}

impl ReadSize {
    /// Doubles after a read that filled the buffer, halves after one that
    /// used less than half of it
    pub(crate) fn after_read(&mut self, read: usize) {
        if read >= self.0 {
            self.0 = (self.0 * 2).min(MAX_READ);
        } else if read < self.0 / 2 {
            self.0 = (self.0 / 2).max(READ_BUFFER);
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

    #[test]
    fn a_queue_is_full_once_it_holds_its_bytes() {
        let (tx, mut rx) = mpsc::channel(10);
        let client = ClientHandle::limited(1, tx, true, 1000);
        let out = |size: usize| Outbound {
            msg: Arc::new(Message {
                subject: Bytes::from_static(b"a"),
                reply: None,
                headers: None,
                payload: Bytes::from(vec![0; size]),
            }),
            sid: Bytes::new(),
            qos: 1,
            seq: 0,
        };
        // Whatever its size, a message fits an empty queue
        assert!(client.try_send(out(5000)).is_ok());
        assert!(client.try_send(out(1)).is_err());
        client.received(&rx.try_recv().unwrap());

        assert!(client.try_send(out(300)).is_ok());
        assert!(client.try_send(out(300)).is_ok());
        assert!(client.try_send(out(300)).is_err());
        client.received(&rx.try_recv().unwrap());
        assert!(client.try_send(out(300)).is_ok());

        // Nothing is lost count of
        while let Ok(out) = rx.try_recv() {
            client.received(&out);
        }
        assert_eq!(client.queued_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_compacted_message_is_the_same_message() {
        let read = Bytes::from(vec![b'x'; MAX_READ]);
        let msg = Message {
            subject: read.slice(0..3),
            reply: Some(read.slice(3..5)),
            headers: None,
            payload: read.slice(5..10),
        };
        let copy = compacted(&msg);
        assert_eq!(copy.subject, msg.subject);
        assert_eq!(copy.reply, msg.reply);
        assert_eq!(copy.headers, None);
        assert_eq!(copy.payload, msg.payload);
        // and does not share the buffer
        drop(msg);
        assert!(read.is_unique());
    }

    #[tokio::test]
    async fn delivers_each_message_to_one_member_of_a_queue_group() {
        let broker = Broker::new(BrokerConfig::default());
        let mut receivers = Vec::new();
        for id in 1..=3 {
            let (sub, rx) = subscription(id, "jobs.*", Some("workers"));
            broker.home().subs_write().insert(&sub.subject.clone(), sub);
            receivers.push(rx);
        }
        let (plain, mut plain_rx) = subscription(4, "jobs.>", None);
        broker
            .home()
            .subs_write()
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
        assert_eq!(broker.home().subs.read().unwrap().len(), 0);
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
        assert_eq!(broker.home().subs.read().unwrap().len(), 2);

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
        assert_eq!(broker.home().subs.read().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_client_that_logs_in_again_loses_its_subscriptions() {
        let config: BrokerConfig = r#"
            accounts {
              A { users: [{user: a, password: a}] }
              B { users: [{user: b, password: b}] }
            }
            authorization { token: t0ken }
        "#
        .parse()
        .unwrap();
        let accounts = Accounts::new(&config).unwrap();
        let auth = Authenticator::new(
            config.auth.as_ref(),
            None,
            false,
            &accounts,
            crate::security::Scope::Nats,
        )
        .unwrap();
        let broker = Broker::with_security(config, None, auth);
        let count = |name: &str| accounts.by_name(name).unwrap().subs.read().unwrap().len();
        let mut client = TestClient::connect(&broker).await;
        client
            .send(
                "CONNECT {\"user\":\"a\",\"pass\":\"a\"}\r\nSUB secret.> 1\r\nSUB x 2\r\nPING\r\n",
            )
            .await;
        client.expect("PONG").await;
        assert_eq!(count("A"), 2);

        client
            .send("CONNECT {\"user\":\"b\",\"pass\":\"b\"}\r\nSUB y 3\r\nPING\r\n")
            .await;
        client.expect("PONG").await;
        assert_eq!(count("A"), 0, "subscriptions of the first login are left");
        assert_eq!(count("B"), 1);

        // A token login has no restrictions, in the global account
        client
            .send("CONNECT {\"auth_token\":\"t0ken\"}\r\nSUB z 4\r\nPING\r\n")
            .await;
        client.expect("PONG").await;
        assert_eq!(count("B"), 0);
        assert_eq!(count("$G"), 1);

        // A failed login closes the connection, which removes its subscriptions
        client
            .send("CONNECT {\"user\":\"a\",\"pass\":\"wrong\"}\r\n")
            .await;
        client.expect("-ERR 'Authorization Violation'").await;
        timeout(Duration::from_secs(5), client.task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(count("$G"), 0);
    }

    #[test]
    fn reads_grow_while_they_fill_the_buffer_and_shrink_when_they_do_not() {
        let mut size = ReadSize::default();
        for _ in 0..20 {
            size.after_read(size.0);
        }
        assert_eq!(size, ReadSize(MAX_READ));

        size.after_read(MAX_READ / 2 + 1);
        assert_eq!(
            size,
            ReadSize(MAX_READ),
            "a read of over half keeps the size"
        );

        for _ in 0..20 {
            size.after_read(10);
        }
        assert_eq!(size, ReadSize(READ_BUFFER));
    }

    #[tokio::test]
    async fn delivers_messages_that_span_many_reads_intact() {
        let broker = Broker::new(BrokerConfig::default());
        let mut sub = TestClient::connect(&broker).await;
        let mut publisher = TestClient::connect(&broker).await;
        sub.send("SUB big 1\r\nPING\r\n").await;
        sub.expect("PONG").await;

        let payload = "y".repeat(200_000);
        let mut batch = String::new();
        for i in 0..20 {
            batch.push_str(&format!("PUB small.{i} 1\r\n{}\r\n", i % 10));
        }
        batch.push_str(&format!("PUB big {}\r\n{payload}\r\n", payload.len()));
        publisher.send(&batch).await;

        sub.expect(&format!("MSG big 1 {}", payload.len())).await;
        sub.expect(&payload).await;
    }

    /// The JetStream engine's way in: the same reply subject many times in a row
    #[test]
    fn routing_follows_subscription_changes_between_messages_to_one_subject() {
        let broker = Broker::new(BrokerConfig::default());
        let (first, mut first_rx) = subscription(1, "_INBOX.a", None);
        broker.add_subscription(&first);

        assert_eq!(broker.route(b"_INBOX.a", message("_INBOX.a")), 1);
        assert_eq!(broker.route(b"_INBOX.a", message("_INBOX.a")), 1);
        assert_eq!(drain(&mut first_rx), 2);

        let (second, mut second_rx) = subscription(2, "_INBOX.*", None);
        broker.add_subscription(&second);
        assert_eq!(broker.route(b"_INBOX.a", message("_INBOX.a")), 2);

        broker.remove_subscription(&first);
        assert_eq!(broker.route(b"_INBOX.a", message("_INBOX.a")), 1);
        assert_eq!(drain(&mut first_rx), 1);
        assert_eq!(drain(&mut second_rx), 2);

        broker.remove_subscription(&second);
        assert_eq!(broker.route(b"_INBOX.a", message("_INBOX.a")), 0);
        assert!(!broker.has_interest(b"_INBOX.a"));
    }

    #[tokio::test]
    async fn a_publisher_waits_briefly_for_a_subscriber_that_falls_behind() {
        let broker = Broker::new(BrokerConfig::default());
        let (sub, mut rx) = subscription(1, "s", None);
        broker.add_subscription(&sub);
        let mut blocked = Vec::new();

        // Up to a quarter full: no stall
        for _ in 0..4 {
            broker.publish_from_nats(broker.home(), message("s"), 99, false, &mut blocked);
        }
        assert!(blocked.is_empty());
        // Beyond: one stall, however many messages
        for _ in 0..10 {
            broker.publish_from_nats(broker.home(), message("s"), 99, false, &mut blocked);
        }
        assert_eq!(blocked.len(), 1);

        // Nobody reads: the stall ends on its own, and nothing was dropped
        let started = tokio::time::Instant::now();
        wait_for_room(std::mem::take(&mut blocked)).await;
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(drain(&mut rx), 14);
        assert!(!sub.client.closed.is_cancelled());
    }

    #[tokio::test]
    async fn a_stall_ends_once_the_subscriber_has_caught_up() {
        let broker = Broker::new(BrokerConfig::default());
        let (sub, mut rx) = subscription(1, "s", None);
        broker.add_subscription(&sub);
        let mut blocked = Vec::new();
        for _ in 0..10 {
            broker.publish_from_nats(broker.home(), message("s"), 99, false, &mut blocked);
        }
        let [stall] = <[Blocked; 1]>::try_from(blocked).ok().unwrap();

        for _ in 0..6 {
            rx.try_recv().unwrap();
        }
        // Done at the first poll: a zero timeout polls the future once
        assert!(
            timeout(Duration::ZERO, wait_for_room(vec![stall]))
                .await
                .is_ok(),
            "waited although there was room"
        );
    }

    #[tokio::test]
    async fn a_read_batch_stalls_once_for_all_lagging_subscribers() {
        let broker = Broker::new(BrokerConfig::default());
        let subs: Vec<_> = (1..=10).map(|id| subscription(id, "s", None)).collect();
        for (sub, _) in &subs {
            broker.add_subscription(sub);
        }
        let mut blocked = Vec::new();
        for _ in 0..10 {
            broker.publish_from_nats(broker.home(), message("s"), 99, false, &mut blocked);
        }
        let [Blocked::Stall(stalled)] = &blocked[..] else {
            panic!("expected one stall for the batch");
        };
        assert_eq!(stalled.len(), 10);

        // Nobody reads: the publisher waits one STALL in all, not one each
        let started = std::time::Instant::now();
        wait_for_room(std::mem::take(&mut blocked)).await;
        let waited = started.elapsed();
        assert!(waited >= STALL, "waited {waited:?}");
        assert!(waited < 4 * STALL, "waited {waited:?} for 10 subscribers");
        for (sub, _) in &subs {
            assert!(!sub.client.closed.is_cancelled());
        }
    }

    #[tokio::test]
    async fn a_shared_stall_lasts_while_any_subscriber_lags() {
        let broker = Broker::new(BrokerConfig::default());
        let (first, mut first_rx) = subscription(1, "s", None);
        let (second, mut second_rx) = subscription(2, "s", None);
        broker.add_subscription(&first);
        broker.add_subscription(&second);
        let mut blocked = Vec::new();
        for _ in 0..10 {
            broker.publish_from_nats(broker.home(), message("s"), 99, false, &mut blocked);
        }
        let [stall] = <[Blocked; 1]>::try_from(blocked).ok().unwrap();

        for _ in 0..6 {
            first_rx.try_recv().unwrap();
        }
        let mut stall = Box::pin(wait_for_room(vec![stall]));
        // Polled once: a timeout takes longer than the stall on Windows, whose
        // timers have a resolution of 15 ms
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(stall.as_mut(), cx))
        });
        assert!(
            polled.await.is_pending(),
            "stopped waiting although the second subscriber still lags"
        );
        for _ in 0..6 {
            second_rx.try_recv().unwrap();
        }
        assert!(
            timeout(Duration::from_millis(5), stall).await.is_ok(),
            "waited although both had caught up"
        );
    }

    #[tokio::test]
    async fn a_publisher_does_not_stall_on_itself() {
        let broker = Broker::new(BrokerConfig::default());
        let (sub, _rx) = subscription(1, "s", None);
        broker.add_subscription(&sub);
        let mut blocked = Vec::new();
        for _ in 0..15 {
            broker.publish_from_nats(broker.home(), message("s"), 1, false, &mut blocked);
        }
        assert!(blocked.is_empty());
    }

    #[tokio::test]
    async fn an_mqtt_publisher_is_not_stalled_by_nats_subscribers() {
        let broker = Broker::new(BrokerConfig::default());
        let (sub, mut rx) = subscription(1, "s", None);
        broker.add_subscription(&sub);
        let mut blocked = Vec::new();
        for _ in 0..15 {
            broker.publish_and_store(message("s"), 99, false, 0, None, Some(&mut blocked));
        }
        assert!(blocked.is_empty());
        assert_eq!(drain(&mut rx), 15);
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_is_disconnected_after_the_write_deadline() {
        let broker = Arc::new(Broker::new(BrokerConfig::default()));
        let mut stuck = TestClient::connect(&broker).await;
        stuck.send("CONNECT {}\r\nSUB s 1\r\nPING\r\n").await;
        stuck.expect("PONG").await;
        // From here on it reads nothing

        let mut publisher = TestClient::connect(&broker).await;
        publisher.send("CONNECT {}\r\n").await;
        let batch = "PUB s 100\r\n".to_string() + &"x".repeat(100) + "\r\n";
        let batch = batch.repeat(1000);
        for _ in 0..10 {
            publisher.send(&batch).await;
        }
        publisher.send("PING\r\n").await;
        publisher.expect("PONG").await;

        timeout(WRITE_DEADLINE * 5, &mut stuck.task)
            .await
            .expect("the stuck client was not disconnected")
            .unwrap();
        // The publisher is unaffected
        publisher.send("PING\r\n").await;
        publisher.expect("PONG").await;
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
                broker.auth().clone(),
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
            no_local: false,
            mqtt: false,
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
