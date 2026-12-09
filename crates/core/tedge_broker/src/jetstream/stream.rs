//! One stream: its configuration, its message store and its consumers
//!
//! On disk a stream is a directory holding `config.json`, the message store
//! in `msgs/`, and one file per durable consumer in `consumers/`.

use super::api::header;
use super::api::nanos;
use super::api::rfc3339;
use super::api::subject_matches;
use super::api::ApiError;
use super::api::ConsumerConfig;
use super::consumer::Consumer;
use super::consumer::SavedConsumer;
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
use std::time::Duration;
use std::time::Instant;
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
    pub config: StreamConfig,
    created: i64,
    dir: Utf8PathBuf,
    pub store: StreamStore,
    /// Sequence of the newest message on each subject; checked against the
    /// store before use because limits remove messages behind its back
    last_by_subject: HashMap<Bytes, u64>,
    /// Sequences per subject, kept only when `max_msgs_per_subject` is set
    per_subject: HashMap<Bytes, VecDeque<u64>>,
    dedupe: HashMap<String, u64>,
    dedupe_order: VecDeque<(Instant, String)>,
    pub consumers: BTreeMap<String, Consumer>,
}

pub(super) struct PubAck {
    pub seq: u64,
    pub duplicate: bool,
}

impl Stream {
    pub fn create(dir: Utf8PathBuf, config: StreamConfig) -> Result<Self, ApiError> {
        let created = now_nanos();
        save_json(
            &dir.join("config.json"),
            &SavedStream {
                config: config.clone(),
                created,
            },
        )?;
        let store = StreamStore::open(&dir.join("msgs"), store_config(&config))?;
        Ok(Stream {
            json_name: json_string(&config.name),
            name: config.name.clone(),
            config,
            created,
            dir,
            store,
            last_by_subject: HashMap::new(),
            per_subject: HashMap::new(),
            dedupe: HashMap::new(),
            dedupe_order: VecDeque::new(),
            consumers: BTreeMap::new(),
        })
    }

    pub fn open(dir: Utf8PathBuf) -> Result<Self, ApiError> {
        let mut saved: SavedStream = read_json(&dir.join("config.json"))?;
        // Streams created asking for memory storage were kept on disk anyway.
        saved.config.storage = "file".to_string();
        let mut store = StreamStore::open(&dir.join("msgs"), store_config(&saved.config))?;

        let mut last_by_subject = HashMap::new();
        let mut per_subject: HashMap<Bytes, VecDeque<u64>> = HashMap::new();
        // Message ids published within the duplicate window are still
        // duplicates after a restart, as with nats-server.
        let mut dedupe = HashMap::new();
        let mut dedupe_order = VecDeque::new();
        let (now, now_ts) = (Instant::now(), now_nanos());
        let window = nanos(saved.config.duplicate_window).unwrap_or(Duration::ZERO);
        let dedupe_from = now_ts.saturating_sub(window.as_nanos().try_into().unwrap_or(i64::MAX));
        let mut seq = 0;
        while let Some(msg) = store.next_from(seq + 1)? {
            seq = msg.seq;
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
            let subject = msg.subject;
            if saved.config.max_msgs_per_subject > 0 {
                per_subject
                    .entry(subject.clone())
                    .or_default()
                    .push_back(seq);
            }
            last_by_subject.insert(subject, seq);
        }

        let mut consumers = BTreeMap::new();
        let consumer_dir = dir.join("consumers");
        if let Ok(entries) = consumer_dir.read_dir_utf8() {
            for entry in entries.flatten() {
                if entry.path().extension() != Some("json") {
                    continue;
                }
                match read_json::<SavedConsumer>(entry.path())
                    .and_then(|saved| Consumer::restore(saved, &mut store))
                {
                    Ok(consumer) => {
                        consumers.insert(consumer.name.clone(), consumer);
                    }
                    Err(e) => warn!("Skipping consumer {}: {}", entry.path(), e.description),
                }
            }
        }

        Ok(Stream {
            json_name: json_string(&saved.config.name),
            name: saved.config.name.clone(),
            config: saved.config,
            created: saved.created,
            dir,
            store,
            last_by_subject,
            per_subject,
            dedupe,
            dedupe_order,
            consumers,
        })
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
        if config.max_msgs_per_subject <= 0 {
            self.per_subject.clear();
        }
        self.config = config;
        Ok(())
    }

    pub fn delete(self) -> Result<(), ApiError> {
        std::fs::remove_dir_all(&self.dir).map_err(ApiError::internal)
    }

    /// Stores a published message, unless a header condition rejects it
    pub fn publish(&mut self, msg: &Message, router: &dyn Router) -> Result<PubAck, ApiError> {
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
        let state = self.store.state();
        if let Some(expected) = header(headers, "Nats-Expected-Last-Sequence") {
            if expected.parse::<u64>().ok() != Some(state.last_seq) {
                return Err(ApiError::new(
                    400,
                    10071,
                    format!("wrong last sequence: {}", state.last_seq),
                ));
            }
        }
        if let Some(expected) = header(headers, "Nats-Expected-Last-Subject-Sequence") {
            let last = self.last_seq_for_subject(&msg.subject)?.unwrap_or(0);
            if expected.parse::<u64>().ok() != Some(last) {
                return Err(ApiError::new(
                    400,
                    10071,
                    format!("wrong last sequence: {last}"),
                ));
            }
        }
        if self.config.discards_new() {
            let full_msgs = self.config.max_msgs > 0 && state.msgs as i64 >= self.config.max_msgs;
            let full_bytes = self.config.max_bytes > 0
                && (state.bytes + msg.payload.len() as u64) as i64 > self.config.max_bytes;
            if full_msgs || full_bytes {
                return Err(ApiError::new(503, 10077, "maximum messages exceeded"));
            }
        }

        let seq = self.store.append(
            &msg.subject,
            msg.headers.as_deref(),
            &msg.payload,
            now_nanos(),
        )?;
        self.last_by_subject.insert(msg.subject.clone(), seq);
        if self.config.max_msgs_per_subject > 0 {
            let limit = self.config.max_msgs_per_subject as usize;
            let seqs = self.per_subject.entry(msg.subject.clone()).or_default();
            seqs.push_back(seq);
            while seqs.len() > limit {
                if let Some(old) = seqs.pop_front() {
                    self.store.delete(old)?;
                }
            }
        }
        if let Some(id) = msg_id {
            self.dedupe.insert(id.clone(), seq);
            self.dedupe_order.push_back((Instant::now(), id));
        }
        for consumer in self.consumers.values_mut() {
            consumer.on_append(seq, &msg.subject);
            consumer.pump(&self.name, &mut self.store, router)?;
        }
        Ok(PubAck {
            seq,
            duplicate: false,
        })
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

    pub fn last_seq_for_subject(&mut self, subject: &[u8]) -> Result<Option<u64>, ApiError> {
        Ok(self.last_for_subject(subject)?.map(|m| m.seq))
    }

    pub fn last_for_subject(&mut self, subject: &[u8]) -> Result<Option<StoredMessage>, ApiError> {
        let Some(&seq) = self.last_by_subject.get(subject) else {
            return Ok(None);
        };
        if let Some(msg) = self.store.get(seq)? {
            return Ok(Some(msg));
        }
        // The newest message on this subject was removed; look further back.
        let found = self.store.last_for_subject(subject)?;
        match &found {
            Some(msg) => {
                self.last_by_subject
                    .insert(Bytes::copy_from_slice(subject), msg.seq);
            }
            None => {
                self.last_by_subject.remove(subject);
            }
        }
        Ok(found)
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

    pub fn purge(&mut self, filter: Option<&str>) -> Result<u64, ApiError> {
        let purged = match filter {
            None => {
                self.last_by_subject.clear();
                self.per_subject.clear();
                self.store.purge()?
            }
            Some(filter) => {
                let mut purged = 0;
                let mut seq = 0;
                while let Some(msg) = self.store.next_from(seq + 1)? {
                    seq = msg.seq;
                    if subject_matches(filter.as_bytes(), &msg.subject) && self.store.delete(seq)? {
                        purged += 1;
                    }
                }
                self.last_by_subject
                    .retain(|s, _| !subject_matches(filter.as_bytes(), s));
                self.per_subject
                    .retain(|s, _| !subject_matches(filter.as_bytes(), s));
                purged
            }
        };
        for consumer in self.consumers.values_mut() {
            consumer.on_purge(&mut self.store)?;
        }
        Ok(purged)
    }

    pub fn delete_message(&mut self, seq: u64) -> Result<bool, ApiError> {
        Ok(self.store.delete(seq)?)
    }

    pub fn add_consumer(&mut self, config: ConsumerConfig) -> Result<&Consumer, ApiError> {
        let name = config.name.clone().unwrap_or_default();
        if let Some(existing) = self.consumers.get_mut(&name) {
            existing.update(config, &mut self.store)?;
        } else {
            let max = self.config.max_consumers;
            if max > 0 && self.consumers.len() as i64 >= max {
                return Err(ApiError::new(400, 10026, "maximum consumers limit reached"));
            }
            let consumer = Consumer::create(config, &mut self.store)?;
            self.consumers.insert(name.clone(), consumer);
        }
        let consumer = self
            .consumers
            .get_mut(&name)
            .ok_or_else(ApiError::consumer_not_found)?;
        consumer.save(&self.dir.join("consumers"))?;
        Ok(consumer)
    }

    pub fn delete_consumer(&mut self, name: &str) -> Result<bool, ApiError> {
        let Some(consumer) = self.consumers.remove(name) else {
            return Ok(false);
        };
        if consumer.config.is_durable() {
            let path = self.dir.join("consumers").join(format!("{name}.json"));
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(ApiError::internal(e));
                }
            }
        }
        Ok(true)
    }

    /// Handles an ack; `confirm` asks for the new state to be on disk first
    pub fn ack(
        &mut self,
        consumer: &str,
        seq: u64,
        payload: &[u8],
        confirm: bool,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        let Some(c) = self.consumers.get_mut(consumer) else {
            return Ok(());
        };
        let acked = c.ack(seq, payload);
        if confirm {
            c.save(&self.dir.join("consumers"))?;
        }
        if self.config.is_work_queue() {
            for seq in &acked {
                self.store.delete(*seq)?;
            }
        }
        if let Some(c) = self.consumers.get_mut(consumer) {
            c.pump(&self.name, &mut self.store, router)?;
        }
        Ok(())
    }

    pub fn tick(&mut self, router: &dyn Router) -> Result<(), ApiError> {
        if self.config.max_age > 0 {
            self.store.expire(now_nanos())?;
        }
        let consumer_dir = self.dir.join("consumers");
        for c in self.consumers.values_mut() {
            c.tick(&self.name, &mut self.store, router)?;
            if c.wants_save() {
                c.save(&consumer_dir)?;
            }
        }
        self.consumers.retain(|_, c| !c.is_abandoned());
        Ok(())
    }

    /// Writes everything to disk, for a clean shutdown
    pub fn flush(&mut self) -> Result<(), ApiError> {
        self.store.sync()?;
        let consumer_dir = self.dir.join("consumers");
        for c in self.consumers.values_mut() {
            c.save(&consumer_dir)?;
        }
        Ok(())
    }

    pub fn info(&mut self) -> Result<Value, ApiError> {
        let state = self.store.state();
        let first_ts = self.store.next_from(state.first_seq)?.map(|m| m.timestamp);
        let last_ts = self.store.get(state.last_seq)?.map(|m| m.timestamp);
        Ok(json!({
            "config": self.config,
            "created": rfc3339(self.created),
            "state": {
                "messages": state.msgs,
                "bytes": state.bytes,
                "first_seq": state.first_seq,
                "first_ts": rfc3339(first_ts.unwrap_or(i64::MIN)),
                "last_seq": state.last_seq,
                "last_ts": rfc3339(last_ts.unwrap_or(i64::MIN)),
                "num_subjects": self.last_by_subject.len(),
                "consumer_count": self.consumers.len(),
            },
            "ts": rfc3339(now_nanos()),
        }))
    }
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
        std::fs::create_dir_all(parent).map_err(ApiError::internal)?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(ApiError::internal)?;
    tedge_utils::fs::atomically_write_file_sync(path, json.as_slice()).map_err(ApiError::internal)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Utf8Path) -> Result<T, ApiError> {
    let data = std::fs::read(path).map_err(ApiError::internal)?;
    serde_json::from_slice(&data).map_err(|e| ApiError::internal(format!("{path}: {e}")))
}
