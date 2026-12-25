//! One stream: its configuration, its message store and its consumers
//!
//! On disk a stream is a directory holding `config.json`, the message store
//! in `msgs/`, and one file per durable consumer in `consumers/`.

use super::api::header;
use super::api::nanos;
use super::api::rfc3339;
use super::api::subject_is_subset;
use super::api::subject_matches;
use super::api::AckKind;
use super::api::ApiError;
use super::api::ConsumerConfig;
use super::api::PurgeRequest;
use super::api::SourceConfig;
use super::api::SubjectMapping;
use super::consumer::saved_path;
use super::consumer::Consumer;
use super::consumer::SavedConsumer;
use super::error_log::ErrorLog;
use super::subjects::SubjectIndex;
use super::Router;
use crate::protocol::Message;
use crate::store::now_nanos;
use crate::store::StoreConfig;
use crate::store::StoredMessage;
use crate::store::StreamStore;
use crate::store::SyncPolicy;
use bytes::Bytes;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tracing::error;
use tracing::info;
use tracing::warn;

use super::api::StreamConfig;

#[derive(Serialize, Deserialize)]
struct SavedStream {
    config: StreamConfig,
    created: i64,
}

pub(super) struct Stream {
    pub name: String,
    /// `name` as a JSON string, for hand-formatted publish acks
    pub json_name: String,
    /// `name` again, for the replies held back
    pub shared_name: Arc<str>,
    pub config: StreamConfig,
    created: i64,
    dir: Utf8PathBuf,
    pub store: StreamStore,
    subjects: SubjectIndex,
    dedupe: HashMap<String, u64>,
    dedupe_order: VecDeque<(Instant, String)>,
    /// `Nats-Msg-Id` of the last message, for `Nats-Expected-Last-Msg-Id`
    last_msg_id: Option<String>,
    pub consumers: BTreeMap<String, Consumer>,
    /// The mirror (alone) or the sources this stream takes messages from
    pub sources: Vec<Source>,
    /// Source positions changed since they were last saved or set aside
    sources_dirty: bool,
    /// Source positions set aside until the messages they cover are on
    /// disk, with the store's sync mark for those messages
    sources_unsynced: Option<(u64, BTreeMap<String, SavedSource>)>,
    pub errors: StreamErrors,
}

/// What of a stream fails at the moment
#[derive(Default)]
pub(super) struct StreamErrors {
    pub write: ErrorLog,
    pub sync: ErrorLog,
    pub confirm: ErrorLog,
    /// Publishes that no reply told about
    pub refused: ErrorLog,
    expire: ErrorLog,
    pub save: ErrorLog,
}

/// What a client that asked for a reply to its ack waits for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Confirm {
    /// The ack is on disk
    Saved,
    /// Nothing
    Now,
}

/// Messages taken from one origin per call, so the engine stays responsive
const SOURCE_BATCH: usize = 1024;
/// Gaps in a mirror up to this long are filled with one record per
/// sequence; longer ones start a new segment
const SMALL_GAP: u64 = 64;

/// Where a mirror or a source has got to in its origin stream
pub(super) struct Source {
    pub config: SourceConfig,
    key: String,
    mappings: Vec<SubjectMapping>,
    /// Last origin sequence handled, 0 before the first
    seq: u64,
    /// Identity of the origin stream, to notice that it was recreated
    ident: Option<String>,
    last_active: Option<Instant>,
    lag: u64,
    pub error: Option<ApiError>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct SavedSource {
    seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ident: Option<String>,
}

impl Source {
    fn new(config: &SourceConfig, saved: Option<&SavedSource>) -> Result<Self, ApiError> {
        Ok(Source {
            key: config.key(),
            mappings: config.mappings()?,
            config: config.clone(),
            seq: saved.map_or(0, |s| s.seq),
            ident: saved.and_then(|s| s.ident.clone()),
            last_active: None,
            lag: 0,
            error: None,
        })
    }

    /// The subject a message of the origin is stored on, if it is taken
    fn map(&self, subject: &[u8]) -> Option<Bytes> {
        self.mappings.iter().find_map(|m| m.apply(subject))
    }

    fn info(&self, mirror: bool) -> Value {
        let mut info = json!({
            "name": self.config.name,
            "lag": self.lag,
            "active": self
                .last_active
                .map_or(-1, |t| t.elapsed().as_nanos().min(i64::MAX as u128) as i64),
        });
        if !mirror && self.seq > 0 {
            info["seq"] = json!(self.seq);
        }
        if let Some(filter) = &self.config.filter_subject {
            info["filter_subject"] = json!(filter);
        }
        if !self.config.subject_transforms.is_empty() {
            info["subject_transforms"] = json!(self.config.subject_transforms);
        }
        if let Some(e) = &self.error {
            info["error"] = e.error_json();
        }
        info
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rollup {
    /// `Nats-Rollup: sub`: the message replaces every other on its subject
    Subject,
    /// `Nats-Rollup: all`: the message replaces every other in the stream
    All,
}

pub(super) struct PubAck {
    pub seq: u64,
    pub duplicate: bool,
}

impl Stream {
    pub fn create(dir: Utf8PathBuf, config: StreamConfig) -> Result<Self, ApiError> {
        let created = now_nanos();
        crate::files::create_private_dir(&dir).map_err(ApiError::internal)?;
        save_json(
            &dir.join("config.json"),
            &SavedStream {
                config: config.clone(),
                created,
            },
        )?;
        let mut store = StreamStore::open(&dir.join("msgs"), store_config(&config))?;
        store.skip_to(config.first_seq)?;
        Stream {
            json_name: json_string(&config.name),
            shared_name: config.name.as_str().into(),
            name: config.name.clone(),
            subjects: SubjectIndex::new(tracks_subjects(&config)),
            config,
            created,
            dir,
            store,
            dedupe: HashMap::new(),
            dedupe_order: VecDeque::new(),
            last_msg_id: None,
            consumers: BTreeMap::new(),
            sources: Vec::new(),
            sources_dirty: false,
            sources_unsynced: None,
            errors: StreamErrors::default(),
        }
        .with_sources(HashMap::new())
    }

    /// Sets up the mirror or sources of the configuration, keeping the
    /// position of those it had before
    fn with_sources(mut self, mut saved: HashMap<String, SavedSource>) -> Result<Self, ApiError> {
        self.set_sources(&mut saved)?;
        Ok(self)
    }

    fn set_sources(&mut self, saved: &mut HashMap<String, SavedSource>) -> Result<(), ApiError> {
        let had_sources = !self.sources.is_empty();
        for old in self.sources.drain(..) {
            saved.entry(old.key).or_insert(SavedSource {
                seq: old.seq,
                ident: old.ident,
            });
        }
        let configs: Vec<SourceConfig> = self
            .config
            .mirror
            .iter()
            .chain(&self.config.sources)
            .cloned()
            .collect();
        for config in &configs {
            self.sources
                .push(Source::new(config, saved.get(&config.key()))?);
        }
        if self.config.mirror.is_some() {
            // A mirror holds the origin sequences, so it knows where it got to.
            let last = self.store.state().last_seq;
            if let Some(mirror) = self.sources.first_mut() {
                mirror.seq = mirror.seq.max(last);
            }
        }
        // Positions set aside for the old sources are dropped: the saved
        // ones are older, so the worst is taking some messages again.
        self.sources_unsynced = None;
        self.sources_dirty = had_sources || !self.sources.is_empty();
        Ok(())
    }

    /// Takes new messages of `origin` for source `index`
    pub fn take_from(
        &mut self,
        index: usize,
        origin: &mut Stream,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        let ident = origin.identity();
        let mirror = self.config.mirror.is_some();
        let source = &mut self.sources[index];
        source.last_active = Some(Instant::now());
        if source.ident.as_deref() != Some(ident.as_str()) {
            if source.ident.is_some() {
                warn!(
                    "Stream {} was recreated: {} takes its messages from the start",
                    origin.name, self.name
                );
                source.seq = 0;
            }
            source.ident = Some(ident);
            self.sources_dirty = true;
        }
        let source = &mut self.sources[index];
        let origin_last = origin.store.state().last_seq;
        if source.seq == 0 {
            let start = if source.config.opt_start_seq > 0 {
                source.config.opt_start_seq
            } else if let Some(time) = source.config.opt_start_time.as_deref() {
                let time = super::api::parse_rfc3339(time).unwrap_or(i64::MIN);
                origin.store.seq_at_time(time)?.unwrap_or(origin_last + 1)
            } else {
                1
            };
            source.seq = start.saturating_sub(1);
            if mirror && start > 1 && self.store.state().last_seq < start - 1 {
                // The mirror starts at the origin's numbering.
                self.store.skip_to(start)?;
            }
        }
        let mut taken = 0;
        while taken < SOURCE_BATCH {
            let source = &self.sources[index];
            let Some(msg) = origin.store.next_from(source.seq + 1)? else {
                break;
            };
            taken += 1;
            let seq = msg.seq;
            if let Some(subject) = source.map(&msg.subject) {
                let stored = if mirror {
                    self.mirror_message(&subject, msg, router)
                } else {
                    let header = source_header(source, seq, &msg.subject);
                    self.source_message(&subject, msg, &header, router)
                };
                if let Err(e) = stored {
                    // Tried again later, as nats-server retries.
                    let source = &mut self.sources[index];
                    if source.error.as_ref().map(|e| &e.description) != Some(&e.description) {
                        warn!(
                            "Stream {} cannot take message {seq} of {}: {}",
                            self.name, source.config.name, e.description
                        );
                    }
                    source.error = Some(e);
                    break;
                }
            }
            let source = &mut self.sources[index];
            source.seq = seq;
            source.error = None;
            self.sources_dirty = true;
        }
        let source = &mut self.sources[index];
        // The messages left to look at: the origin may have dropped its last ones.
        source.lag = origin.store.count_from(source.seq + 1);
        if taken == 0 && source.error.as_ref().is_some_and(|e| e.code == 404) {
            source.error = None;
        }
        Ok(())
    }

    /// Whether `origin` holds messages source `index` has not looked at
    pub fn behind(&self, index: usize, origin: &Stream) -> bool {
        let source = &self.sources[index];
        source.ident.as_deref() != Some(origin.identity().as_str())
            || origin.store.state().last_seq > source.seq
    }

    /// Notes that the origin of source `index` does not exist
    pub fn origin_missing(&mut self, index: usize) {
        let source = &mut self.sources[index];
        source.last_active = None;
        source.error = Some(ApiError::stream_not_found());
    }

    /// A mirror keeps the sequence and time of the origin
    fn mirror_message(
        &mut self,
        subject: &Bytes,
        msg: StoredMessage,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        let state = self.store.state();
        if msg.seq <= state.last_seq {
            return Ok(());
        }
        let gap = msg.seq - state.last_seq - 1;
        if gap > 0 {
            if state.msgs > 0 && gap <= SMALL_GAP {
                for _ in 0..gap {
                    self.store.skip_msg(msg.timestamp)?;
                }
            } else {
                self.store.skip_to(msg.seq)?;
            }
        }
        let rollup = self.rollup_of(msg.headers.as_deref()).unwrap_or(None);
        self.store_message(
            subject,
            msg.headers.as_deref(),
            &msg.payload,
            msg.timestamp,
            rollup,
            router,
        )?;
        Ok(())
    }

    /// A source adds the message as if published, naming where it came from
    fn source_message(
        &mut self,
        subject: &Bytes,
        msg: StoredMessage,
        source_header: &str,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        let headers = with_source_header(msg.headers.as_deref(), source_header);
        let msg_id = header(&headers, "Nats-Msg-Id").map(str::to_string);
        if let Some(id) = &msg_id {
            self.expire_dedupe();
            if self.dedupe.contains_key(id) {
                return Ok(());
            }
        }
        let rollup = self.rollup_of(Some(&headers)).unwrap_or(None);
        let ack = self.store_message(
            subject,
            Some(&headers),
            &msg.payload,
            now_nanos(),
            rollup,
            router,
        )?;
        if let Some(id) = msg_id {
            self.dedupe.insert(id.clone(), ack.seq);
            self.dedupe_order.push_back((Instant::now(), id.clone()));
            self.last_msg_id = Some(id);
        }
        Ok(())
    }

    /// Identifies this incarnation of the stream, as `Nats-Stream-Source`
    /// ends with
    pub fn identity(&self) -> String {
        // FNV-1a: stable across builds, unlike the std hasher.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.name.bytes().chain(self.created.to_le_bytes()) {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        (0..8)
            .map(|_| {
                let d = DIGITS[(hash % 62) as usize] as char;
                hash /= 62;
                d
            })
            .collect()
    }

    /// Writes where the sources got to, once the messages taken up to
    /// there are on disk
    ///
    /// Saving a position before its messages are synced would lose them for
    /// good on a power cut: after the restart the source would carry on past
    /// them. So positions are set aside with the store's sync mark, and
    /// written once the store got that far. With `wait`, the store is synced
    /// at once instead.
    pub fn save_sources(&mut self, wait: bool) -> Result<(), ApiError> {
        if let Some((mark, _)) = &self.sources_unsynced {
            if wait && !self.store.is_synced(*mark) {
                self.store.sync()?;
            }
        }
        if let Some((mark, saved)) = self.sources_unsynced.take() {
            if self.store.is_synced(mark) {
                save_json(&self.dir.join("sources.json"), &saved)?;
            } else {
                self.sources_unsynced = Some((mark, saved));
                return Ok(());
            }
        }
        if !self.sources_dirty {
            return Ok(());
        }
        self.sources_dirty = false;
        let saved = self.source_positions();
        let mark = self.store.sync_mark();
        if wait && !self.store.is_synced(mark) {
            self.store.sync()?;
        }
        if self.store.is_synced(mark) {
            save_json(&self.dir.join("sources.json"), &saved)?;
        } else {
            self.sources_unsynced = Some((mark, saved));
        }
        Ok(())
    }

    fn source_positions(&self) -> BTreeMap<String, SavedSource> {
        let position = |s: &Source| SavedSource {
            seq: s.seq,
            ident: s.ident.clone(),
        };
        self.sources
            .iter()
            .map(|s| (s.key.clone(), position(s)))
            .collect()
    }

    pub fn open(dir: Utf8PathBuf) -> Result<Self, ApiError> {
        let mut saved: SavedStream = read_json(&dir.join("config.json"))?;
        // Streams created asking for memory storage were kept on disk anyway.
        saved.config.storage = "file".to_string();
        let mut store = StreamStore::open(&dir.join("msgs"), store_config(&saved.config))?;

        let mut subjects = SubjectIndex::new(tracks_subjects(&saved.config));
        // Message ids published within the duplicate window are still
        // duplicates after a restart, as with nats-server.
        let mut dedupe = HashMap::new();
        let mut dedupe_order = VecDeque::new();
        let (now, now_ts) = (Instant::now(), now_nanos());
        let window = nanos(saved.config.duplicate_window).unwrap_or(Duration::ZERO);
        let dedupe_from = now_ts.saturating_sub(window.as_nanos().try_into().unwrap_or(i64::MAX));
        let mut last_msg_id = None;
        let on_disk: BTreeMap<String, SavedSource> =
            read_json(&dir.join("sources.json")).unwrap_or_default();
        let mut saved_sources: HashMap<_, _> = on_disk.clone().into_iter().collect();
        let mut seq = 0;
        while let Some(msg) = store.next_from(seq + 1)? {
            seq = msg.seq;
            // Messages taken from a source say how far it got, which may be
            // further than the last save.
            if let Some((key, origin_seq)) = msg
                .headers
                .as_deref()
                .and_then(|h| header(h, "Nats-Stream-Source"))
                .and_then(parse_source_header)
            {
                let saved = saved_sources.entry(key).or_default();
                saved.seq = saved.seq.max(origin_seq);
            }
            last_msg_id = msg
                .headers
                .as_deref()
                .and_then(|h| header(h, "Nats-Msg-Id"))
                .map(str::to_string);
            if msg.timestamp > dedupe_from {
                if let Some(id) = msg
                    .headers
                    .as_deref()
                    .and_then(|h| header(h, "Nats-Msg-Id"))
                {
                    let age =
                        Duration::from_nanos(now_ts.saturating_sub(msg.timestamp).max(0) as u64);
                    let at = now.checked_sub(age).unwrap_or(now);
                    dedupe.insert(id.to_string(), seq);
                    dedupe_order.push_back((at, id.to_string()));
                }
            }
            subjects.add(&msg.subject, seq);
        }

        let mut consumers = BTreeMap::new();
        let consumer_dir = dir.join("consumers");
        let releases = saved.config.is_work_queue() || saved.config.is_interest();
        let mut all_restored = true;
        if let Ok(entries) = consumer_dir.read_dir_utf8() {
            for entry in entries.flatten() {
                if entry.path().extension() != Some("json") {
                    continue;
                }
                match read_json::<SavedConsumer>(entry.path())
                    .and_then(|saved| Consumer::restore(saved, &mut store, &subjects))
                {
                    Ok(mut consumer) => {
                        if !consumer.config.is_durable() {
                            // Of a clean shutdown: not to come back after a crash
                            let _ = std::fs::remove_file(entry.path());
                        } else if consumer.is_unsaved() {
                            consumer.save(&consumer_dir)?;
                        }
                        consumer.track_releases(releases);
                        consumers.insert(consumer.name.clone(), consumer);
                    }
                    Err(e) => {
                        all_restored = false;
                        warn!("Skipping consumer {}: {}", entry.path(), e.description);
                    }
                }
            }
        }

        let stream = Stream {
            json_name: json_string(&saved.config.name),
            shared_name: saved.config.name.as_str().into(),
            name: saved.config.name.clone(),
            config: saved.config,
            created: saved.created,
            dir,
            store,
            subjects,
            dedupe,
            dedupe_order,
            last_msg_id,
            consumers,
            sources: Vec::new(),
            sources_dirty: false,
            sources_unsynced: None,
            errors: StreamErrors::default(),
        };
        let mut stream = stream.with_sources(saved_sources)?;
        // Not written again for nothing: that takes two syncs of the disk per
        // stream, for which all of them would wait at each start
        stream.sources_dirty = stream.source_positions() != on_disk;
        if all_restored && !stream.consumers.is_empty() {
            // What was kept for an ephemeral consumer, gone after a crash. If
            // there are only such, the next consumer gets the messages.
            stream.drop_uninteresting()?;
        }
        Ok(stream)
    }

    pub fn update(&mut self, config: StreamConfig) -> Result<(), ApiError> {
        save_json(
            &self.dir.join("config.json"),
            &SavedStream {
                config: config.clone(),
                created: self.created,
            },
        )?;
        self.store.reconfigure(store_config(&config))?;
        let sources_changed = config.sources != self.config.sources;
        let lowered = config.max_msgs_per_subject > 0
            && (self.config.max_msgs_per_subject <= 0
                || config.max_msgs_per_subject < self.config.max_msgs_per_subject);
        self.config = config;
        if sources_changed {
            self.set_sources(&mut HashMap::new())?;
            self.save_sources(false)?;
        }
        let all = tracks_subjects(&self.config);
        self.subjects.track_all(all, &mut self.store)?;
        if lowered {
            // A lower per-subject limit applies to what is stored already.
            let limit = self.config.max_msgs_per_subject as usize;
            for subject in self.subjects.subjects() {
                self.trim_subject(&subject, limit)?;
            }
        }
        // New limits may have removed messages the consumers were to deliver.
        let releases = self.releases_messages();
        for consumer in self.consumers.values_mut() {
            consumer.track_releases(releases);
        }
        self.after_purge()?;
        if !self.consumers.is_empty() {
            self.drop_uninteresting()?;
        }
        Ok(())
    }

    /// Tells the consumers that any number of messages were removed
    fn after_purge(&mut self) -> Result<(), ApiError> {
        self.store.take_removed();
        self.subjects.prune(&mut self.store)?;
        for consumer in self.consumers.values_mut() {
            consumer.forget_removed(&self.store);
            consumer.count_undelivered(&mut self.store, &self.subjects)?;
        }
        Ok(())
    }

    /// Asks the store to tell which messages the limits remove, of those the
    /// consumers have to know about
    fn watch_removals(&mut self) {
        let (mut from, mut subjects_from) = (u64::MAX, u64::MAX);
        for consumer in self.consumers.values() {
            let (a, b) = consumer.watches();
            from = from.min(a);
            subjects_from = subjects_from.min(b);
        }
        self.store.watch_removals(from, subjects_from);
    }

    /// Tells the consumers which messages the limits removed
    fn after_limits(&mut self) -> Result<(), ApiError> {
        let removed = self.store.take_removed();
        for consumer in self.consumers.values_mut() {
            for (seq, subject) in &removed.messages {
                consumer.on_removed(*seq, subject.as_deref());
            }
            if removed.more {
                consumer.forget_removed(&self.store);
                consumer.count_undelivered(&mut self.store, &self.subjects)?;
            }
        }
        Ok(())
    }

    /// Deletes a message on `subject`, and tells the consumers
    fn remove(&mut self, seq: u64, subject: &[u8]) -> Result<bool, ApiError> {
        let removed = self.store.delete(seq)?;
        if removed {
            for consumer in self.consumers.values_mut() {
                consumer.on_removed(seq, Some(subject));
            }
        }
        Ok(removed)
    }

    /// The consumers end, and what waits on them is told
    pub fn on_delete(&mut self, router: &dyn Router) {
        for consumer in self.consumers.values_mut() {
            consumer.on_delete(router);
        }
    }

    pub fn dir(&self) -> &Utf8Path {
        &self.dir
    }

    /// Stores a published message, unless a header condition rejects it
    pub fn publish(&mut self, msg: &Message, router: &dyn Router) -> Result<PubAck, ApiError> {
        if self.config.mirror.is_some() {
            // Only reachable through a stream subject, which mirrors do not have.
            return Err(ApiError::new(
                400,
                10035,
                "stream mirrors can not have messages published to them",
            ));
        }
        let headers = msg.headers.as_deref().unwrap_or_default();
        let max_size = self.config.max_msg_size;
        if max_size >= 0 && (msg.payload.len() + headers.len()) as i64 > max_size {
            return Err(ApiError::new(
                400,
                10054,
                "message size exceeds maximum allowed",
            ));
        }
        if let Some(expected) = header(headers, "Nats-Expected-Stream") {
            if expected != self.name {
                return Err(ApiError::new(400, 10060, "expected stream does not match"));
            }
        }
        let msg_id = header(headers, "Nats-Msg-Id").map(str::to_string);
        if let Some(id) = &msg_id {
            self.expire_dedupe();
            if let Some(&seq) = self.dedupe.get(id) {
                return Ok(PubAck {
                    seq,
                    duplicate: true,
                });
            }
        }
        if header(headers, "Nats-Batch-Id").is_some() {
            return Err(ApiError::new(400, 10174, "atomic publish is disabled"));
        }
        let state = self.store.state();
        if let Some(expected) = header(headers, "Nats-Expected-Last-Msg-Id") {
            let last = self.last_msg_id.as_deref().unwrap_or_default();
            if expected != last {
                return Err(ApiError::new(
                    400,
                    10070,
                    format!("wrong last msg ID: {last}"),
                ));
            }
        }
        if let Some(expected) = header(headers, "Nats-Expected-Last-Sequence") {
            if expected.parse::<u64>().ok() != Some(state.last_seq) {
                return Err(ApiError::new(
                    400,
                    10071,
                    format!("wrong last sequence: {}", state.last_seq),
                ));
            }
        }
        let other = header(headers, "Nats-Expected-Last-Subject-Sequence-Subject");
        let other = other.filter(|s| !s.is_empty());
        let expected = header(headers, "Nats-Expected-Last-Subject-Sequence");
        if other.is_some() && expected.is_none() {
            return Err(ApiError::new(
                400,
                10193,
                "missing sequence for expected last sequence per subject",
            ));
        }
        if let Some(expected) = expected {
            let subject = other.map_or(&msg.subject[..], str::as_bytes);
            let last = self.last_matching(subject)?.map_or(0, |m| m.seq);
            if expected.parse::<u64>().ok() != Some(last) {
                return Err(ApiError::new(
                    400,
                    10071,
                    format!("wrong last sequence: {last}"),
                ));
            }
        }
        let rollup = self.rollup_of(Some(headers))?;
        let ack = self.store_message(
            &msg.subject,
            msg.headers.as_deref(),
            &msg.payload,
            now_nanos(),
            rollup,
            router,
        )?;
        if let Some(id) = msg_id {
            self.dedupe.insert(id.clone(), ack.seq);
            self.dedupe_order.push_back((Instant::now(), id.clone()));
            self.last_msg_id = Some(id);
        }
        Ok(ack)
    }

    /// Stores a message that passed the header checks, applying the limits,
    /// retention and rollup of the stream
    pub fn store_message(
        &mut self,
        subject: &Bytes,
        headers: Option<&[u8]>,
        payload: &[u8],
        timestamp: i64,
        rollup: Option<Rollup>,
        router: &dyn Router,
    ) -> Result<PubAck, ApiError> {
        if self.config.sealed {
            return Err(ApiError::new(
                400,
                10109,
                "invalid operation on sealed stream",
            ));
        }
        let state = self.store.state();
        let size = (subject.len() + headers.map_or(0, <[u8]>::len) + payload.len()) as u64;
        // A rollup replaces what it rolls up, so the limits do not refuse it.
        if self.config.discards_new() && rollup.is_none() {
            if self.config.max_msgs > 0 && state.msgs as i64 >= self.config.max_msgs {
                return Err(ApiError::new(503, 10077, "maximum messages exceeded"));
            }
            if self.config.max_bytes > 0 && (state.bytes + size) as i64 > self.config.max_bytes {
                return Err(ApiError::new(503, 10077, "maximum bytes exceeded"));
            }
            if self.config.discard_new_per_subject
                && self.subjects.stored_on(&self.store, subject) as i64
                    >= self.config.max_msgs_per_subject
            {
                return Err(ApiError::new(
                    503,
                    10077,
                    "maximum messages per subject exceeded",
                ));
            }
        }
        if self.config.is_interest() && !self.consumers.values().any(|c| c.wants(subject)) {
            // Nobody would ever read it: take its sequence and drop it, as
            // nats-server does.
            let skipped = self.store.skip_msg(timestamp);
            let seq = skipped.map_err(ApiError::store_failed)?;
            return Ok(PubAck {
                seq,
                duplicate: false,
            });
        }

        self.watch_removals();
        let seq = self
            .store
            .append(subject, headers, payload, timestamp)
            .map_err(ApiError::store_failed)?;
        // From here on the message is stored, whatever else goes wrong: an
        // error reply would make the publisher send it again.
        self.subjects.add(subject, seq);
        if let Err(e) = self.after_append(seq, subject, rollup, router) {
            error!(
                "Stream {}, after message {seq}: {}",
                self.name, e.description
            );
        }
        Ok(PubAck {
            seq,
            duplicate: false,
        })
    }

    fn after_append(
        &mut self,
        seq: u64,
        subject: &[u8],
        rollup: Option<Rollup>,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        for consumer in self.consumers.values_mut() {
            consumer.on_append(seq, subject);
        }
        self.after_limits()?;
        match rollup {
            Some(Rollup::Subject) => {
                self.trim_subject(subject, 1)?;
            }
            Some(Rollup::All) => {
                self.store.purge_before(seq)?;
                self.after_purge()?;
            }
            None => {
                if self.config.max_msgs_per_subject > 0 {
                    self.trim_subject(subject, self.config.max_msgs_per_subject as usize)?;
                }
            }
        }
        for consumer in self.consumers.values_mut() {
            let pumped = consumer.pump(&self.name, &mut self.store, router);
            log_consumer(&self.name, consumer, pumped);
        }
        self.apply_retention()?;
        self.subjects.prune_if_grown(&mut self.store)?;
        Ok(())
    }

    /// Subjects held in memory, including those of removed messages not yet pruned
    #[cfg(test)]
    pub(super) fn tracked_subjects(&self) -> usize {
        self.subjects.entries()
    }

    /// The rollup a `Nats-Rollup` header asks for
    fn rollup_of(&self, headers: Option<&[u8]>) -> Result<Option<Rollup>, ApiError> {
        match headers.and_then(|h| header(h, "Nats-Rollup")) {
            None => Ok(None),
            Some(_) if !self.config.allow_rollup_hdrs => {
                Err(ApiError::new(500, 10111, "rollup not permitted"))
            }
            Some(value) if value.eq_ignore_ascii_case("sub") => Ok(Some(Rollup::Subject)),
            Some(value) if value.eq_ignore_ascii_case("all") => Ok(Some(Rollup::All)),
            Some(value) => Err(ApiError::new(
                500,
                10111,
                format!("rollup value invalid: {value:?}"),
            )),
        }
    }

    /// Removes the oldest messages on `subject` beyond the newest `keep`
    fn trim_subject(&mut self, subject: &[u8], keep: usize) -> Result<(), ApiError> {
        for seq in self.subjects.trim(&self.store, subject, keep) {
            self.remove(seq, subject)?;
        }
        Ok(())
    }

    fn expire_dedupe(&mut self) {
        let window = nanos(self.config.duplicate_window).unwrap_or(Duration::ZERO);
        while let Some((at, _)) = self.dedupe_order.front() {
            if at.elapsed() < window {
                break;
            }
            if let Some((_, id)) = self.dedupe_order.pop_front() {
                self.dedupe.remove(&id);
            }
        }
    }

    /// Newest message on a subject matching `filter`, which may hold wildcards
    pub fn last_matching(&mut self, filter: &[u8]) -> Result<Option<StoredMessage>, ApiError> {
        Ok(self.subjects.last_matching(&mut self.store, &[filter])?)
    }

    /// Sequence of the first message stored at or after `time`, or the one
    /// after the last if there is none, as nats-server's `GetSeqFromTime`
    pub fn seq_at_time(&mut self, time: i64) -> Result<u64, ApiError> {
        let last = self.store.state().last_seq;
        Ok(self.store.seq_at_time(time)?.unwrap_or(last + 1))
    }

    /// Stored messages from `seq` on, on subjects matching `filter` if any
    ///
    /// Without a filter it is counted from the store's bookkeeping; with one
    /// the messages are read, one at a time.
    pub fn count_pending(&mut self, seq: u64, filter: Option<&[u8]>) -> Result<u64, ApiError> {
        let filters: Vec<&[u8]> = filter.into_iter().collect();
        Ok(self
            .subjects
            .count_matching(&mut self.store, &filters, seq)?)
    }

    /// Sequences of the newest message up to `up_to` on each subject matching
    /// one of `filters`, in order; `None` if more than `limit` subjects match
    pub fn last_seqs(
        &mut self,
        filters: &[String],
        up_to: u64,
        limit: usize,
    ) -> Result<Option<Vec<u64>>, ApiError> {
        if up_to >= self.store.state().last_seq {
            return Ok(self.subjects.last_seqs(&mut self.store, filters, limit)?);
        }
        let mut last: HashMap<Bytes, u64> = HashMap::new();
        let mut seq = 0;
        while let Some(msg) = self.store.next_from(seq + 1)? {
            seq = msg.seq;
            if seq > up_to {
                break;
            }
            if !filters
                .iter()
                .any(|f| subject_matches(f.as_bytes(), &msg.subject))
            {
                continue;
            }
            if let Some(s) = last.get_mut(&msg.subject[..]) {
                *s = seq;
                continue;
            }
            if last.len() == limit {
                return Ok(None);
            }
            // A copy: the read block the subject points into stays shared otherwise.
            last.insert(Bytes::copy_from_slice(&msg.subject), seq);
        }
        let mut seqs: Vec<u64> = last.into_values().collect();
        seqs.sort_unstable();
        Ok(Some(seqs))
    }

    /// First stored message at or after `seq` on a subject matching `filter`
    pub fn next_for_subject(
        &mut self,
        seq: u64,
        filter: &[u8],
    ) -> Result<Option<StoredMessage>, ApiError> {
        let mut seq = seq;
        while let Some(msg) = self.store.next_from(seq)? {
            if subject_matches(filter, &msg.subject) {
                return Ok(Some(msg));
            }
            seq = msg.seq + 1;
        }
        Ok(None)
    }

    pub fn purge(&mut self, request: &PurgeRequest) -> Result<u64, ApiError> {
        if self.config.sealed {
            return Err(ApiError::new(
                400,
                10109,
                "invalid operation on sealed stream",
            ));
        }
        if self.config.deny_purge {
            return Err(ApiError::new(500, 10110, "stream purge not permitted"));
        }
        if request.seq > 0 && request.keep > 0 {
            return Err(ApiError::bad_request(
                "sequence and keep can not both be set",
            ));
        }
        let filter = request
            .filter
            .as_deref()
            .filter(|f| !f.is_empty() && *f != ">");
        let filter = match filter {
            None => None,
            Some(f) => match self.subjects.all_or_none(f.as_bytes()) {
                Some(false) => return Ok(0),
                Some(true) => None,
                None => Some(f),
            },
        };
        let purged = match filter {
            None if request.keep > 0 => {
                let before = self.first_of_newest(request.keep);
                self.store.purge_before(before)?
            }
            None if request.seq > 0 => self.store.purge_before(request.seq)?,
            None => self.store.purge()?,
            Some(filter) => {
                let mut matching = Vec::new();
                let mut seq = 0;
                while let Some(msg) = self.store.next_from(seq + 1)? {
                    seq = msg.seq;
                    if request.seq > 0 && seq >= request.seq {
                        break;
                    }
                    if subject_matches(filter.as_bytes(), &msg.subject) {
                        matching.push(seq);
                    }
                }
                let keep = (request.keep as usize).min(matching.len());
                matching.truncate(matching.len() - keep);
                let mut purged = 0;
                for seq in matching {
                    if self.store.delete(seq)? {
                        purged += 1;
                    }
                }
                purged
            }
        };
        self.after_purge()?;
        Ok(purged)
    }

    /// The sequence that the newest `n` messages start at
    fn first_of_newest(&self, n: u64) -> u64 {
        let state = self.store.state();
        // `low` has at least `n` messages from it on, `high` has fewer
        let (mut low, mut high) = (state.first_seq, state.last_seq + 1);
        if self.store.count_from(low) <= n {
            return low;
        }
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            if self.store.count_from(middle) >= n {
                low = middle;
            } else {
                high = middle;
            }
        }
        low
    }

    pub fn delete_message(&mut self, seq: u64) -> Result<bool, ApiError> {
        if self.config.sealed {
            return Err(ApiError::new(
                400,
                10109,
                "invalid operation on sealed stream",
            ));
        }
        if self.config.deny_delete {
            return Err(ApiError::new(500, 10057, "message delete not permitted"));
        }
        match self.store.get(seq)? {
            Some(msg) => self.remove(seq, &msg.subject),
            None => Ok(false),
        }
    }

    /// Creates a consumer, or updates the one of that name; with `create`,
    /// that one has to be the same
    pub fn add_consumer(
        &mut self,
        config: ConsumerConfig,
        create: bool,
    ) -> Result<&mut Consumer, ApiError> {
        let name = config.name.clone().unwrap_or_default();
        if create
            && self
                .consumers
                .get(&name)
                .is_some_and(|c| !c.is_same(&config))
        {
            return Err(ApiError::new(400, 10148, "consumer already exists"));
        }
        let deliver = config.deliver_subject.as_deref();
        let cycle = deliver.is_some_and(|d| {
            let subjects = &mut self.config.subjects.iter();
            subjects.any(|s| subject_is_subset(d.as_bytes(), s.as_bytes()))
        });
        if cycle {
            return Err(ApiError::new(
                400,
                10081,
                "consumer deliver subject forms a cycle",
            ));
        }
        if self.config.is_work_queue() {
            self.check_work_queue_consumer(&name, &config)?;
        }
        if let Some(existing) = self.consumers.get_mut(&name) {
            existing.update(config, &mut self.store, &self.subjects)?;
            // Other filters may leave messages that nobody wants any more
            self.drop_uninteresting()?;
        } else {
            let max = self.config.max_consumers;
            if max > 0 && self.consumers.len() as i64 >= max {
                return Err(ApiError::new(400, 10026, "maximum consumers limit reached"));
            }
            let mut consumer = Consumer::create(config, &mut self.store, &mut self.subjects)?;
            consumer.track_releases(self.releases_messages());
            self.consumers.insert(name.clone(), consumer);
        }
        self.save_consumer(&name)?;
        self.consumers
            .get_mut(&name)
            .ok_or_else(ApiError::consumer_not_found)
    }

    /// Writes the state of a consumer to disk, if it changed
    pub fn save_consumer(&mut self, name: &str) -> Result<(), ApiError> {
        let dir = self.consumer_dir();
        let releases = self.releases_messages();
        let Some(consumer) = self.consumers.get_mut(name) else {
            return Ok(());
        };
        if !consumer.is_unsaved() && consumer.waits_for().is_none() {
            return Ok(());
        }
        if releases {
            // Otherwise a power cut may bring back a message that this
            // consumer has done with, and nobody would ever take it.
            self.store.sync()?;
        }
        consumer.save(&dir)
    }

    /// Puts what was acknowledged to a consumer on disk
    pub fn confirm(&mut self, name: &str) -> Result<(), ApiError> {
        if self.config.is_work_queue() {
            // The message is gone from the stream, which is all there is to know
            return Ok(self.store.sync()?);
        }
        self.save_consumer(name)
    }

    /// Takes the state of the consumers, to be saved once what was removed or
    /// stored so far is on disk
    pub fn set_consumers_aside(&mut self) {
        let mark = match self.releases_messages() {
            true => self.store.sync_mark(),
            // The stream keeps the messages whatever the consumers do
            false => 0,
        };
        for consumer in self.consumers.values_mut() {
            if let Err(e) = consumer.set_aside(mark) {
                error!(
                    "Consumer {}/{}: {}",
                    self.name, consumer.name, e.description
                );
            }
        }
    }

    /// Saves the consumers whose state was set aside and may be saved now;
    /// with `sync`, syncs the store if they wait for that
    fn save_consumers(&mut self, sync: bool) -> Result<(), ApiError> {
        let dir = self.consumer_dir();
        for consumer in self.consumers.values_mut() {
            let Some(mark) = consumer.waits_for() else {
                continue;
            };
            if sync && !self.store.is_synced(mark) {
                self.store.sync()?;
            }
            if self.store.is_synced(mark) {
                consumer.save_set_aside(&dir)?;
            }
        }
        Ok(())
    }

    /// Whether consumers finishing with a message can remove it
    pub fn releases_messages(&self) -> bool {
        self.config.is_work_queue() || self.config.is_interest()
    }

    /// A work queue hands each message to one consumer: consumers must ack
    /// explicitly, start at the beginning and not overlap
    fn check_work_queue_consumer(
        &self,
        name: &str,
        config: &ConsumerConfig,
    ) -> Result<(), ApiError> {
        if config.ack_policy == "none" && config.deliver_subject.is_none() {
            return Err(ApiError::new(
                400,
                10084,
                "consumer in pull mode requires explicit ack policy on workqueue stream",
            ));
        }
        if config.ack_policy != "explicit" {
            return Err(ApiError::new(
                400,
                10098,
                "workqueue stream requires explicit ack",
            ));
        }
        if !matches!(config.deliver_policy.as_str(), "all" | "") {
            return Err(ApiError::new(
                400,
                10101,
                "consumer must be deliver all on workqueue stream",
            ));
        }
        let filters = config.filters();
        let others = self.consumers.iter().filter(|(n, _)| n.as_str() != name);
        for (_, other) in others {
            if filters.is_empty() {
                return Err(ApiError::new(
                    400,
                    10099,
                    "multiple non-filtered consumers not allowed on workqueue stream",
                ));
            }
            let theirs = other.config.filters();
            let overlap = theirs.is_empty()
                || filters
                    .iter()
                    .any(|a| theirs.iter().any(|b| super::api::subjects_overlap(a, b)));
            if overlap {
                return Err(ApiError::new(
                    400,
                    10100,
                    "filtered consumer not unique on workqueue stream",
                ));
            }
        }
        Ok(())
    }

    pub fn delete_consumer(&mut self, name: &str, router: &dyn Router) -> Result<bool, ApiError> {
        let Some(mut consumer) = self.consumers.remove(name) else {
            return Ok(false);
        };
        consumer.on_delete(router);
        let path = saved_path(&self.consumer_dir(), name);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(ApiError::internal(e));
            }
        }
        self.drop_uninteresting()?;
        Ok(true)
    }

    /// Interest retention: removes every message no remaining consumer
    /// still has to deliver or have acknowledged
    fn drop_uninteresting(&mut self) -> Result<(), ApiError> {
        if !self.config.is_interest() {
            return Ok(());
        }
        let mut seq = 0;
        while let Some(msg) = self.store.next_from(seq + 1)? {
            seq = msg.seq;
            if !self.consumers.values().any(|c| c.needs(seq, &msg.subject)) {
                self.store.delete(seq)?;
            }
        }
        Ok(())
    }

    /// Work-queue and interest retention: removes the messages consumers
    /// have finished with
    pub fn apply_retention(&mut self) -> Result<(), ApiError> {
        if !self.config.is_work_queue() && !self.config.is_interest() {
            return Ok(());
        }
        let mut released: Vec<u64> = Vec::new();
        for c in self.consumers.values_mut() {
            released.extend(c.take_released());
        }
        if released.is_empty() {
            return Ok(());
        }
        released.sort_unstable();
        released.dedup();
        for seq in released {
            if self.config.is_work_queue() {
                self.store.delete(seq)?;
                continue;
            }
            let Some(msg) = self.store.get(seq)? else {
                continue;
            };
            if !self.consumers.values().any(|c| c.needs(seq, &msg.subject)) {
                self.store.delete(seq)?;
            }
        }
        Ok(())
    }

    /// Delivers what one consumer can take now
    pub fn pump_consumer(&mut self, name: &str, router: &dyn Router) -> Result<(), ApiError> {
        if let Some(c) = self.consumers.get_mut(name) {
            let pumped = c.pump(&self.name, &mut self.store, router);
            log_consumer(&self.name, c, pumped);
        }
        self.apply_retention()
    }

    /// Handles an ack; returns what a reply to it has to wait for, `None` if
    /// there is not to be one
    pub fn ack(
        &mut self,
        consumer: &str,
        seq: u64,
        payload: &[u8],
        reply: Option<&Bytes>,
        router: &dyn Router,
    ) -> Result<Option<Confirm>, ApiError> {
        let c = self
            .consumers
            .get_mut(consumer)
            .ok_or_else(ApiError::consumer_not_found)?;
        let kind = AckKind::parse(payload);
        c.ack(seq, &kind, &mut self.store)?;
        let confirm = match kind {
            AckKind::Next(request) => {
                if let Some(reply) = reply {
                    c.add_pull(reply.clone(), request, router);
                }
                None
            }
            AckKind::Ack | AckKind::Term => Some(Confirm::Saved),
            AckKind::Nak(_) | AckKind::InProgress | AckKind::Unknown => Some(Confirm::Now),
        };
        self.apply_retention()?;
        self.pump_consumer(consumer, router)?;
        Ok(confirm)
    }

    /// Periodic work, each part of it whether or not another fails; `sync`
    /// says that the engine syncs only on demand, so positions waiting for a
    /// sync get one
    pub fn tick(&mut self, router: &dyn Router, sync: bool) {
        if self.config.max_age > 0 {
            self.watch_removals();
            let expired = self.store.expire(now_nanos()).map_err(ApiError::from);
            let expired = expired.and(self.after_limits());
            log_change(&mut self.errors.expire, &expired, || {
                format!("Removing old messages of stream {}", self.name)
            });
        }
        let saved = self.save_sources(sync).and(self.save_consumers(sync));
        log_change(&mut self.errors.save, &saved, || {
            format!("Saving the consumers and sources of stream {}", self.name)
        });
        for c in self.consumers.values_mut() {
            let pumped = c.tick(&self.name, &mut self.store, router);
            log_consumer(&self.name, c, pumped);
        }
        let abandoned: Vec<String> = self
            .consumers
            .values()
            .filter(|c| c.is_abandoned())
            .map(|c| c.name.clone())
            .collect();
        for name in abandoned {
            if let Err(e) = self.delete_consumer(&name, router) {
                error!("Consumer {}/{name}: {}", self.name, e.description);
            }
        }
        if let Err(e) = self.apply_retention() {
            error!("Stream {}: {}", self.name, e.description);
        }
    }

    pub fn consumer_dir(&self) -> Utf8PathBuf {
        self.dir.join("consumers")
    }

    /// Writes everything to disk, for a clean shutdown
    pub fn flush(&mut self) -> Result<(), ApiError> {
        self.store.sync()?;
        self.save_sources(true)?;
        let consumer_dir = self.dir.join("consumers");
        for c in self.consumers.values_mut() {
            c.save_on_shutdown(&consumer_dir)?;
        }
        Ok(())
    }

    /// Stored messages per subject matching `filter`, sorted by subject
    pub fn subject_counts(&mut self, filter: &[u8]) -> Result<BTreeMap<String, u64>, ApiError> {
        let mut counts = BTreeMap::new();
        let mut seq = 0;
        while let Some(msg) = self.store.next_from(seq + 1)? {
            seq = msg.seq;
            if subject_matches(filter, &msg.subject) {
                *counts
                    .entry(String::from_utf8_lossy(&msg.subject).into_owned())
                    .or_insert(0) += 1;
            }
        }
        Ok(counts)
    }

    pub fn info(&mut self) -> Result<Value, ApiError> {
        let state = self.store.state();
        let first_ts = self.store.next_from(state.first_seq)?.map(|m| m.timestamp);
        let last_ts = self.store.get(state.last_seq)?.map(|m| m.timestamp);
        let mut info = json!({
            "config": self.config,
            "created": rfc3339(self.created),
            "state": {
                "messages": state.msgs,
                "bytes": state.bytes,
                "first_seq": state.first_seq,
                "first_ts": rfc3339(first_ts.unwrap_or(i64::MIN)),
                "last_seq": state.last_seq,
                "last_ts": rfc3339(last_ts.unwrap_or(i64::MIN)),
                "num_subjects": self.subjects.count(&self.store),
                "num_deleted": self.store.num_deleted(),
                "consumer_count": self.consumers.len(),
            },
            "ts": rfc3339(now_nanos()),
        });
        if self.config.mirror.is_some() {
            if let Some(mirror) = self.sources.first() {
                info["mirror"] = mirror.info(true);
            }
        } else if !self.sources.is_empty() {
            info["sources"] = self.sources.iter().map(|s| s.info(false)).collect();
        }
        Ok(info)
    }
}

/// `Nats-Stream-Source: <stream> <seq> <filter> <dest> <subject> <ident>`
fn source_header(source: &Source, seq: u64, subject: &[u8]) -> String {
    let (filter, dest) = source.config.filter_and_dest();
    let mut value = format!(
        "{} {seq} {filter} {dest} {}",
        source.config.name,
        String::from_utf8_lossy(subject)
    );
    if let Some(ident) = &source.ident {
        value.push(' ');
        value.push_str(ident);
    }
    value
}

/// The source key and origin sequence of a `Nats-Stream-Source` value
fn parse_source_header(value: &str) -> Option<(String, u64)> {
    let fields: Vec<&str> = value.split(' ').collect();
    if fields.len() < 4 {
        return None;
    }
    let seq = fields[1].parse().ok()?;
    Some((format!("{} {} {}", fields[0], fields[2], fields[3]), seq))
}

/// The headers of a sourced message: those of the origin, without the
/// ones that only meant something there, and `Nats-Stream-Source`
fn with_source_header(headers: Option<&[u8]>, source: &str) -> Vec<u8> {
    let mut out = b"NATS/1.0\r\n".to_vec();
    if let Some(h) = headers {
        for line in super::api::header_lines(h).split(|b| *b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                continue;
            }
            let name = line.split(|b| *b == b':').next().unwrap_or_default();
            let drop = name.eq_ignore_ascii_case(b"Nats-Stream-Source")
                || name.len() >= 14 && name[..14].eq_ignore_ascii_case(b"Nats-Expected-")
                || name.len() >= 11 && name[..11].eq_ignore_ascii_case(b"Nats-Batch-");
            if !drop {
                out.extend_from_slice(line);
                out.extend_from_slice(b"\r\n");
            }
        }
    }
    out.extend_from_slice(b"Nats-Stream-Source: ");
    out.extend_from_slice(source.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out
}

/// Logs that something fails, when it starts and now and then, and that it
/// works again
pub(super) fn log_change<T>(
    log: &mut ErrorLog,
    result: &Result<T, ApiError>,
    what: impl FnOnce() -> String,
) {
    match result {
        Ok(_) if log.worked() => info!("{} works again", what()),
        Err(e) if log.failed() => error!("{} fails: {}", what(), e.description),
        _ => {}
    }
}

fn log_consumer(stream: &str, consumer: &mut Consumer, result: Result<(), ApiError>) {
    let Consumer { errors, name, .. } = consumer;
    log_change(errors, &result, || {
        format!("Delivering messages to consumer {stream}/{name}")
    });
}

/// Whether every sequence of a subject is needed, for per-subject limits and rollups
fn tracks_subjects(config: &StreamConfig) -> bool {
    config.max_msgs_per_subject > 0 || config.allow_rollup_hdrs
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn store_config(config: &StreamConfig) -> StoreConfig {
    let positive = |v: i64| (v > 0).then_some(v as u64);
    StoreConfig {
        max_msgs: positive(config.max_msgs),
        max_bytes: positive(config.max_bytes),
        max_age: nanos(config.max_age),
        // The engine decides when to sync, so it can sync once for many publishes.
        sync: SyncPolicy::Never,
        ..StoreConfig::default()
    }
}

fn save_json<T: Serialize>(path: &Utf8Path, value: &T) -> Result<(), ApiError> {
    if let Some(parent) = path.parent() {
        crate::files::create_private_dir(parent).map_err(ApiError::internal)?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(ApiError::internal)?;
    crate::files::write_atomically(path, &json).map_err(ApiError::internal)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Utf8Path) -> Result<T, ApiError> {
    let data = std::fs::read(path).map_err(ApiError::internal)?;
    serde_json::from_slice(&data).map_err(|e| ApiError::internal(format!("{path}: {e}")))
}
