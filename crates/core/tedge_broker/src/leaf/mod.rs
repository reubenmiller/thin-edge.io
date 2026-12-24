//! Leafnode client: the broker dials a hub (nats-server's
//! `leafnodes { remotes: [...] }`) and joins its subject space
//!
//! - Interest: the subjects local clients (NATS and MQTT) subscribe to are
//!   sent to the hub as `LS+`/`LS-`, so it forwards what its clients publish
//!   on them; the hub's interest is kept in its own index, so that local
//!   publishes it wants are forwarded to it.
//! - Queue groups span both sides: a message goes to a local member of a
//!   group when there is one, and to the hub's members otherwise.
//! - A message is never sent back to where it came from, nor from one remote
//!   to another, so there are no loops.
//! - With a JetStream domain, the hub reaches this broker's JetStream API as
//!   `$JS.<domain>.API`; the plain `$JS.API` stays local in both directions,
//!   as nats-server does for a leaf with its own JetStream. The hub's clients
//!   acknowledge messages on `$JS.ACK.<domain>`, so that the leaves of a hub do
//!   not take each other's acks for theirs.
//!
//! - The permissions the hub gives the leaf user (`perms.rs`) limit what is
//!   announced and sent, so a permission-limited user does not get the
//!   connection closed.
//!
//! Each remote has one task (`conn.rs`) that connects, reconnects, reads
//! from the hub and writes what is queued for it. What is queued for a hub is
//! bounded in bytes ([`MAX_PENDING`]); beyond that, messages for it are
//! dropped, and a hub that takes no data for the write deadline is
//! disconnected as a slow consumer.

pub(crate) mod config;
mod conn;
mod creds;
mod perms;
mod proto;

use crate::jetstream::api::subject_matches;
use crate::protocol::Message;
use crate::server::Broker;
use crate::sublist::Sublist;
use bytes::Bytes;
pub use config::LeafConfig;
use config::RemoteConfig;
use perms::HubPermissions;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Messages and interest changes queued for a hub before further messages
/// are dropped (the channel allocates slots only as they are used)
const OUTBOUND_QUEUE: usize = 65_536;

/// Bytes of messages queued for a hub before further messages for it are
/// dropped. A single larger message is still queued when nothing else is.
pub(crate) const MAX_PENDING: usize = 8 * 1024 * 1024;

/// Internal subjects that never cross to the hub
const LOCAL_ONLY_PREFIX: &[u8] = b"$MQTT.";
const JS_API_PREFIX: &[u8] = b"$JS.API.";
const JS_ACK_PREFIX: &[u8] = b"$JS.ACK.";
/// What a remote with a list of imports receives as well: the replies to
/// requests, and what JetStream needs, both only as local clients ask for them
const ALWAYS_IMPORTED: [&[u8]; 2] = [b"_INBOX.", b"$JS."];

/// A subject, with the queue group for queue subscriptions
type InterestKey = (Bytes, Option<Bytes>);

/// The leafnode side of the broker: the JetStream domain and the remotes
pub(crate) struct Leaf {
    /// `$JS.<domain>.API.`, the prefix mapped to `$JS.API.`
    domain_api: Option<Bytes>,
    /// `$JS.ACK.<domain>.`, what the hub's clients acknowledge messages on
    domain_ack: Option<Bytes>,
    domain: Option<String>,
    name: Option<String>,
    /// The broker runs JetStream, so `$JS.API` is answered locally
    local_js: bool,
    remotes: Vec<Arc<Remote>>,
    reconnect: std::time::Duration,
    /// Local subscriptions: plain ones counted, queue ones by weight
    interest: Mutex<HashMap<InterestKey, u32>>,
}

/// One hub this broker is a leaf of
pub(crate) struct Remote {
    /// The client id messages from the hub are published with
    pub id: u64,
    config: RemoteConfig,
    imports: Option<Vec<Bytes>>,
    deny_imports: Vec<Bytes>,
    deny_exports: Vec<Bytes>,
    connected: AtomicBool,
    hub: RwLock<HubInterest>,
    tx: mpsc::Sender<Outbound>,
    rx: Mutex<Option<mpsc::Receiver<Outbound>>>,
    /// An interest change could not be queued: compare all of it again
    resync: AtomicBool,
    /// A message was dropped for a full queue; logged once per episode
    dropping: AtomicBool,
    /// Bytes of the messages queued in `tx`
    pending: AtomicUsize,
    /// What the hub lets the leaf user do, on the current connection
    perms: RwLock<Option<Arc<HubPermissions>>>,
}

/// What the hub's clients subscribe to
#[derive(Default)]
struct HubInterest {
    index: Sublist<HubSub>,
    entries: HashMap<InterestKey, Arc<HubSub>>,
}

struct HubSub {
    queue: Option<Bytes>,
}

pub(crate) enum Outbound {
    Msg {
        route: Bytes,
        msg: Arc<Message>,
        queues: Vec<Bytes>,
        /// What it counts in [`Remote::pending`]
        size: usize,
    },
    /// The local interest in this subject (and queue) changed
    Interest(InterestKey),
}

impl Leaf {
    pub fn new(config: LeafConfig, local_js: bool, mut next_id: impl FnMut() -> u64) -> Arc<Leaf> {
        let remotes = config
            .remotes
            .into_iter()
            .map(|config| {
                let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE);
                let subjects = |list: &[String]| -> Vec<Bytes> {
                    list.iter().map(|s| Bytes::from(s.clone())).collect()
                };
                Arc::new(Remote {
                    id: next_id(),
                    imports: config.imports.as_deref().map(subjects),
                    deny_imports: subjects(&config.deny_imports),
                    deny_exports: subjects(&config.deny_exports),
                    config,
                    connected: AtomicBool::new(false),
                    hub: RwLock::default(),
                    tx,
                    rx: Mutex::new(Some(rx)),
                    resync: AtomicBool::new(false),
                    dropping: AtomicBool::new(false),
                    pending: AtomicUsize::new(0),
                    perms: RwLock::new(None),
                })
            })
            .collect();
        Arc::new(Leaf {
            domain_api: config
                .domain
                .as_ref()
                .map(|d| Bytes::from(format!("$JS.{d}.API."))),
            domain_ack: config
                .domain
                .as_ref()
                .map(|d| Bytes::from(format!("$JS.ACK.{d}."))),
            domain: config.domain,
            name: config.name,
            local_js,
            remotes,
            reconnect: config.reconnect,
            interest: Mutex::default(),
        })
    }

    pub fn domain(&self) -> Option<&str> {
        self.domain.as_deref()
    }

    /// The name the hubs know this broker by. By default, one that no other
    /// broker has and that stays the same: a hub drops the connection of a
    /// broker when another one connects with its name.
    fn name(&self, broker: &Broker) -> String {
        self.name.clone().unwrap_or_else(|| {
            let store = broker.config.jetstream.as_ref();
            let id = store.and_then(|js| crate::runtime_dir::store_id(&js.store_dir).ok());
            let id = id.unwrap_or_else(|| broker.server_id().to_string());
            format!("tedge-broker-{id}")
        })
    }

    /// Starts one task per remote
    pub fn start(
        self: &Arc<Self>,
        broker: Arc<Broker>,
        shutdown: CancellationToken,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        self.remotes
            .iter()
            .filter_map(|remote| {
                let rx = remote.rx.lock().unwrap().take()?;
                Some(tokio::spawn(conn::run(
                    self.clone(),
                    remote.clone(),
                    broker.clone(),
                    rx,
                    shutdown.clone(),
                )))
            })
            .collect()
    }

    /// Rewrites a request to `$JS.<domain>.API.x` as one to `$JS.API.x`,
    /// so the local JetStream answers it
    pub fn map_domain(&self, mut msg: Message) -> Message {
        if let Some(subject) = self.map_domain_subject(&msg.subject) {
            msg.subject = subject;
        }
        msg
    }

    /// The local subject of a request to the domain, if `subject` is one
    pub fn map_domain_subject(&self, subject: &[u8]) -> Option<Bytes> {
        let request = subject.strip_prefix(&self.domain_api.as_ref()?[..])?;
        Some(Bytes::from([JS_API_PREFIX, request].concat()))
    }

    /// Whether a message from this client came from a hub
    pub fn is_remote(&self, client: u64) -> bool {
        self.remotes.iter().any(|r| r.id == client)
    }

    /// Whether a message from a hub may be delivered here
    fn may_import(&self, remote: &Remote, route: &[u8]) -> bool {
        !(self.local_js && route.starts_with(JS_API_PREFIX))
            && !(self.local_js && self.is_ack_of_another(route))
            && remote.imports(route)
            && !remote
                .deny_imports
                .iter()
                .any(|d| subject_matches(d, route))
            && !remote.perms().is_some_and(|p| p.denies_import(route))
    }

    /// Whether this acknowledges a message of another broker's JetStream
    fn is_ack_of_another(&self, route: &[u8]) -> bool {
        let own = self.domain_ack.as_ref();
        route.starts_with(JS_ACK_PREFIX) && !own.is_some_and(|own| route.starts_with(own))
    }

    /// The reply subject of a message for the hub. For one of the local
    /// JetStream, where to acknowledge it, in the form of nats-server's
    /// `$JS.ACK.<domain>.<account>.<stream>. ... .<pending>.<random>`
    fn exported_reply(&self, reply: &Bytes) -> Bytes {
        match (&self.domain_ack, reply.strip_prefix(JS_ACK_PREFIX)) {
            (Some(prefix), Some(rest))
                if self.local_js && reply.iter().filter(|b| **b == b'.').count() == 8 =>
            {
                Bytes::from([&prefix[..], b"_.", rest, b"._"].concat())
            }
            _ => reply.clone(),
        }
    }

    /// A local subscription was added (`delta` 1) or removed (-1)
    pub fn interest(&self, subject: &Bytes, queue: Option<&Bytes>, delta: i32) {
        if subject.starts_with(LOCAL_ONLY_PREFIX) {
            return;
        }
        let key = (subject.clone(), queue.cloned());
        let (before, after) = {
            let mut interest = self.interest.lock().unwrap();
            let count = interest.entry(key.clone()).or_insert(0);
            let before = *count;
            *count = count.saturating_add_signed(delta);
            let after = *count;
            if after == 0 {
                interest.remove(&key);
            }
            (before, after)
        };
        // Plain interest is all or nothing; a queue group has a weight.
        let changed = match queue {
            Some(_) => before != after,
            None => (before == 0) != (after == 0),
        };
        if !changed {
            return;
        }
        for remote in &self.remotes {
            if remote.connected.load(Ordering::Acquire)
                && remote.tx.try_send(Outbound::Interest(key.clone())).is_err()
            {
                remote.resync.store(true, Ordering::Release);
            }
        }
    }

    /// The interest to announce to a hub for one key: 0 for none, else the
    /// queue weight (1 for plain subscriptions)
    fn wanted(&self, remote: &Remote, key: &InterestKey) -> u32 {
        let perms = remote.perms();
        if perms.as_ref().is_some_and(|p| !p.may_import(&key.0)) {
            return 0;
        }
        if self.static_interest().iter().any(|s| s == &key.0) && key.1.is_none() {
            return 1;
        }
        if !self.may_announce(remote, &key.0) {
            return 0;
        }
        self.interest.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    /// Everything to announce to a hub
    fn wanted_all(&self, remote: &Remote) -> HashMap<InterestKey, u32> {
        let mut wanted: HashMap<InterestKey, u32> = self
            .interest
            .lock()
            .unwrap()
            .iter()
            .filter(|((subject, _), _)| self.may_announce(remote, subject))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for subject in self.static_interest() {
            wanted.insert((subject, None), 1);
        }
        if let Some(perms) = remote.perms() {
            wanted.retain(|(subject, _), _| perms.may_import(subject));
        }
        wanted
    }

    /// The subjects the broker itself answers for the hub: its JetStream
    /// API under its domain and the acks of its consumers
    fn static_interest(&self) -> Vec<Bytes> {
        match (&self.domain_api, &self.domain_ack, self.local_js) {
            (Some(api), Some(ack), true) => [api, ack]
                .map(|prefix| Bytes::from([prefix, &b">"[..]].concat()))
                .into(),
            _ => Vec::new(),
        }
    }

    /// Whether a local subscription is announced to the hub. One that lies
    /// within a denied import, or outside the imports, is not; a wider one is,
    /// and the other messages are dropped as they arrive, as nats-server does.
    fn may_announce(&self, remote: &Remote, subject: &[u8]) -> bool {
        !subject.starts_with(LOCAL_ONLY_PREFIX)
            && !(self.local_js && subject.starts_with(JS_API_PREFIX))
            && remote.imports(subject)
            && !remote.deny_imports.iter().any(|d| is_subset(subject, d))
    }

    /// Sends a message routed on `route` to the hubs that want it; returns
    /// how many will get it. `local_group` tells whether a queue group has a
    /// local member, which is then preferred to the hub's members.
    pub fn forward(
        &self,
        route: &[u8],
        msg: &Arc<Message>,
        from: u64,
        local_group: &dyn Fn(&[u8]) -> bool,
    ) -> usize {
        if self.is_remote(from) || route.starts_with(LOCAL_ONLY_PREFIX) {
            return 0;
        }
        if self.local_js && route.starts_with(JS_API_PREFIX) {
            return 0;
        }
        let mut forwarded = 0;
        for remote in &self.remotes {
            if !remote.connected.load(Ordering::Acquire)
                || remote
                    .deny_exports
                    .iter()
                    .any(|d| subject_matches(d, route))
            {
                continue;
            }
            if remote.perms().is_some_and(|p| !p.may_export(route)) {
                continue;
            }
            let mut plain = false;
            let mut queues: Vec<Bytes> = Vec::new();
            for sub in remote.hub.read().unwrap().index.matches(route) {
                match &sub.queue {
                    None => plain = true,
                    Some(q) if !local_group(q) && !queues.contains(q) => queues.push(q.clone()),
                    Some(_) => {}
                }
            }
            if !plain && queues.is_empty() {
                continue;
            }
            let size = message_size(route, msg);
            let before = remote.pending.fetch_add(size, Ordering::AcqRel);
            let out = Outbound::Msg {
                route: Bytes::copy_from_slice(route),
                msg: msg.clone(),
                queues,
                size,
            };
            let sent = if before > 0 && before + size > MAX_PENDING {
                Err(())
            } else {
                remote.tx.try_send(out).map_err(|_| ())
            };
            match sent {
                Ok(()) => {
                    remote.dropping.store(false, Ordering::Relaxed);
                    forwarded += 1;
                }
                Err(()) => {
                    remote.pending.fetch_sub(size, Ordering::AcqRel);
                    if !remote.dropping.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            "The leafnode connection to {} is not keeping up; dropping messages for it",
                            remote.name()
                        );
                    }
                }
            }
        }
        forwarded
    }

    /// Whether a hub wants messages on this subject
    pub fn has_interest(&self, subject: &[u8]) -> bool {
        self.remotes.iter().any(|r| {
            r.connected.load(Ordering::Acquire)
                && !r.perms().is_some_and(|p| !p.may_export(subject))
                && !r.hub.read().unwrap().index.matches(subject).is_empty()
        })
    }
}

/// What a queued message counts against [`MAX_PENDING`]
fn message_size(route: &[u8], msg: &Message) -> usize {
    route.len()
        + msg.subject.len()
        + msg.reply.as_ref().map_or(0, |r| r.len())
        + msg.headers.as_ref().map_or(0, |h| h.len())
        + msg.payload.len()
}

impl Remote {
    /// The first URL, without credentials, for logs
    fn name(&self) -> String {
        config::redact(self.config.urls.first().map_or("", String::as_str))
    }

    /// Whether some subject matching `subject` is one to receive from the hub
    fn imports(&self, subject: &[u8]) -> bool {
        self.imports.as_ref().is_none_or(|imports| {
            ALWAYS_IMPORTED.iter().any(|p| subject.starts_with(p))
                || imports.iter().any(|i| overlap(subject, i))
        })
    }

    /// Records what the hub subscribed to
    fn hub_subscribed(&self, subject: Bytes, queue: Option<(Bytes, u32)>) {
        if !crate::protocol::is_valid_subscribe_subject(&subject) {
            return;
        }
        let weight = queue.as_ref().map_or(1, |(_, w)| *w);
        let key = (subject, queue.map(|(q, _)| q));
        if weight == 0 {
            return self.hub_unsubscribed(key);
        }
        let mut hub = self.hub.write().unwrap();
        if hub.entries.contains_key(&key) {
            return;
        }
        let sub = Arc::new(HubSub {
            queue: key.1.clone(),
        });
        hub.index.insert(&key.0, sub.clone());
        hub.entries.insert(key, sub);
    }

    fn hub_unsubscribed(&self, key: InterestKey) {
        let mut hub = self.hub.write().unwrap();
        if let Some(sub) = hub.entries.remove(&key) {
            hub.index.remove(&key.0, &sub);
        }
    }

    /// Forgets the hub's interest and permissions when the connection is lost
    fn disconnected(&self) {
        self.connected.store(false, Ordering::Release);
        *self.hub.write().unwrap() = HubInterest::default();
        *self.perms.write().unwrap() = None;
    }

    fn perms(&self) -> Option<Arc<HubPermissions>> {
        self.perms.read().unwrap().clone()
    }

    fn set_perms(&self, perms: HubPermissions) {
        *self.perms.write().unwrap() = Some(Arc::new(perms));
    }

    /// A queued item left the queue: to be written, or dropped
    fn dequeued(&self, out: &Outbound) {
        if let Outbound::Msg { size, .. } = out {
            self.pending.fetch_sub(*size, Ordering::AcqRel);
        }
    }
}

/// Whether a subject matches both patterns
fn overlap(a: &[u8], b: &[u8]) -> bool {
    let mut a = a.split(|b| *b == b'.');
    let mut b = b.split(|b| *b == b'.');
    loop {
        match (a.next(), b.next()) {
            (Some(b">"), Some(_)) | (Some(_), Some(b">")) | (None, None) => return true,
            (Some(a), Some(b)) if a == b || a == b"*" || b == b"*" => {}
            _ => return false,
        }
    }
}

/// Whether every subject matching `subject` (which may hold wildcards) also
/// matches `pattern`
fn is_subset(subject: &[u8], pattern: &[u8]) -> bool {
    let mut s = subject.split(|b| *b == b'.');
    let mut p = pattern.split(|b| *b == b'.');
    loop {
        match (s.next(), p.next()) {
            (Some(_), Some(b">")) => return true,
            (Some(b">"), _) => return false,
            (Some(_), Some(b"*")) => {}
            (Some(b"*"), Some(_)) => return false,
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::RemoteConfig;

    fn leaf(remote: RemoteConfig, domain: Option<&str>) -> (Arc<Leaf>, mpsc::Receiver<Outbound>) {
        let mut id = 100;
        let leaf = Leaf::new(
            LeafConfig {
                domain: domain.map(str::to_string),
                remotes: vec![remote],
                ..LeafConfig::default()
            },
            true,
            || {
                id += 1;
                id
            },
        );
        let rx = leaf.remotes[0].rx.lock().unwrap().take().unwrap();
        leaf.remotes[0].connected.store(true, Ordering::Release);
        (leaf, rx)
    }

    fn remote() -> RemoteConfig {
        RemoteConfig {
            urls: vec!["nats://hub:7422".into()],
            credentials: None,
            tls: None,
            imports: None,
            deny_imports: vec!["secret.in.>".into()],
            deny_exports: vec!["secret.out.>".into()],
        }
    }

    fn msg(subject: &'static str) -> Arc<Message> {
        Arc::new(Message {
            subject: Bytes::from_static(subject.as_bytes()),
            reply: None,
            headers: None,
            payload: Bytes::new(),
        })
    }

    fn b(s: &'static str) -> Bytes {
        Bytes::from_static(s.as_bytes())
    }

    fn sent(rx: &mut mpsc::Receiver<Outbound>) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|out| match out {
                Outbound::Msg { route, queues, .. } => format!(
                    "MSG {} {:?}",
                    String::from_utf8_lossy(&route),
                    queues
                        .iter()
                        .map(|q| String::from_utf8_lossy(q).into_owned())
                        .collect::<Vec<_>>()
                ),
                Outbound::Interest((s, q)) => format!(
                    "INTEREST {} {:?}",
                    String::from_utf8_lossy(&s),
                    q.map(|q| String::from_utf8_lossy(&q).into_owned())
                ),
            })
            .collect()
    }

    #[test]
    fn forwards_what_the_hub_wants_preferring_local_queue_members() {
        let (leaf, mut rx) = leaf(remote(), None);
        let hub = &leaf.remotes[0];
        hub.hub_subscribed(b("up.>"), None);
        hub.hub_subscribed(b("work"), Some((b("workers"), 1)));
        hub.hub_subscribed(b("work"), Some((b("other"), 2)));
        hub.hub_subscribed(b("secret.>"), None);
        let none = |_: &[u8]| false;
        let workers_here = |q: &[u8]| q == b"workers";

        assert_eq!(leaf.forward(b"up.a", &msg("up.a"), 1, &none), 1);
        assert_eq!(leaf.forward(b"down.a", &msg("down.a"), 1, &none), 0);
        assert_eq!(leaf.forward(b"work", &msg("work"), 1, &workers_here), 1);
        assert_eq!(
            leaf.forward(b"secret.out.x", &msg("secret.out.x"), 1, &none),
            0
        );
        assert_eq!(leaf.forward(b"secret.ok", &msg("secret.ok"), 1, &none), 1);
        // never back to the hub, nor the JetStream API, nor internal subjects
        assert_eq!(leaf.forward(b"up.b", &msg("up.b"), hub.id, &none), 0);
        hub.hub_subscribed(b(">"), None);
        assert_eq!(
            leaf.forward(b"$JS.API.INFO", &msg("$JS.API.INFO"), 1, &none),
            0
        );
        assert_eq!(
            leaf.forward(b"$MQTT.ack.1", &msg("$MQTT.ack.1"), 1, &none),
            0
        );

        assert_eq!(
            sent(&mut rx),
            vec![
                "MSG up.a []".to_string(),
                "MSG work [\"other\"]".to_string(),
                "MSG secret.ok []".to_string(),
            ]
        );
    }

    #[test]
    fn what_is_queued_for_a_hub_is_bounded_in_bytes() {
        let (leaf, mut rx) = leaf(remote(), None);
        let hub = &leaf.remotes[0];
        hub.hub_subscribed(b(">"), None);
        let none = |_: &[u8]| false;
        let big = |len: usize| {
            Arc::new(Message {
                subject: b("big"),
                reply: None,
                headers: None,
                payload: Bytes::from(vec![0u8; len]),
            })
        };
        let mib = 1024 * 1024;
        let queued = (0..20)
            .map(|_| leaf.forward(b"big", &big(mib), 1, &none))
            .sum::<usize>();
        assert_eq!(queued, 7);
        assert!(hub.pending.load(Ordering::Acquire) <= MAX_PENDING);

        // Taking messages off the queue makes room again
        while let Ok(out) = rx.try_recv() {
            hub.dequeued(&out);
        }
        assert_eq!(hub.pending.load(Ordering::Acquire), 0);
        // A single message larger than the bound still goes when nothing else waits
        assert_eq!(leaf.forward(b"big", &big(MAX_PENDING + 1), 1, &none), 1);
        assert_eq!(leaf.forward(b"big", &big(1), 1, &none), 0);
    }

    #[test]
    fn keeps_to_the_permissions_of_the_hub() {
        let (leaf, mut rx) = leaf(remote(), Some("dev1"));
        let hub = &leaf.remotes[0];
        hub.hub_subscribed(b(">"), None);
        for subject in ["down.x", "other.x", "_INBOX.>", ">"] {
            leaf.interest(&Bytes::from_static(subject.as_bytes()), None, 1);
        }
        let _ = sent(&mut rx);
        hub.set_perms(
            perms::HubPermissions::from_info(&serde_json::json!({
                "import": {"allow": ["down.>"], "deny": ["down.secret.>"]},
                "export": {"allow": ["up.>"]},
            }))
            .unwrap(),
        );
        let mut wanted: Vec<_> = leaf
            .wanted_all(hub)
            .into_keys()
            .map(|(s, _)| String::from_utf8_lossy(&s).into_owned())
            .collect();
        wanted.sort();
        // not the JetStream domain API nor the acks, outside the permissions
        assert_eq!(wanted, vec![">", "down.x"]);
        assert_eq!(leaf.wanted(hub, &(b("other.x"), None)), 0);
        assert_eq!(leaf.wanted(hub, &(b("$JS.dev1.API.>"), None)), 0);
        assert_eq!(leaf.wanted(hub, &(b("down.x"), None)), 1);

        let none = |_: &[u8]| false;
        assert_eq!(leaf.forward(b"up.a", &msg("up.a"), 1, &none), 1);
        assert_eq!(leaf.forward(b"other.a", &msg("other.a"), 1, &none), 0);
        assert!(leaf.has_interest(b"up.a"));
        assert!(!leaf.has_interest(b"other.a"));
        assert!(leaf.may_import(hub, b"down.x"));
        assert!(!leaf.may_import(hub, b"down.secret.x"));

        // Each connection starts without them
        hub.disconnected();
        assert!(hub.perms().is_none());
    }

    #[test]
    fn the_hubs_interest_follows_ls_plus_and_minus_and_is_forgotten_on_disconnect() {
        let (leaf, _rx) = leaf(remote(), None);
        let hub = &leaf.remotes[0];
        hub.hub_subscribed(b("a.*"), None);
        hub.hub_subscribed(b("a.*"), None);
        assert!(leaf.has_interest(b"a.b"));
        hub.hub_unsubscribed((b("a.*"), None));
        assert!(!leaf.has_interest(b"a.b"));

        hub.hub_subscribed(b("q"), Some((b("g"), 2)));
        assert!(leaf.has_interest(b"q"));
        hub.hub_subscribed(b("q"), Some((b("g"), 0)));
        assert!(!leaf.has_interest(b"q"));

        hub.hub_subscribed(b("c"), None);
        hub.hub_subscribed(b("bad..subject"), None);
        hub.disconnected();
        assert!(!leaf.has_interest(b"c"));
        assert_eq!(hub.hub.read().unwrap().entries.len(), 0);
    }

    #[test]
    fn local_interest_changes_are_queued_for_connected_hubs() {
        let (leaf, mut rx) = leaf(remote(), None);
        leaf.interest(&b("x"), None, 1);
        leaf.interest(&b("x"), None, 1);
        leaf.interest(&b("x"), None, -1);
        leaf.interest(&b("x"), None, -1);
        leaf.interest(&b("w"), Some(&b("g")), 1);
        leaf.interest(&b("w"), Some(&b("g")), 1);
        leaf.interest(&b("$MQTT.ack.1"), None, 1);

        assert_eq!(
            sent(&mut rx),
            vec![
                "INTEREST x None",
                "INTEREST x None",
                "INTEREST w Some(\"g\")",
                "INTEREST w Some(\"g\")",
            ]
        );
        let hub = &leaf.remotes[0];
        assert_eq!(leaf.wanted(hub, &(b("w"), Some(b("g")))), 2);
        assert_eq!(leaf.wanted(hub, &(b("x"), None)), 0);
    }

    #[test]
    fn announces_the_domain_api_but_not_denied_or_local_subjects() {
        let (leaf, _rx) = leaf(remote(), Some("dev1"));
        let hub = &leaf.remotes[0];
        for subject in [
            "te.>",
            "secret.>",
            "secret.in.x",
            "secret.in.>",
            "$JS.API.>",
            "_INBOX.a.*",
        ] {
            leaf.interest(&Bytes::from_static(subject.as_bytes()), None, 1);
        }
        let mut wanted: Vec<_> = leaf
            .wanted_all(hub)
            .into_keys()
            .map(|(s, _)| String::from_utf8_lossy(&s).into_owned())
            .collect();
        wanted.sort();
        assert_eq!(
            wanted,
            vec![
                "$JS.ACK.dev1.>",
                "$JS.dev1.API.>",
                "_INBOX.a.*",
                "secret.>",
                "te.>"
            ]
        );
        assert_eq!(leaf.wanted(hub, &(b("$JS.dev1.API.>"), None)), 1);
    }

    #[test]
    fn maps_the_domain_api_to_the_local_api() {
        let (leaf, _rx) = leaf(remote(), Some("dev1"));
        let mapped = leaf.map_domain(Message {
            subject: b("$JS.dev1.API.STREAM.INFO.DEV"),
            reply: Some(b("_INBOX.1")),
            headers: None,
            payload: Bytes::new(),
        });
        assert_eq!(mapped.subject, b("$JS.API.STREAM.INFO.DEV"));
        assert_eq!(mapped.reply, Some(b("_INBOX.1")));
        let other = leaf.map_domain((*msg("$JS.hub.API.INFO")).clone());
        assert_eq!(other.subject, b("$JS.hub.API.INFO"));
        assert_eq!(leaf.domain(), Some("dev1"));
    }

    #[test]
    fn messages_of_another_leafs_jetstream_are_not_acknowledged_here() {
        let (leaf, _rx) = leaf(remote(), Some("dev1"));
        let hub = &leaf.remotes[0];
        let ack = "$JS.ACK.S.C.1.5.5.1700000000000000000.0";
        let exported = leaf.exported_reply(&b(ack));
        assert_eq!(
            exported,
            b("$JS.ACK.dev1._.S.C.1.5.5.1700000000000000000.0._")
        );
        assert!(leaf.may_import(hub, &exported));
        assert!(!leaf.may_import(hub, ack.as_bytes()));
        assert!(!leaf.may_import(hub, b"$JS.ACK.dev2._.S.C.1.5.5.1700000000000000000.0._"));
        assert_eq!(leaf.exported_reply(&b("_INBOX.a.1")), b("_INBOX.a.1"));
        // Already of another domain
        let other = b("$JS.ACK.dev2._.S.C.1.5.5.1700000000000000000.0._");
        assert_eq!(leaf.exported_reply(&other), other);
    }

    #[test]
    fn imports_neither_denied_subjects_nor_the_local_jetstream_api() {
        let (leaf, _rx) = leaf(remote(), Some("dev1"));
        let hub = &leaf.remotes[0];
        assert!(leaf.may_import(hub, b"te.device.main"));
        assert!(leaf.may_import(hub, b"$JS.dev1.API.INFO"));
        assert!(!leaf.may_import(hub, b"secret.in.x"));
        assert!(!leaf.may_import(hub, b"$JS.API.INFO"));
    }

    #[test]
    fn with_a_list_of_imports_nothing_else_is_received_but_replies() {
        let nothing = RemoteConfig {
            imports: Some(vec![]),
            ..remote()
        };
        let (leaf, _rx) = leaf(nothing, Some("dev1"));
        let hub = &leaf.remotes[0];
        for subject in ["te.>", "te.*.*.*.*.cmd.restart.*", "c8y.>", "_INBOX.a.*"] {
            leaf.interest(&Bytes::from_static(subject.as_bytes()), None, 1);
        }
        let wanted = |leaf: &Leaf| {
            let mut wanted: Vec<_> = leaf
                .wanted_all(&leaf.remotes[0])
                .into_keys()
                .map(|(s, _)| String::from_utf8_lossy(&s).into_owned())
                .collect();
            wanted.sort();
            wanted
        };
        let always = ["$JS.ACK.dev1.>", "$JS.dev1.API.>", "_INBOX.a.*"];
        assert_eq!(wanted(&leaf), always);
        // Whatever the hub sends, as for a wider local subscription
        for subject in ["te.device.main...cmd.restart.1", "c8y.s.us", "$JS.API.INFO"] {
            assert!(!leaf.may_import(hub, subject.as_bytes()), "{subject}");
        }
        assert!(leaf.may_import(hub, b"_INBOX.a.1"));
        assert!(leaf.may_import(hub, b"$JS.dev1.API.INFO"));

        let some = RemoteConfig {
            imports: Some(vec!["te.device.main.>".into()]),
            ..remote()
        };
        let (leaf, _rx) = self::leaf(some, Some("dev1"));
        let hub = &leaf.remotes[0];
        for subject in [
            "te.*.*.*.*.cmd.restart.*",
            "te.device.child.>",
            "_INBOX.a.*",
        ] {
            leaf.interest(&Bytes::from_static(subject.as_bytes()), None, 1);
        }
        let mut expected = always.to_vec();
        expected.push("te.*.*.*.*.cmd.restart.*");
        assert_eq!(wanted(&leaf), expected);
        assert!(leaf.may_import(hub, b"te.device.main._._.cmd.restart.1"));
        assert!(!leaf.may_import(hub, b"te.device.child._._.cmd.restart.1"));
    }

    #[test]
    fn patterns_overlap_when_a_subject_matches_both() {
        for (a, b) in [
            ("a.*.c", "a.b.>"),
            (">", "a"),
            ("a.b", "a.b"),
            ("*.b", "a.*"),
        ] {
            assert!(overlap(a.as_bytes(), b.as_bytes()), "{a} {b}");
            assert!(overlap(b.as_bytes(), a.as_bytes()), "{b} {a}");
        }
        for (a, b) in [
            ("a", "a.>"),
            ("a.b", "a.c"),
            ("a.*", "a.b.c"),
            ("te.>", "tx.>"),
        ] {
            assert!(!overlap(a.as_bytes(), b.as_bytes()), "{a} {b}");
            assert!(!overlap(b.as_bytes(), a.as_bytes()), "{b} {a}");
        }
    }

    #[test]
    fn checks_whether_a_subscription_lies_within_a_pattern() {
        assert!(is_subset(b"a.b", b"a.b"));
        assert!(is_subset(b"a.b", b"a.*"));
        assert!(is_subset(b"a.b.c", b"a.>"));
        assert!(is_subset(b"a.*", b"a.*"));
        assert!(is_subset(b"a.>", b"a.>"));
        assert!(is_subset(b"a.*.c", b"a.>"));
        assert!(!is_subset(b"a.*", b"a.b"));
        assert!(!is_subset(b"a.>", b"a.*"));
        assert!(!is_subset(b"a", b"a.>"));
        assert!(!is_subset(b"a.b", b"a.c"));
        assert!(!is_subset(b"a.b.c", b"a.*"));
    }
}
