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
use super::api::PurgeRequest;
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
    /// `Nats-Msg-Id` of the last message, for `Nats-Expected-Last-Msg-Id`
    last_msg_id: Option<String>,
    pub consumers: BTreeMap<String, Consumer>,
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
            last_msg_id: None,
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
        let tracks_subjects =
            saved.config.max_msgs_per_subject > 0 || saved.config.allow_rollup_hdrs;
        let mut last_msg_id = None;
        let mut seq = 0;
        while let Some(msg) = store.next_from(seq + 1)? {
            seq = msg.seq;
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
            let subject = msg.subject;
            if tracks_subjects {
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
                    Ok(mut consumer) => {
                        consumer.track_releases(
                            saved.config.is_work_queue() || saved.config.is_interest(),
                        );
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
            last_msg_id,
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
        let tracked = self.tracks_subjects();
        let lowered = config.max_msgs_per_subject > 0
            && (self.config.max_msgs_per_subject <= 0
                || config.max_msgs_per_subject < self.config.max_msgs_per_subject);
        self.config = config;
        if !self.tracks_subjects() {
            self.per_subject.clear();
        } else if !tracked {
            let mut seq = 0;
            while let Some(msg) = self.store.next_from(seq + 1)? {
                seq = msg.seq;
                self.per_subject
                    .entry(msg.subject)
                    .or_default()
                    .push_back(seq);
            }
        }
        if lowered {
            // A lower per-subject limit applies to what is stored already.
            let limit = self.config.max_msgs_per_subject as usize;
            let subjects: Vec<Bytes> = self.per_subject.keys().cloned().collect();
            for subject in subjects {
                self.trim_subject(&subject, limit)?;
            }
        }
        // New limits may have removed messages the consumers were to deliver.
        let releases = self.releases_messages();
        for consumer in self.consumers.values_mut() {
            consumer.track_releases(releases);
            consumer.on_purge(&mut self.store)?;
        }
        Ok(())
    }

    pub fn delete(self) -> Result<(), ApiError> {
        std::fs::remove_dir_all(&self.dir).map_err(ApiError::internal)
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
        let rollup = match header(headers, "Nats-Rollup") {
            None => None,
            Some(_) if !self.config.allow_rollup_hdrs => {
                return Err(ApiError::new(500, 10111, "rollup not permitted"))
            }
            Some(value) if value.eq_ignore_ascii_case("sub") => Some(Rollup::Subject),
            Some(value) if value.eq_ignore_ascii_case("all") => Some(Rollup::All),
            Some(value) => {
                return Err(ApiError::new(
                    500,
                    10111,
                    format!("rollup value invalid: {value:?}"),
                ))
            }
        };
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
                && self.live_count(subject) as i64 >= self.config.max_msgs_per_subject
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
            let seq = self.store.skip_msg(timestamp)?;
            return Ok(PubAck {
                seq,
                duplicate: false,
            });
        }

        let seq = self.store.append(subject, headers, payload, timestamp)?;
        self.last_by_subject.insert(subject.clone(), seq);
        if self.tracks_subjects() {
            self.per_subject
                .entry(subject.clone())
                .or_default()
                .push_back(seq);
        }
        match rollup {
            Some(Rollup::Subject) => {
                self.trim_subject(subject, 1)?;
            }
            Some(Rollup::All) => {
                self.store.purge_before(seq)?;
                self.per_subject.retain(|s, _| s == subject);
                if let Some(seqs) = self.per_subject.get_mut(subject) {
                    seqs.retain(|s| *s == seq);
                }
                self.last_by_subject.retain(|s, _| s == subject);
                for consumer in self.consumers.values_mut() {
                    consumer.on_purge(&mut self.store)?;
                }
            }
            None => {
                if self.config.max_msgs_per_subject > 0 {
                    self.trim_subject(subject, self.config.max_msgs_per_subject as usize)?;
                }
            }
        }
        for consumer in self.consumers.values_mut() {
            consumer.on_append(seq, subject);
            consumer.pump(&self.name, &mut self.store, router)?;
        }
        self.apply_retention()?;
        Ok(PubAck {
            seq,
            duplicate: false,
        })
    }

    /// Whether sequences are kept per subject, for per-subject limits and rollups
    fn tracks_subjects(&self) -> bool {
        self.config.max_msgs_per_subject > 0 || self.config.allow_rollup_hdrs
    }

    /// Stored messages on exactly this subject
    fn live_count(&mut self, subject: &[u8]) -> usize {
        let store = &self.store;
        match self.per_subject.get_mut(subject) {
            Some(seqs) => {
                seqs.retain(|s| store.contains(*s));
                seqs.len()
            }
            None => 0,
        }
    }

    /// Removes the oldest messages on `subject` beyond the newest `keep`
    fn trim_subject(&mut self, subject: &[u8], keep: usize) -> Result<u64, ApiError> {
        let Some(seqs) = self.per_subject.get_mut(subject) else {
            return Ok(0);
        };
        let mut removed = 0;
        if seqs.len() > keep {
            let store = &self.store;
            seqs.retain(|s| store.contains(*s));
            while seqs.len() > keep {
                if let Some(old) = seqs.pop_front() {
                    if self.store.delete(old)? {
                        removed += 1;
                    }
                }
            }
        }
        Ok(removed)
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

    /// Newest message on a subject matching `filter`, which may hold wildcards
    pub fn last_matching(&mut self, filter: &[u8]) -> Result<Option<StoredMessage>, ApiError> {
        let wildcard = filter.split(|b| *b == b'.').any(|t| t == b"*" || t == b">");
        if !wildcard {
            return self.last_for_subject(filter);
        }
        let state = self.store.state();
        let mut seq = state.last_seq;
        while seq >= state.first_seq && seq > 0 {
            if let Some(msg) = self.store.get(seq)? {
                if subject_matches(filter, &msg.subject) {
                    return Ok(Some(msg));
                }
            }
            seq -= 1;
        }
        Ok(None)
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
        let purged = match filter {
            None if request.keep == 0 => {
                let purged = if request.seq > 0 {
                    self.store.purge_before(request.seq)?
                } else {
                    self.store.purge()?
                };
                let store = &self.store;
                self.per_subject.retain(|_, seqs| {
                    seqs.retain(|s| store.contains(*s));
                    !seqs.is_empty()
                });
                self.last_by_subject.retain(|_, seq| store.contains(*seq));
                purged
            }
            None => {
                let state = self.store.state();
                // Keep the newest `keep` messages.
                let mut kept = 0;
                let mut cutoff = state.last_seq + 1;
                let mut seq = state.last_seq;
                while seq >= state.first_seq && seq > 0 && kept < request.keep {
                    if self.store.contains(seq) {
                        kept += 1;
                        cutoff = seq;
                    }
                    seq -= 1;
                }
                let purged = self.store.purge_before(cutoff)?;
                let store = &self.store;
                self.per_subject.retain(|_, seqs| {
                    seqs.retain(|s| store.contains(*s));
                    !seqs.is_empty()
                });
                self.last_by_subject.retain(|_, seq| store.contains(*seq));
                purged
            }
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
                let store = &self.store;
                self.per_subject.retain(|s, seqs| {
                    if subject_matches(filter.as_bytes(), s) {
                        seqs.retain(|s| store.contains(*s));
                    }
                    !seqs.is_empty()
                });
                let stale: Vec<Bytes> = self
                    .last_by_subject
                    .iter()
                    .filter(|(s, seq)| {
                        subject_matches(filter.as_bytes(), s) && !store.contains(**seq)
                    })
                    .map(|(s, _)| s.clone())
                    .collect();
                for subject in stale {
                    // The newest message is gone; an older one may remain.
                    self.last_for_subject(&subject)?;
                }
                purged
            }
        };
        for consumer in self.consumers.values_mut() {
            consumer.on_purge(&mut self.store)?;
        }
        Ok(purged)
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
        Ok(self.store.delete(seq)?)
    }

    pub fn add_consumer(&mut self, config: ConsumerConfig) -> Result<&Consumer, ApiError> {
        let name = config.name.clone().unwrap_or_default();
        if self.config.is_work_queue() {
            self.check_work_queue_consumer(&name, &config)?;
        }
        if let Some(existing) = self.consumers.get_mut(&name) {
            existing.update(config, &mut self.store)?;
        } else {
            let max = self.config.max_consumers;
            if max > 0 && self.consumers.len() as i64 >= max {
                return Err(ApiError::new(400, 10026, "maximum consumers limit reached"));
            }
            let mut consumer = Consumer::create(config, &mut self.store)?;
            consumer.track_releases(self.releases_messages());
            self.consumers.insert(name.clone(), consumer);
        }
        let consumer = self
            .consumers
            .get_mut(&name)
            .ok_or_else(ApiError::consumer_not_found)?;
        consumer.save(&self.dir.join("consumers"))?;
        Ok(consumer)
    }

    /// Whether consumers finishing with a message can remove it
    fn releases_messages(&self) -> bool {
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
        if consumer.config.is_durable() {
            let path = self.dir.join("consumers").join(format!("{name}.json"));
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(ApiError::internal(e));
                }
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
            c.pump(&self.name, &mut self.store, router)?;
        }
        self.apply_retention()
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
        c.ack(seq, payload);
        if confirm {
            c.save(&self.dir.join("consumers"))?;
        }
        self.apply_retention()?;
        self.pump_consumer(consumer, router)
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
        let before = self.consumers.len();
        self.consumers.retain(|_, c| !c.is_abandoned());
        if self.consumers.len() != before {
            self.drop_uninteresting()?;
        }
        self.apply_retention()
    }

    pub fn consumer_dir(&self) -> Utf8PathBuf {
        self.dir.join("consumers")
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
                "num_deleted": self.store.num_deleted(),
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
