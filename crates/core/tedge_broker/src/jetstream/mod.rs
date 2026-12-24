//! JetStream: persistent streams, consumers and the `$JS.API` request API
//!
//! All streams and consumers are owned by one engine thread. Connections
//! hand it the messages it cares about (API requests, acks and publishes to
//! stream subjects) through a bounded channel, and it sends replies and
//! deliveries back through the [`Router`]. Owning everything on one thread
//! keeps the stores free of locks, and lets the engine commit in groups: it
//! handles every queued message, syncs once, and only then sends the
//! publish acks.
//!
//! Supported: streams with limits, work-queue retention, dedupe and expected
//! sequence headers; durable and ephemeral pull and push consumers with all
//! deliver policies, explicit/all/none acks, redelivery after `ack_wait`;
//! message get and direct get, which is enough for key/value buckets.
//! Not supported: mirrors, sources, rollups, interest retention, flow control,
//! object store, clustering.

pub(crate) mod api;
mod consumer;
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzzing;
mod stream;

use crate::config::JetStreamConfig;
use crate::protocol::Message;
use crate::store::SyncWork;
use crate::sublist::Sublist;
use api::header_lines;
use api::rfc3339;
use api::status_headers;
use api::ApiError;
use api::CreateConsumerRequest;
use api::MsgGetRequest;
use api::PagedRequest;
use api::PauseRequest;
use api::PullRequest;
use api::PurgeRequest;
use api::StreamConfig;
use api::StreamInfoRequest;
use base64::prelude::BASE64_STANDARD;
use base64::Engine as _;
use bytes::Bytes;
use camino::Utf8PathBuf;
use serde::de::DeserializeOwned;
use serde_json::json;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;
use std::time::Instant;
use stream::Stream;
use tracing::error;
use tracing::info;
use tracing::warn;

const API_PREFIX: &[u8] = b"$JS.API.";
const ACK_PREFIX: &[u8] = b"$JS.ACK.";
/// Push consumer subscribers answer flow control requests here
const FC_PREFIX: &[u8] = b"$JS.FC.";
/// Requests queued for the engine before further ones are dropped and their
/// publishers get no reply
///
/// The bound is kept with a counter rather than `sync_channel`, which
/// allocates every slot up front (8 MiB for this bound).
const QUEUE: usize = 65_536;
/// Most requests handled before syncing and sending acks
const MAX_BATCH: usize = 1024;
const TICK: Duration = Duration::from_millis(100);
const PAGE: usize = 256;
/// Deleted sequences `STREAM.INFO` lists at most, to bound the size of its answer
const MAX_DELETED_DETAILS: usize = 100_000;

/// Subjects per page of `STREAM.INFO` with `subjects_filter`
const SUBJECTS_PAGE: usize = 100_000;

/// How the engine reaches subscribers
pub(crate) trait Router: Send + Sync {
    /// Delivers `msg` to the subscribers of `to`; returns how many got it
    fn route(&self, to: &[u8], msg: Message) -> usize;

    fn has_interest(&self, subject: &[u8]) -> bool;
}

enum Request {
    Msg(Message),
    Shutdown,
}

type StreamSubjects = Arc<RwLock<Sublist<String>>>;

/// What connections use to talk to the engine
pub(crate) struct JetStream {
    tx: mpsc::Sender<Request>,
    queued: Arc<AtomicUsize>,
    subjects: StreamSubjects,
}

impl JetStream {
    /// Opens the streams in the store directory and starts the engine thread
    pub fn start(
        config: JetStreamConfig,
        router: Arc<dyn Router>,
    ) -> anyhow::Result<(JetStream, std::thread::JoinHandle<()>)> {
        let subjects: StreamSubjects = Arc::default();
        let mut engine = Engine::open(config, router, subjects.clone())?;
        let (tx, rx) = mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let counter = queued.clone();
        let thread = std::thread::Builder::new()
            .name("jetstream".into())
            .spawn(move || engine.run(rx, &counter))?;
        Ok((
            JetStream {
                tx,
                queued,
                subjects,
            },
            thread,
        ))
    }

    /// Whether the engine needs to see a message published on `subject`
    pub fn claims(&self, subject: &[u8]) -> bool {
        subject.starts_with(API_PREFIX)
            || subject.starts_with(ACK_PREFIX)
            || subject.starts_with(FC_PREFIX)
            || self.subjects.read().unwrap().has_match(subject)
    }

    /// Queues a message for the engine; returns `false` if it was dropped
    pub fn submit(&self, msg: Message) -> bool {
        if self.queued.fetch_add(1, Ordering::Relaxed) >= QUEUE {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            warn!(
                "JetStream is not keeping up; dropping a message on {:?}",
                msg.subject
            );
            return false;
        }
        if self.tx.send(Request::Msg(msg)).is_err() {
            warn!("JetStream engine has stopped; dropping a message");
            return false;
        }
        true
    }

    pub fn shutdown(&self) {
        if self.tx.send(Request::Shutdown).is_err() {
            warn!("JetStream engine already stopped");
        }
    }
}

struct Engine {
    dir: Utf8PathBuf,
    sync_interval: Option<Duration>,
    router: Arc<dyn Router>,
    subjects: StreamSubjects,
    /// Entries in `subjects`, kept to remove them again
    subject_entries: HashMap<String, Vec<(Bytes, Arc<String>)>>,
    streams: BTreeMap<String, Stream>,
    /// Replies held back until the publishes they acknowledge are written
    /// (and, with `sync_interval: always`, synced)
    deferred: Vec<(Bytes, Bytes)>,
    /// Runs interval syncs, so the engine never waits for the disk
    syncer: Option<mpsc::Sender<SyncWork>>,
    last_sync: Instant,
    last_tick: Instant,
    api_total: u64,
    api_errors: u64,
}

impl Engine {
    fn open(
        config: JetStreamConfig,
        router: Arc<dyn Router>,
        subjects: StreamSubjects,
    ) -> anyhow::Result<Self> {
        let dir = config.store_dir.join("jetstream");
        std::fs::create_dir_all(&dir)?;
        let mut engine = Engine {
            dir: dir.clone(),
            sync_interval: config.sync_interval,
            router,
            subjects,
            subject_entries: HashMap::new(),
            streams: BTreeMap::new(),
            deferred: Vec::new(),
            syncer: None,
            last_sync: Instant::now(),
            last_tick: Instant::now(),
            api_total: 0,
            api_errors: 0,
        };
        for entry in dir.read_dir_utf8()? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            match Stream::open(entry.path().to_owned()) {
                Ok(stream) => engine.add_stream(stream),
                Err(e) => error!("Cannot open stream {}: {}", entry.path(), e.description),
            }
        }
        if engine.sync_interval.is_some() {
            let (tx, rx) = mpsc::channel::<SyncWork>();
            std::thread::Builder::new()
                .name("jetstream-sync".into())
                .spawn(move || {
                    for work in rx {
                        if let Err(e) = work.run() {
                            error!("Failed to sync JetStream data: {e}");
                        }
                    }
                })?;
            engine.syncer = Some(tx);
        }
        info!(
            "JetStream enabled with {} stream(s) in {dir}",
            engine.streams.len()
        );
        Ok(engine)
    }

    fn add_stream(&mut self, stream: Stream) {
        self.index_subjects(&stream.name, &stream.config.subjects);
        self.streams.insert(stream.name.clone(), stream);
    }

    fn index_subjects(&mut self, name: &str, subjects: &[String]) {
        let mut index = self.subjects.write().unwrap();
        for (subject, entry) in self.subject_entries.remove(name).unwrap_or_default() {
            index.remove(&subject, &entry);
        }
        let shared = Arc::new(name.to_string());
        let entries: Vec<(Bytes, Arc<String>)> = subjects
            .iter()
            .map(|s| (Bytes::from(s.clone()), shared.clone()))
            .collect();
        for (subject, entry) in &entries {
            index.insert(subject, entry.clone());
        }
        if !entries.is_empty() {
            self.subject_entries.insert(name.to_string(), entries);
        }
    }

    fn run(&mut self, rx: mpsc::Receiver<Request>, queued: &AtomicUsize) {
        let mut running = true;
        while running {
            match rx.recv_timeout(TICK) {
                Ok(Request::Msg(msg)) => {
                    queued.fetch_sub(1, Ordering::Relaxed);
                    self.handle(msg)
                }
                Ok(Request::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    running = false
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            for _ in 0..MAX_BATCH {
                match rx.try_recv() {
                    Ok(Request::Msg(msg)) => {
                        queued.fetch_sub(1, Ordering::Relaxed);
                        self.handle(msg)
                    }
                    Ok(Request::Shutdown) => running = false,
                    Err(_) => break,
                }
            }
            self.commit();
            if self.last_tick.elapsed() >= TICK {
                self.last_tick = Instant::now();
                self.tick();
            }
        }
        for stream in self.streams.values_mut() {
            if let Err(e) = stream.flush() {
                error!("Failed to save stream {}: {}", stream.name, e.description);
            }
        }
        info!("JetStream stopped");
    }

    /// Syncs if every publish must be on disk before it is acknowledged,
    /// then sends the held-back acks
    fn commit(&mut self) {
        self.sync_sources();
        // Buffered appends are written once per batch; the acks go out after.
        for stream in self.streams.values_mut() {
            if let Err(e) = stream.store.flush() {
                error!("Failed to write stream {}: {e}", stream.name);
            }
        }
        if self.deferred.is_empty() {
            return;
        }
        if self.sync_interval.is_none() {
            self.sync_streams();
        }
        for (reply, body) in std::mem::take(&mut self.deferred) {
            self.send_bytes(&reply, body);
        }
    }

    /// Brings mirrors and sourcing streams up to date with their origins
    fn sync_sources(&mut self) {
        let mut work = Vec::new();
        for (name, stream) in &self.streams {
            for (i, source) in stream.sources.iter().enumerate() {
                match self.streams.get(&source.config.name) {
                    Some(origin) if stream.behind(i, origin) => work.push((name.clone(), i)),
                    Some(_) => {}
                    None if source.error.is_none() => work.push((name.clone(), i)),
                    None => {}
                }
            }
        }
        for (name, index) in work {
            // Taken out of the map, so that the origin can be borrowed too.
            let Some(mut stream) = self.streams.remove(&name) else {
                continue;
            };
            let origin_name = stream.sources[index].config.name.clone();
            match self.streams.get_mut(&origin_name) {
                Some(origin) => {
                    if let Err(e) = stream.take_from(index, origin, self.router.as_ref()) {
                        error!(
                            "Stream {name} cannot read from {origin_name}: {}",
                            e.description
                        );
                    }
                }
                None => stream.origin_missing(index),
            }
            self.streams.insert(name, stream);
        }
    }

    /// Whether `sources` lead back to `name`, through the mirrors and
    /// sources of other streams
    fn has_cycle(&self, name: &str, config: &StreamConfig) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut todo: Vec<&str> = config
            .mirror
            .iter()
            .chain(&config.sources)
            .map(|s| s.name.as_str())
            .collect();
        while let Some(next) = todo.pop() {
            if next == name {
                return true;
            }
            if !seen.insert(next) {
                continue;
            }
            if let Some(stream) = self.streams.get(next) {
                todo.extend(
                    stream
                        .config
                        .mirror
                        .iter()
                        .chain(&stream.config.sources)
                        .map(|s| s.name.as_str()),
                );
            }
        }
        false
    }

    /// Syncs every stream and waits for the disk
    fn sync_streams(&mut self) {
        for stream in self.streams.values_mut() {
            if stream.store.is_dirty() {
                if let Err(e) = stream.store.sync() {
                    error!("Failed to sync stream {}: {e}", stream.name);
                }
            }
        }
        self.last_sync = Instant::now();
    }

    /// Hands the pending syncs of every stream to the sync thread
    fn sync_in_background(&mut self) {
        let Some(syncer) = &self.syncer else {
            return;
        };
        for stream in self.streams.values_mut() {
            match stream.store.take_sync_work() {
                Ok(Some(work)) => {
                    if let Err(mpsc::SendError(work)) = syncer.send(work) {
                        error!("JetStream sync thread has stopped");
                        if let Err(e) = work.run() {
                            error!("Failed to sync stream {}: {e}", stream.name);
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => error!("Failed to sync stream {}: {e}", stream.name),
            }
        }
        self.last_sync = Instant::now();
    }

    fn tick(&mut self) {
        if self
            .sync_interval
            .is_some_and(|every| self.last_sync.elapsed() >= every)
        {
            self.sync_in_background();
        }
        let sync_on_demand = self.syncer.is_none();
        for stream in self.streams.values_mut() {
            if let Err(e) = stream.tick(self.router.as_ref(), sync_on_demand) {
                error!("Stream {}: {}", stream.name, e.description);
            }
        }
    }

    fn handle(&mut self, msg: Message) {
        if let Some(api) = msg.subject.strip_prefix(API_PREFIX) {
            let api = String::from_utf8_lossy(api).into_owned();
            self.api(&api, msg);
        } else if msg.subject.starts_with(ACK_PREFIX) {
            self.ack(msg);
        } else if msg.subject.starts_with(FC_PREFIX) {
            self.flow_control_reply(&msg.subject);
        } else {
            self.publish(msg);
        }
    }

    fn publish(&mut self, msg: Message) {
        let matched = self.subjects.read().unwrap().matches(&msg.subject);
        let Some(name) = matched.first() else {
            return;
        };
        let Some(stream) = self.streams.get_mut(name.as_str()) else {
            return;
        };
        let result = stream.publish(&msg, self.router.as_ref());
        let Some(reply) = msg.reply else {
            if let Err(e) = result {
                warn!(
                    "Rejected a publish to stream {}: {}",
                    stream.name, e.description
                );
            }
            return;
        };
        // Formatted by hand: this runs for every stored message.
        let body = match result {
            Ok(ack) => {
                let duplicate = if ack.duplicate {
                    ",\"duplicate\":true"
                } else {
                    ""
                };
                format!(
                    "{{\"stream\":{},\"seq\":{}{duplicate}}}",
                    stream.json_name, ack.seq
                )
                .into()
            }
            // nats-server answers a refused publish with the error, the
            // stream and sequence 0.
            Err(e) => format!(
                "{{\"error\":{},\"stream\":{},\"seq\":0}}",
                e.error_json(),
                stream.json_name
            )
            .into(),
        };
        self.deferred.push((reply, body));
    }

    /// `$JS.ACK.<stream>.<consumer>.<delivered>.<stream seq>.<consumer seq>.<time>.<pending>`
    fn ack(&mut self, msg: Message) {
        let subject = String::from_utf8_lossy(&msg.subject).into_owned();
        let tokens: Vec<&str> = subject.split('.').collect();
        // The longer form adds a domain and account hash before the stream name.
        let offset = match tokens.len() {
            9 => 2,
            n if n >= 12 => 4,
            _ => return,
        };
        let (Some(stream), Some(consumer), Some(seq)) = (
            tokens.get(offset),
            tokens.get(offset + 1),
            tokens.get(offset + 3).and_then(|s| s.parse::<u64>().ok()),
        ) else {
            return;
        };
        let Some(s) = self.streams.get_mut(*stream) else {
            return;
        };
        let confirm = msg.reply.is_some();
        if let Err(e) = s.ack(consumer, seq, &msg.payload, confirm, self.router.as_ref()) {
            warn!(
                "Failed to handle an ack for {stream}/{consumer}: {}",
                e.description
            );
            return;
        }
        if let Some(reply) = msg.reply {
            self.router.route(
                &reply,
                Message {
                    subject: reply.clone(),
                    reply: None,
                    headers: None,
                    payload: Bytes::new(),
                },
            );
        }
    }

    /// `$JS.FC.<stream>.<consumer>.<n>`
    fn flow_control_reply(&mut self, subject: &[u8]) {
        let text = String::from_utf8_lossy(subject);
        let tokens: Vec<&str> = text.split('.').collect();
        let [_, _, stream, consumer, _] = tokens.as_slice() else {
            return;
        };
        let router = self.router.clone();
        let Some(s) = self.streams.get_mut(*stream) else {
            return;
        };
        if let Some(c) = s.consumers.get_mut(*consumer) {
            c.flow_control_reply(subject);
        }
        if let Err(e) = s.pump_consumer(consumer, router.as_ref()) {
            error!("Consumer {stream}/{consumer}: {}", e.description);
        }
    }

    fn api(&mut self, api: &str, msg: Message) {
        self.api_total += 1;
        let Some(reply) = msg.reply.clone() else {
            return;
        };
        let tokens: Vec<&str> = api.split('.').collect();
        let (kind, result) = match tokens.as_slice() {
            ["INFO"] => ("account_info_response", Ok(self.account_info())),
            ["STREAM", "CREATE", name] => (
                "stream_create_response",
                self.create_stream(name, &msg.payload),
            ),
            ["STREAM", "UPDATE", name] => (
                "stream_update_response",
                self.update_stream(name, &msg.payload),
            ),
            ["STREAM", "INFO", name] => {
                ("stream_info_response", self.stream_info(name, &msg.payload))
            }
            ["STREAM", "DELETE", name] => ("stream_delete_response", self.delete_stream(name)),
            ["STREAM", "PURGE", name] => (
                "stream_purge_response",
                self.purge_stream(name, &msg.payload),
            ),
            ["STREAM", "NAMES"] => ("stream_names_response", self.stream_names(&msg.payload)),
            ["STREAM", "LIST"] => ("stream_list_response", self.stream_list(&msg.payload)),
            ["STREAM", "MSG", "GET", name] => {
                ("stream_msg_get_response", self.msg_get(name, &msg.payload))
            }
            ["STREAM", "MSG", "DELETE", name] => (
                "stream_msg_delete_response",
                self.msg_delete(name, &msg.payload),
            ),
            ["DIRECT", "GET", name, subject @ ..] => {
                self.direct_get(name, &subject.join("."), &msg.payload, &reply);
                return;
            }
            ["CONSUMER", "CREATE", stream, rest @ ..] => (
                "consumer_create_response",
                self.create_consumer(stream, rest.first().copied(), &msg.payload),
            ),
            ["CONSUMER", "DURABLE", "CREATE", stream, name] => (
                "consumer_create_response",
                self.create_consumer(stream, Some(name), &msg.payload),
            ),
            ["CONSUMER", "INFO", stream, name] => {
                ("consumer_info_response", self.consumer_info(stream, name))
            }
            ["CONSUMER", "DELETE", stream, name] => (
                "consumer_delete_response",
                self.delete_consumer(stream, name),
            ),
            ["CONSUMER", "NAMES", stream] => {
                ("consumer_names_response", self.consumer_names(stream))
            }
            ["CONSUMER", "LIST", stream] => ("consumer_list_response", self.consumer_list(stream)),
            ["CONSUMER", "PAUSE", stream, name] => (
                "consumer_pause_response",
                self.pause_consumer(stream, name, &msg.payload),
            ),
            ["CONSUMER", "MSG", "NEXT", stream, name] => {
                self.pull(stream, name, &msg.payload, reply);
                return;
            }
            _ => (
                "error_response",
                Err(ApiError::bad_request(format!("unknown API {api}"))),
            ),
        };
        let body = match result {
            Ok(mut body) => {
                body["type"] = json!(format!("io.nats.jetstream.api.v1.{kind}"));
                body
            }
            Err(e) => {
                self.api_errors += 1;
                e.to_json(kind)
            }
        };
        self.send_json(&reply, &body);
    }

    fn send_json(&self, reply: &Bytes, body: &Value) {
        self.send_bytes(reply, serde_json::to_vec(body).unwrap_or_default().into());
    }

    fn send_bytes(&self, reply: &Bytes, payload: Bytes) {
        self.router.route(
            reply,
            Message {
                subject: reply.clone(),
                reply: None,
                headers: None,
                payload,
            },
        );
    }

    fn stream(&mut self, name: &str) -> Result<&mut Stream, ApiError> {
        self.streams
            .get_mut(name)
            .ok_or_else(ApiError::stream_not_found)
    }

    fn account_info(&self) -> Value {
        let storage: u64 = self.streams.values().map(|s| s.store.state().bytes).sum();
        let consumers: usize = self.streams.values().map(|s| s.consumers.len()).sum();
        json!({
            "memory": 0,
            "storage": storage,
            "reserved_memory": 0,
            "reserved_storage": 0,
            "streams": self.streams.len(),
            "consumers": consumers,
            "limits": {
                "max_memory": 0,
                "max_storage": -1,
                "max_streams": -1,
                "max_consumers": -1,
                "max_ack_pending": -1,
                "memory_max_stream_bytes": -1,
                "storage_max_stream_bytes": -1,
                "max_bytes_required": false,
            },
            "api": {"level": 1, "total": self.api_total, "errors": self.api_errors},
        })
    }

    fn create_stream(&mut self, name: &str, payload: &[u8]) -> Result<Value, ApiError> {
        let mut config: StreamConfig = parse(payload)?;
        if config.name != name {
            return Err(ApiError::new(
                400,
                10056,
                "stream name in subject does not match request",
            ));
        }
        if !valid_name(name) {
            return Err(ApiError::new(400, 10057, "invalid stream name"));
        }
        config.normalize();
        config.check_storage()?;
        config.validate(None)?;
        if self.has_cycle(name, &config) {
            return Err(ApiError::detected_cycle());
        }
        if let Some(existing) = self.streams.get_mut(name) {
            let same =
                serde_json::to_value(&existing.config).ok() == serde_json::to_value(&config).ok();
            return if same {
                existing.info()
            } else {
                Err(ApiError::new(
                    400,
                    10058,
                    "stream name already in use with a different configuration",
                ))
            };
        }
        self.check_overlap(name, &config.subjects)?;
        let stream = Stream::create(self.dir.join(name), config)?;
        self.add_stream(stream);
        // A new mirror or source catches up before its info is sent.
        self.sync_sources();
        self.stream(name)?.info()
    }

    fn update_stream(&mut self, name: &str, payload: &[u8]) -> Result<Value, ApiError> {
        let mut config: StreamConfig = parse(payload)?;
        if config.name != name {
            return Err(ApiError::new(
                400,
                10056,
                "stream name in subject does not match request",
            ));
        }
        config.normalize();
        config.check_storage()?;
        config.validate(Some(&self.stream(name)?.config))?;
        config.apply_seal();
        if self.has_cycle(name, &config) {
            return Err(ApiError::detected_cycle());
        }
        self.check_overlap(name, &config.subjects)?;
        let subjects = config.subjects.clone();
        self.stream(name)?.update(config)?;
        self.index_subjects(name, &subjects);
        self.stream(name)?.info()
    }

    /// Two streams may not store the same subject
    fn check_overlap(&self, name: &str, subjects: &[String]) -> Result<(), ApiError> {
        for (other, stream) in &self.streams {
            if other == name {
                continue;
            }
            for a in subjects {
                for b in &stream.config.subjects {
                    if api::subject_matches(a.as_bytes(), b.as_bytes())
                        || api::subject_matches(b.as_bytes(), a.as_bytes())
                    {
                        return Err(ApiError::new(
                            400,
                            10065,
                            "subjects overlap with an existing stream",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn stream_info(&mut self, name: &str, payload: &[u8]) -> Result<Value, ApiError> {
        let request: StreamInfoRequest = parse_or_default(payload)?;
        let stream = self.stream(name)?;
        let mut info = stream.info()?;
        if request.deleted_details {
            let deleted = stream.store.deleted_seqs(MAX_DELETED_DETAILS);
            if !deleted.is_empty() {
                info["state"]["deleted"] = json!(deleted);
            }
        }
        if let Some(filter) = request.subjects_filter.filter(|f| !f.is_empty()) {
            // Messages per subject, paged as nats-server pages them.
            let counts = stream.subject_counts(filter.as_bytes())?;
            let total = counts.len();
            let page: serde_json::Map<String, Value> = counts
                .into_iter()
                .skip(request.offset)
                .take(SUBJECTS_PAGE)
                .map(|(subject, n)| (subject, json!(n)))
                .collect();
            if !page.is_empty() {
                info["state"]["subjects"] = Value::Object(page);
            }
            info["total"] = json!(total);
            info["offset"] = json!(request.offset);
            info["limit"] = json!(SUBJECTS_PAGE);
        }
        Ok(info)
    }

    fn delete_stream(&mut self, name: &str) -> Result<Value, ApiError> {
        let stream = self
            .streams
            .remove(name)
            .ok_or_else(ApiError::stream_not_found)?;
        self.index_subjects(name, &[]);
        stream.delete()?;
        Ok(json!({"success": true}))
    }

    fn purge_stream(&mut self, name: &str, payload: &[u8]) -> Result<Value, ApiError> {
        let request: PurgeRequest = parse_or_default(payload)?;
        let purged = self.stream(name)?.purge(&request)?;
        Ok(json!({"success": true, "purged": purged}))
    }

    fn stream_names(&self, payload: &[u8]) -> Result<Value, ApiError> {
        let request: PagedRequest = parse_or_default(payload)?;
        let matching: Vec<&String> = self
            .streams
            .values()
            .filter(|stream| match &request.subject {
                Some(subject) => stream
                    .config
                    .subjects
                    .iter()
                    .any(|s| api::subjects_overlap(s.as_bytes(), subject.as_bytes())),
                None => true,
            })
            .map(|stream| &stream.name)
            .collect();
        let total = matching.len();
        let names: Vec<&String> = matching
            .into_iter()
            .skip(request.offset)
            .take(PAGE)
            .collect();
        Ok(json!({"total": total, "offset": request.offset, "limit": PAGE, "streams": names}))
    }

    fn stream_list(&mut self, payload: &[u8]) -> Result<Value, ApiError> {
        let request: PagedRequest = parse_or_default(payload)?;
        let matching: Vec<&mut Stream> = self
            .streams
            .values_mut()
            .filter(|stream| match &request.subject {
                Some(subject) => stream
                    .config
                    .subjects
                    .iter()
                    .any(|s| api::subjects_overlap(s.as_bytes(), subject.as_bytes())),
                None => true,
            })
            .collect();
        let total = matching.len();
        let mut infos = Vec::new();
        for stream in matching.into_iter().skip(request.offset).take(PAGE) {
            infos.push(stream.info()?);
        }
        Ok(json!({"total": total, "offset": request.offset, "limit": PAGE, "streams": infos}))
    }

    /// The one message a `STREAM.MSG.GET` or a single `DIRECT.GET` asks
    /// for: by sequence (or time), the next on a subject, or the last on one
    fn find_message(
        &mut self,
        name: &str,
        request: &MsgGetRequest,
    ) -> Result<crate::store::StoredMessage, ApiError> {
        let stream = self.stream(name)?;
        let seq = match request.start_time {
            Some(time) => stream.seq_at_time(time)?,
            None => request.seq,
        };
        let found = match (&request.next_by_subj, &request.last_by_subj) {
            (Some(filter), _) => stream.next_for_subject(seq.max(1), filter.as_bytes())?,
            (None, _) if seq > 0 => stream.store.get(seq)?,
            (None, Some(subject)) => stream.last_matching(subject.as_bytes())?,
            (None, None) => None,
        };
        found.ok_or_else(ApiError::message_not_found)
    }

    fn msg_get(&mut self, name: &str, payload: &[u8]) -> Result<Value, ApiError> {
        let request: MsgGetRequest = parse(payload)?;
        self.stream(name)?;
        if request.msg_get_conflict() {
            return Err(ApiError::new(400, 10003, "bad request"));
        }
        let msg = self.find_message(name, &request)?;
        let mut message = json!({
            "subject": String::from_utf8_lossy(&msg.subject),
            "seq": msg.seq,
            "time": rfc3339(msg.timestamp),
        });
        if !msg.payload.is_empty() {
            message["data"] = json!(BASE64_STANDARD.encode(&msg.payload));
        }
        if let (Some(h), false) = (&msg.headers, request.no_hdr) {
            message["hdrs"] = json!(BASE64_STANDARD.encode(h));
        }
        Ok(json!({"message": message}))
    }

    fn msg_delete(&mut self, name: &str, payload: &[u8]) -> Result<Value, ApiError> {
        let request: MsgGetRequest = parse_or_default(payload)?;
        if request.seq == 0 {
            return Err(ApiError::new(400, 10003, "bad request"));
        }
        let stream = self.stream(name)?;
        if stream.delete_message(request.seq)? {
            return Ok(json!({"success": true}));
        }
        if request.seq > stream.store.state().last_seq {
            Err(ApiError::new(500, 10057, "stream store EOF"))
        } else {
            Err(ApiError::new(
                400,
                10043,
                format!("sequence {} not found", request.seq),
            ))
        }
    }

    /// Direct get answers with the message itself, its metadata in headers;
    /// a batch or `multi_last` request gets several, then `204 EOB`
    fn direct_get(&mut self, name: &str, last_by_subject: &str, payload: &[u8], reply: &Bytes) {
        let allowed = self
            .streams
            .get(name)
            .is_some_and(|s| s.config.allow_direct || s.config.mirror_direct);
        if !allowed {
            // nats-server has no responder for such a stream.
            return self.status_reply(reply, "503");
        }
        let empty = payload.iter().all(u8::is_ascii_whitespace);
        let request = if !last_by_subject.is_empty() {
            let request = if empty {
                MsgGetRequest::default()
            } else {
                match serde_json::from_slice::<MsgGetRequest>(payload) {
                    Ok(r) => r,
                    Err(_) => return self.status_reply(reply, "408 Malformed Request"),
                }
            };
            // The subject says what to get; the body may only add `no_hdr`.
            if !request.is_empty()
                || request.batch != 0
                || request.up_to_seq != 0
                || request.up_to_time.is_some()
            {
                return self.status_reply(reply, "408 Bad Request");
            }
            MsgGetRequest {
                last_by_subj: Some(last_by_subject.to_string()),
                ..request
            }
        } else if empty {
            return self.status_reply(reply, "408 Empty Request");
        } else {
            match serde_json::from_slice::<MsgGetRequest>(payload) {
                Ok(r) if r.is_empty() => return self.status_reply(reply, "408 Empty Request"),
                Ok(r) if r.direct_conflict() => return self.status_reply(reply, "408 Bad Request"),
                Ok(r) => r,
                Err(_) => return self.status_reply(reply, "408 Malformed Request"),
            }
        };
        let result = if request.multi_last.is_empty() {
            self.direct_messages(name, &request, reply)
        } else {
            self.direct_multi_last(name, &request, reply)
        };
        if let Err(e) = result {
            error!("Direct get from {name}: {}", e.description);
            self.status_reply(reply, &format!("500 {}", e.description));
        }
    }

    /// Direct get of one message, or of a batch from a sequence or time,
    /// on any subject or the subjects matching `next_by_subj`
    ///
    /// Messages are sent as they are read, so memory use does not grow with
    /// the batch; `max_bytes` (64 MiB by default, as nats-server's
    /// `max_pending`) ends the batch early.
    fn direct_messages(
        &mut self,
        name: &str,
        request: &MsgGetRequest,
        reply: &Bytes,
    ) -> Result<(), ApiError> {
        let stream = self.stream(name)?;
        let mut seq = match request.start_time {
            Some(time) => stream.seq_at_time(time)?,
            None => request.seq,
        };
        let filter = request
            .next_by_subj
            .as_deref()
            .filter(|f| *f != ">")
            .map(str::as_bytes);
        let is_batch = request.batch != 0;
        let batch = if is_batch { request.batch } else { 1 };
        let mut pending = if is_batch {
            stream.count_pending(seq, filter)?
        } else {
            0
        };
        let max_bytes = direct_max_bytes(request.max_bytes);
        let mut sent_bytes = 0;
        let mut last = 0;
        let mut i = 0;
        while i < batch {
            let stream = self.stream(name)?;
            let found = if request.next_by_subj.is_some() {
                stream.next_for_subject(seq.max(1), filter.unwrap_or(b">"))?
            } else if seq > 0 {
                if i == 0 && !is_batch {
                    stream.store.get(seq)?
                } else {
                    stream.store.next_from(seq)?
                }
            } else {
                match &request.last_by_subj {
                    Some(subject) => stream.last_matching(subject.as_bytes())?,
                    None => None,
                }
            };
            let Some(msg) = found else {
                if i > 0 {
                    break;
                }
                self.status_reply(reply, "404 Message Not Found");
                return Ok(());
            };
            seq = msg.seq + 1;
            let extra = if is_batch {
                pending = pending.saturating_sub(1);
                vec![
                    ("Nats-Num-Pending", pending.to_string()),
                    ("Nats-Last-Sequence", last.to_string()),
                ]
            } else {
                vec![]
            };
            self.send_direct(reply, name, &msg, &extra, request.no_hdr);
            last = msg.seq;
            sent_bytes += direct_size(&msg);
            if sent_bytes >= max_bytes {
                break;
            }
            i += 1;
        }
        if is_batch {
            self.status_reply_with(
                reply,
                "204 EOB",
                &[
                    ("Nats-Num-Pending", pending.to_string()),
                    ("Nats-Last-Sequence", last.to_string()),
                ],
            );
        }
        Ok(())
    }

    /// Direct get of the newest message on each subject matching
    /// `multi_last`, in sequence order
    ///
    /// Like nats-server, it answers `413 Too Many Results` when more than
    /// [`MULTI_LAST_LIMIT`] subjects match, which also bounds the memory it
    /// takes.
    fn direct_multi_last(
        &mut self,
        name: &str,
        request: &MsgGetRequest,
        reply: &Bytes,
    ) -> Result<(), ApiError> {
        let stream = self.stream(name)?;
        let state = stream.store.state();
        let mut up_to = request.up_to_seq;
        if let Some(time) = request.up_to_time {
            up_to = stream.seq_at_time(time)?;
            if up_to <= state.first_seq {
                self.status_reply(reply, "404 No Results");
                return Ok(());
            }
            up_to -= 1;
        }
        if up_to == 0 {
            up_to = state.last_seq;
        }
        let Some(seqs) = stream.last_seqs(&request.multi_last, up_to, MULTI_LAST_LIMIT)? else {
            self.status_reply(reply, "413 Too Many Results");
            return Ok(());
        };
        if seqs.is_empty() {
            self.status_reply(reply, "404 No Results");
            return Ok(());
        }
        let max_bytes = direct_max_bytes(request.max_bytes);
        let mut pending = seqs.len() as u64;
        let (mut last, mut sent, mut sent_bytes) = (0, 0, 0);
        for seq in seqs {
            pending -= 1;
            if seq < request.seq {
                continue;
            }
            let Some(msg) = self.stream(name)?.store.get(seq)? else {
                self.status_reply(reply, "404 Message Not Found");
                return Ok(());
            };
            self.send_direct(
                reply,
                name,
                &msg,
                &[
                    ("Nats-Num-Pending", pending.to_string()),
                    ("Nats-Last-Sequence", last.to_string()),
                ],
                false,
            );
            last = seq;
            sent_bytes += direct_size(&msg);
            if sent_bytes >= max_bytes {
                break;
            }
            sent += 1;
            if request.batch > 0 && sent >= request.batch {
                break;
            }
        }
        self.status_reply_with(
            reply,
            "204 EOB",
            &[
                ("Nats-Num-Pending", pending.to_string()),
                ("Nats-Last-Sequence", last.to_string()),
                ("Nats-UpTo-Sequence", up_to.to_string()),
            ],
        );
        Ok(())
    }

    fn send_direct(
        &self,
        reply: &Bytes,
        stream: &str,
        msg: &crate::store::StoredMessage,
        extra: &[(&str, String)],
        no_headers: bool,
    ) {
        if no_headers {
            self.router.route(
                reply,
                Message {
                    subject: reply.clone(),
                    reply: None,
                    headers: None,
                    payload: msg.payload.clone(),
                },
            );
            return;
        }
        let mut h = format!(
            "NATS/1.0\r\nNats-Stream: {stream}\r\nNats-Subject: {}\r\nNats-Sequence: {}\r\nNats-Time-Stamp: {}\r\n",
            String::from_utf8_lossy(&msg.subject),
            msg.seq,
            rfc3339(msg.timestamp),
        );
        for (key, value) in extra {
            h.push_str(&format!("{key}: {value}\r\n"));
        }
        let mut h = h.into_bytes();
        if let Some(orig) = &msg.headers {
            h.extend_from_slice(header_lines(orig));
        }
        h.extend_from_slice(b"\r\n");
        self.router.route(
            reply,
            Message {
                subject: reply.clone(),
                reply: None,
                headers: Some(Bytes::from(h)),
                payload: msg.payload.clone(),
            },
        );
    }

    fn create_consumer(
        &mut self,
        stream: &str,
        name: Option<&str>,
        payload: &[u8],
    ) -> Result<Value, ApiError> {
        let request: CreateConsumerRequest = parse(payload)?;
        let mut config = request.config;
        if let Some(name) = name {
            if config.durable_name.is_none() && config.name.is_none() {
                config.name = Some(name.to_string());
            }
        }
        config.normalize();
        config.validate()?;
        if config.name.is_none() {
            config.name = Some(format!("{:016x}", fastrand::u64(..)));
        }
        let consumer_name = config.name.clone().unwrap_or_default();
        if !valid_name(&consumer_name) {
            return Err(ApiError::new(400, 10103, "invalid consumer name"));
        }
        let s = self.stream(stream)?;
        let exists = s.consumers.contains_key(&consumer_name);
        match request.action.as_str() {
            "create" if exists => return Err(ApiError::new(400, 10148, "consumer already exists")),
            "update" if !exists => {
                return Err(ApiError::new(404, 10149, "consumer does not exist"))
            }
            _ => {}
        }
        let router = self.router.clone();
        let s = self.stream(stream)?;
        s.add_consumer(config)?;
        s.pump_consumer(&consumer_name, router.as_ref())?;
        let Some(c) = s.consumers.get(&consumer_name) else {
            return Err(ApiError::consumer_not_found());
        };
        Ok(c.info(&s.name, &s.store))
    }

    fn consumer_info(&mut self, stream: &str, name: &str) -> Result<Value, ApiError> {
        let s = self.stream(stream)?;
        let c = s
            .consumers
            .get(name)
            .ok_or_else(ApiError::consumer_not_found)?;
        Ok(c.info(&s.name, &s.store))
    }

    fn delete_consumer(&mut self, stream: &str, name: &str) -> Result<Value, ApiError> {
        let router = self.router.clone();
        if self
            .stream(stream)?
            .delete_consumer(name, router.as_ref())?
        {
            Ok(json!({"success": true}))
        } else {
            Err(ApiError::consumer_not_found())
        }
    }

    fn pause_consumer(
        &mut self,
        stream: &str,
        name: &str,
        payload: &[u8],
    ) -> Result<Value, ApiError> {
        let request: PauseRequest = parse_or_default(payload)?;
        let until = match request.pause_until {
            Some(t) if api::parse_rfc3339(&t).is_some() => Some(t),
            // The zero time, or none, resumes.
            _ => None,
        };
        let router = self.router.clone();
        let s = self.stream(stream)?;
        let dir = s.consumer_dir();
        let c = s
            .consumers
            .get_mut(name)
            .ok_or_else(ApiError::consumer_not_found)?;
        let reply = c.pause(until);
        c.save(&dir)?;
        s.pump_consumer(name, router.as_ref())?;
        Ok(reply)
    }

    fn consumer_names(&mut self, stream: &str) -> Result<Value, ApiError> {
        let s = self.stream(stream)?;
        let names: Vec<&String> = s.consumers.keys().collect();
        Ok(json!({"total": names.len(), "offset": 0, "limit": names.len(), "consumers": names}))
    }

    fn consumer_list(&mut self, stream: &str) -> Result<Value, ApiError> {
        let s = self.stream(stream)?;
        let infos: Vec<Value> = s
            .consumers
            .values()
            .map(|c| c.info(&s.name, &s.store))
            .collect();
        Ok(json!({"total": infos.len(), "offset": 0, "limit": infos.len(), "consumers": infos}))
    }

    fn pull(&mut self, stream: &str, name: &str, payload: &[u8], reply: Bytes) {
        let request: PullRequest = if payload.iter().all(u8::is_ascii_whitespace) {
            PullRequest {
                batch: 1,
                ..PullRequest::default()
            }
        } else {
            match parse(payload) {
                Ok(r) => r,
                Err(e) => return self.status_reply(&reply, &format!("400 {}", e.description)),
            }
        };
        let router = self.router.clone();
        let Some(s) = self.streams.get_mut(stream) else {
            return self.status_reply(&reply, "404 Stream Not Found");
        };
        let Some(c) = s.consumers.get_mut(name) else {
            return self.status_reply(&reply, "404 Consumer Not Found");
        };
        c.add_pull(reply, request, router.as_ref());
        if let Err(e) = s.pump_consumer(name, router.as_ref()) {
            error!("Consumer {stream}/{name}: {}", e.description);
        }
    }

    fn status_reply(&self, reply: &Bytes, status: &str) {
        self.status_reply_with(reply, status, &[]);
    }

    fn status_reply_with(&self, reply: &Bytes, status: &str, extra: &[(&str, String)]) {
        self.router.route(
            reply,
            Message {
                subject: reply.clone(),
                reply: None,
                headers: Some(status_headers(status, extra)),
                payload: Bytes::new(),
            },
        );
    }
}

/// Most subjects a `multi_last` direct get answers, as nats-server
const MULTI_LAST_LIMIT: usize = 1024;

/// What a direct get batch sends before it stops, unless the request says:
/// nats-server's default `max_pending`
const DIRECT_MAX_BYTES: i64 = 64 * 1024 * 1024;

fn direct_max_bytes(requested: i64) -> i64 {
    if requested == 0 {
        DIRECT_MAX_BYTES
    } else {
        requested
    }
}

/// The size a direct get batch counts against `max_bytes`, as nats-server
fn direct_size(msg: &crate::store::StoredMessage) -> i64 {
    let headers = msg.headers.as_ref().map_or(0, Bytes::len);
    (msg.subject.len() + headers + msg.payload.len()) as i64
}

fn parse<T: DeserializeOwned>(payload: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(payload).map_err(ApiError::bad_request)
}

fn parse_or_default<T: DeserializeOwned + Default>(payload: &[u8]) -> Result<T, ApiError> {
    if payload.iter().all(u8::is_ascii_whitespace) {
        Ok(T::default())
    } else {
        parse(payload)
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.chars().any(|c| {
            matches!(c, '.' | '*' | '>' | '/' | '\\') || c.is_whitespace() || c.is_control()
        })
}

#[cfg(test)]
mod tests;
