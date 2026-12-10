//! A consumer of one stream: what it has delivered, what awaits an ack, and
//! who is waiting for messages
//!
//! Pull consumers deliver to the reply subject of each waiting
//! `CONSUMER.MSG.NEXT` request; push consumers deliver to their
//! `deliver_subject` while someone is subscribed to it.

use super::api::header_lines;
use super::api::nanos;
use super::api::parse_rfc3339;
use super::api::rfc3339;
use super::api::status_headers;
use super::api::subject_matches;
use super::api::ApiError;
use super::api::ConsumerConfig;
use super::api::PullRequest;
use super::Router;
use crate::protocol::Message;
use crate::store::now_nanos;
use crate::store::ConsumerState;
use crate::store::StoredMessage;
use crate::store::StreamStore;
use bytes::Bytes;
use camino::Utf8Path;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

/// How often unsaved ack progress of a durable consumer is written
const SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// What is saved of a durable consumer
#[derive(Serialize, Deserialize)]
pub(super) struct SavedConsumer {
    pub config: ConsumerConfig,
    pub created: i64,
    pub state: ConsumerState,
    /// Consumer sequence of the last delivery
    pub dseq: u64,
    /// Next stream sequence to look at
    pub next_seq: u64,
    /// Messages still to deliver before `next_seq`, for `last_per_subject`
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub initial: VecDeque<u64>,
}

struct Delivery {
    dseq: u64,
    at: Instant,
}

struct Waiting {
    reply: Bytes,
    remaining: u64,
    expires: Option<Instant>,
    heartbeat: Option<Duration>,
    last_heartbeat: Instant,
    no_wait: bool,
}

enum Source {
    Redelivery,
    Initial,
    New,
}

pub(super) struct Consumer {
    pub name: String,
    pub config: ConsumerConfig,
    pub created: i64,
    filters: Vec<Bytes>,
    state: ConsumerState,
    dseq: u64,
    deliveries: HashMap<u64, Delivery>,
    next_seq: u64,
    /// Messages to deliver before `next_seq`, for `last_per_subject`
    initial: VecDeque<u64>,
    /// Matching messages at or after `next_seq`; kept only for filtered consumers
    filtered_pending: u64,
    waiting: VecDeque<Waiting>,
    last_active: Instant,
    last_heartbeat: Instant,
    unsaved: bool,
    last_save: Instant,
    /// Messages this consumer finished with (acknowledged, or delivered
    /// without acks), for streams whose retention removes them; `None`
    /// when the stream keeps messages by limits only
    released: Option<Vec<u64>>,
}

impl Consumer {
    pub fn create(config: ConsumerConfig, store: &mut StreamStore) -> Result<Self, ApiError> {
        let now = Instant::now();
        let mut consumer = Consumer {
            name: config.name.clone().unwrap_or_default(),
            filters: config.filters(),
            config,
            created: now_nanos(),
            state: ConsumerState::default(),
            dseq: 0,
            deliveries: HashMap::new(),
            next_seq: 1,
            initial: VecDeque::new(),
            filtered_pending: 0,
            waiting: VecDeque::new(),
            last_active: now,
            last_heartbeat: now,
            unsaved: true,
            last_save: now,
            released: None,
        };
        consumer.start(store)?;
        Ok(consumer)
    }

    pub fn restore(saved: SavedConsumer, store: &mut StreamStore) -> Result<Self, ApiError> {
        let now = Instant::now();
        let first_seq = store.state().first_seq;
        let mut initial = saved.initial;
        initial.retain(|seq| *seq >= first_seq);
        let mut consumer = Consumer {
            name: saved.config.name.clone().unwrap_or_default(),
            filters: saved.config.filters(),
            config: saved.config,
            created: saved.created,
            state: saved.state,
            dseq: saved.dseq,
            deliveries: HashMap::new(),
            next_seq: saved.next_seq.max(first_seq),
            initial,
            filtered_pending: 0,
            waiting: VecDeque::new(),
            last_active: now,
            last_heartbeat: now,
            unsaved: false,
            last_save: now,
            released: None,
        };
        consumer.state.skip_to(first_seq);
        consumer.count_filtered_pending(store)?;
        Ok(consumer)
    }

    pub fn saved(&self) -> SavedConsumer {
        SavedConsumer {
            config: self.config.clone(),
            created: self.created,
            state: self.state.clone(),
            dseq: self.dseq,
            next_seq: self.next_seq,
            initial: self.initial.clone(),
        }
    }

    pub fn save(&mut self, dir: &Utf8Path) -> Result<(), ApiError> {
        if !self.config.is_durable() {
            return Ok(());
        }
        std::fs::create_dir_all(dir).map_err(ApiError::internal)?;
        let json = serde_json::to_vec(&self.saved()).map_err(ApiError::internal)?;
        tedge_utils::fs::atomically_write_file_sync(
            dir.join(format!("{}.json", self.name)),
            json.as_slice(),
        )
        .map_err(ApiError::internal)?;
        self.unsaved = false;
        self.last_save = Instant::now();
        Ok(())
    }

    /// Changes settings that can change on a live consumer; delivery position is kept
    ///
    /// Like nats-server, refuses to change where the consumer starts, how it
    /// is acknowledged, or whether it is a push or a pull consumer.
    pub fn update(
        &mut self,
        config: ConsumerConfig,
        store: &mut StreamStore,
    ) -> Result<(), ApiError> {
        let old = &self.config;
        let fixed = [
            (
                old.deliver_policy != config.deliver_policy,
                "deliver policy",
            ),
            (old.opt_start_seq != config.opt_start_seq, "start sequence"),
            (old.opt_start_time != config.opt_start_time, "start time"),
            (old.ack_policy != config.ack_policy, "ack policy"),
        ];
        if let Some((_, what)) = fixed.iter().find(|(changed, _)| *changed) {
            return Err(ApiError::new(
                500,
                10012,
                format!("{what} can not be updated"),
            ));
        }
        match (&old.deliver_subject, &config.deliver_subject) {
            (Some(_), None) => {
                return Err(ApiError::new(
                    500,
                    10012,
                    "can not update push consumer to pull based",
                ))
            }
            (None, Some(_)) => {
                return Err(ApiError::new(
                    500,
                    10012,
                    "can not update pull consumer to push based",
                ))
            }
            _ => {}
        }
        let filters = config.filters();
        self.config = config;
        self.unsaved = true;
        if filters != self.filters {
            self.filters = filters;
            let mut initial = std::mem::take(&mut self.initial);
            for seq in initial.drain(..) {
                if store.get(seq)?.is_some_and(|msg| self.wants(&msg.subject)) {
                    self.initial.push_back(seq);
                }
            }
            self.count_filtered_pending(store)?;
        }
        Ok(())
    }

    /// Positions a new consumer according to its deliver policy
    fn start(&mut self, store: &mut StreamStore) -> Result<(), ApiError> {
        let state = store.state();
        self.next_seq = match self.config.deliver_policy.as_str() {
            "all" | "" => state.first_seq,
            "new" => state.last_seq + 1,
            "by_start_sequence" => self.config.opt_start_seq.max(state.first_seq),
            "by_start_time" => {
                let time = self
                    .config
                    .opt_start_time
                    .as_deref()
                    .and_then(parse_rfc3339)
                    .ok_or_else(|| ApiError::bad_request("opt_start_time is required"))?;
                store.seq_at_time(time)?.unwrap_or(state.last_seq + 1)
            }
            "last" => {
                let mut seq = state.last_seq;
                loop {
                    if seq < state.first_seq || seq == 0 {
                        break state.last_seq + 1;
                    }
                    if let Some(msg) = store.get(seq)? {
                        if self.wants(&msg.subject) {
                            break seq;
                        }
                    }
                    seq -= 1;
                }
            }
            "last_per_subject" => {
                let mut last: HashMap<Bytes, u64> = HashMap::new();
                let mut seq = state.first_seq;
                while let Some(msg) = store.next_from(seq)? {
                    seq = msg.seq + 1;
                    if self.wants(&msg.subject) {
                        last.insert(msg.subject, msg.seq);
                    }
                }
                let mut seqs: Vec<u64> = last.into_values().collect();
                seqs.sort_unstable();
                self.initial = seqs.into();
                state.last_seq + 1
            }
            other => return Err(ApiError::bad_request(format!("deliver policy {other}"))),
        };
        self.state.delivered = self.next_seq - 1;
        self.state.ack_floor = self.next_seq - 1;
        self.count_filtered_pending(store)
    }

    fn count_filtered_pending(&mut self, store: &mut StreamStore) -> Result<(), ApiError> {
        self.filtered_pending = 0;
        if self.filters.is_empty() {
            return Ok(());
        }
        let mut seq = self.next_seq;
        while let Some(msg) = store.next_from(seq)? {
            seq = msg.seq + 1;
            if self.wants(&msg.subject) {
                self.filtered_pending += 1;
            }
        }
        Ok(())
    }

    pub fn wants(&self, subject: &[u8]) -> bool {
        self.filters.is_empty() || self.filters.iter().any(|f| subject_matches(f, subject))
    }

    /// Whether this consumer still has to deliver the message, or have it
    /// acknowledged: what keeps a message in an interest stream
    pub fn needs(&self, seq: u64, subject: &[u8]) -> bool {
        self.wants(subject)
            && (seq >= self.next_seq
                || self.state.pending.contains_key(&seq)
                || self.initial.contains(&seq))
    }

    /// Records the messages this consumer finishes with, or stops doing so
    pub fn track_releases(&mut self, on: bool) {
        match (on, &self.released) {
            (true, None) => self.released = Some(Vec::new()),
            (false, Some(_)) => self.released = None,
            _ => {}
        }
    }

    /// The messages finished with since the last call
    pub fn take_released(&mut self) -> Vec<u64> {
        self.released
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    fn release(&mut self, seq: u64) {
        if let Some(released) = &mut self.released {
            released.push(seq);
        }
    }

    /// Messages not yet delivered
    pub fn num_pending(&self, store: &StreamStore) -> u64 {
        let initial = self.initial.len() as u64;
        if !self.filters.is_empty() {
            return initial + self.filtered_pending;
        }
        let state = store.state();
        let from = self.next_seq.max(state.first_seq);
        initial + (state.last_seq + 1).saturating_sub(from)
    }

    /// A message was appended to the stream
    pub fn on_append(&mut self, seq: u64, subject: &[u8]) {
        if seq >= self.next_seq && !self.filters.is_empty() && self.wants(subject) {
            self.filtered_pending += 1;
        }
    }

    /// The stream dropped every message before `first_seq`
    pub fn on_purge(&mut self, store: &mut StreamStore) -> Result<(), ApiError> {
        let first = store.state().first_seq;
        self.state.skip_to(first);
        self.deliveries.retain(|seq, _| *seq >= first);
        self.initial.retain(|seq| *seq >= first);
        self.next_seq = self.next_seq.max(first);
        self.unsaved = true;
        self.count_filtered_pending(store)
    }

    pub fn add_pull(&mut self, reply: Bytes, request: PullRequest) {
        let now = Instant::now();
        self.last_active = now;
        self.waiting.push_back(Waiting {
            reply,
            remaining: request.batch.max(1),
            expires: nanos(request.expires).map(|d| now + d),
            heartbeat: nanos(request.idle_heartbeat),
            last_heartbeat: now,
            no_wait: request.no_wait,
        });
    }

    /// Delivers whatever can be delivered now
    pub fn pump(
        &mut self,
        stream: &str,
        store: &mut StreamStore,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        let now = Instant::now();
        loop {
            let target = match &self.config.deliver_subject {
                Some(subject) => {
                    if !router.has_interest(subject.as_bytes()) {
                        break;
                    }
                    Bytes::from(subject.clone())
                }
                None => match self.waiting.front() {
                    Some(w) => w.reply.clone(),
                    None => break,
                },
            };
            let Some((msg, source)) = self.next_message(store, now)? else {
                break;
            };
            let delivered = self.deliver_to(stream, store, &target, &msg, &source, router, now);
            if self.config.deliver_subject.is_some() {
                if !delivered {
                    break;
                }
            } else if delivered {
                // Take turns between the waiting requests, as nats-server
                // does, so that readers sharing a consumer share the work.
                if let Some(mut w) = self.waiting.pop_front() {
                    w.remaining -= 1;
                    if w.remaining > 0 {
                        self.waiting.push_back(w);
                    }
                }
            } else {
                // Nobody is listening on this request's reply subject any more.
                self.waiting.pop_front();
            }
        }
        self.finish_no_wait(store, router);
        Ok(())
    }

    /// Answers `no_wait` requests that could not be filled right away
    fn finish_no_wait(&mut self, store: &StreamStore, router: &dyn Router) {
        let pending = self.num_pending(store);
        self.waiting.retain(|w| {
            if !w.no_wait {
                return true;
            }
            router.route(&w.reply, status(&w.reply, "404 No Messages", pending));
            false
        });
    }

    fn next_message(
        &mut self,
        store: &mut StreamStore,
        now: Instant,
    ) -> Result<Option<(StoredMessage, Source)>, ApiError> {
        if self.config.acks() {
            if let Some(msg) = self.next_redelivery(store, now)? {
                return Ok(Some((msg, Source::Redelivery)));
            }
            let max = self.config.max_ack_pending;
            if max > 0 && self.state.pending.len() as i64 >= max {
                return Ok(None);
            }
        }
        while let Some(&seq) = self.initial.front() {
            match store.get(seq)? {
                Some(msg) => return Ok(Some((msg, Source::Initial))),
                None => {
                    self.initial.pop_front();
                }
            }
        }
        while let Some(msg) = store.next_from(self.next_seq)? {
            if self.wants(&msg.subject) {
                return Ok(Some((msg, Source::New)));
            }
            self.next_seq = msg.seq + 1;
        }
        Ok(None)
    }

    fn next_redelivery(
        &mut self,
        store: &mut StreamStore,
        now: Instant,
    ) -> Result<Option<StoredMessage>, ApiError> {
        let wait = nanos(self.config.ack_wait).unwrap_or(Duration::from_secs(30));
        let due: Vec<u64> = self
            .state
            .pending
            .keys()
            .copied()
            .filter(|seq| {
                self.deliveries
                    .get(seq)
                    .is_none_or(|d| now.duration_since(d.at) >= wait)
            })
            .collect();
        for seq in due {
            let count = self.state.pending.get(&seq).copied().unwrap_or(0);
            let max = self.config.max_deliver;
            if let Some(msg) = store.get(seq)? {
                if max <= 0 || i64::from(count) < max {
                    return Ok(Some(msg));
                }
            }
            // Out of delivery attempts, or no longer stored: stop tracking it.
            self.state.ack(seq);
            self.deliveries.remove(&seq);
            self.unsaved = true;
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_to(
        &mut self,
        stream: &str,
        store: &StreamStore,
        target: &Bytes,
        msg: &StoredMessage,
        source: &Source,
        router: &dyn Router,
        now: Instant,
    ) -> bool {
        let (count, dseq) = match source {
            Source::Redelivery => {
                let count = self.state.pending.get(&msg.seq).copied().unwrap_or(0) + 1;
                let dseq = self
                    .deliveries
                    .get(&msg.seq)
                    .map_or(self.dseq + 1, |d| d.dseq);
                (count, dseq)
            }
            Source::Initial | Source::New => (1, self.dseq + 1),
        };
        let pending_after = match source {
            Source::Redelivery => self.num_pending(store),
            Source::Initial | Source::New => self.num_pending(store).saturating_sub(1),
        };
        // Built by hand: this runs for every delivered message.
        let mut ack = String::with_capacity(stream.len() + self.name.len() + 80);
        ack.push_str("$JS.ACK.");
        ack.push_str(stream);
        ack.push('.');
        ack.push_str(&self.name);
        for n in [
            u64::from(count),
            msg.seq,
            dseq,
            msg.timestamp.max(0) as u64,
            pending_after,
        ] {
            ack.push('.');
            push_decimal(&mut ack, n);
        }
        let (headers, payload) = if self.config.headers_only {
            let mut h = b"NATS/1.0\r\n".to_vec();
            if let Some(orig) = &msg.headers {
                h.extend_from_slice(header_lines(orig));
            }
            h.extend_from_slice(format!("Nats-Msg-Size: {}\r\n\r\n", msg.payload.len()).as_bytes());
            (Some(Bytes::from(h)), Bytes::new())
        } else {
            (msg.headers.clone(), msg.payload.clone())
        };
        let out = Message {
            subject: msg.subject.clone(),
            reply: Some(Bytes::from(ack)),
            headers,
            payload,
        };
        if router.route(target, out) == 0 {
            return false;
        }

        match source {
            Source::Redelivery => {}
            Source::Initial => {
                self.initial.pop_front();
                self.dseq = dseq;
            }
            Source::New => {
                self.next_seq = msg.seq + 1;
                if !self.filters.is_empty() {
                    self.filtered_pending = self.filtered_pending.saturating_sub(1);
                }
                self.dseq = dseq;
            }
        }
        if self.config.acks() {
            self.state.deliver(msg.seq);
            self.deliveries.insert(msg.seq, Delivery { dseq, at: now });
        } else {
            self.state.delivered = self.state.delivered.max(msg.seq);
            self.state.ack_floor = self.state.delivered;
            self.release(msg.seq);
        }
        self.unsaved = true;
        self.last_active = now;
        self.last_heartbeat = now;
        true
    }

    /// Handles a message sent to the ack subject of a delivery
    pub fn ack(&mut self, seq: u64, payload: &[u8]) -> Vec<u64> {
        let now = Instant::now();
        self.last_active = now;
        let kind = payload.split(|b| *b == b' ').next().unwrap_or_default();
        match kind {
            b"-NAK" => {
                if let Some(d) = self.deliveries.get_mut(&seq) {
                    let wait = nanos(self.config.ack_wait).unwrap_or_default();
                    d.at = now.checked_sub(wait).unwrap_or(d.at);
                }
                Vec::new()
            }
            b"+WPI" => {
                if let Some(d) = self.deliveries.get_mut(&seq) {
                    d.at = now;
                }
                Vec::new()
            }
            // +ACK, an empty ack, +NXT and +TERM all finish the message.
            _ => {
                let seqs: Vec<u64> = if self.config.ack_policy == "all" {
                    self.state.pending.range(..=seq).map(|(s, _)| *s).collect()
                } else {
                    vec![seq]
                };
                let acked: Vec<u64> = seqs.into_iter().filter(|s| self.state.ack(*s)).collect();
                for s in &acked {
                    self.deliveries.remove(s);
                    self.release(*s);
                }
                self.unsaved |= !acked.is_empty();
                acked
            }
        }
    }

    /// Timers: expiring pull requests, heartbeats, redeliveries
    pub fn tick(
        &mut self,
        stream: &str,
        store: &mut StreamStore,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        let now = Instant::now();
        let pending = self.num_pending(store);
        self.waiting.retain(|w| {
            if w.expires.is_some_and(|e| now >= e) {
                router.route(&w.reply, status(&w.reply, "408 Request Timeout", pending));
                return false;
            }
            true
        });
        for w in &mut self.waiting {
            if let Some(hb) = w.heartbeat {
                if now.duration_since(w.last_heartbeat) >= hb {
                    w.last_heartbeat = now;
                    router.route(&w.reply, status(&w.reply, "100 Idle Heartbeat", pending));
                }
            }
        }
        if let (Some(subject), Some(hb)) = (
            &self.config.deliver_subject,
            nanos(self.config.idle_heartbeat),
        ) {
            if router.has_interest(subject.as_bytes()) {
                self.last_active = now;
                if now.duration_since(self.last_heartbeat) >= hb {
                    self.last_heartbeat = now;
                    let headers = status_headers(
                        "100 Idle Heartbeat",
                        &[
                            ("Nats-Last-Consumer", self.dseq.to_string()),
                            ("Nats-Last-Stream", self.state.delivered.to_string()),
                        ],
                    );
                    router.route(
                        subject.as_bytes(),
                        Message {
                            subject: Bytes::from(subject.clone()),
                            reply: None,
                            headers: Some(headers),
                            payload: Bytes::new(),
                        },
                    );
                }
            }
        }
        if !self.waiting.is_empty() {
            self.last_active = now;
        }
        self.pump(stream, store, router)
    }

    /// The consumer is being deleted: its waiting pull requests end
    pub fn on_delete(&mut self, router: &dyn Router) {
        for w in self.waiting.drain(..) {
            router.route(
                &w.reply,
                Message {
                    subject: w.reply.clone(),
                    reply: None,
                    headers: Some(status_headers("409 Consumer Deleted", &[])),
                    payload: Bytes::new(),
                },
            );
        }
    }

    /// An ephemeral consumer nobody has used for its inactive threshold
    pub fn is_abandoned(&self) -> bool {
        !self.config.is_durable()
            && self.waiting.is_empty()
            && nanos(self.config.inactive_threshold)
                .is_some_and(|t| self.last_active.elapsed() >= t)
    }

    pub fn wants_save(&self) -> bool {
        self.config.is_durable() && self.unsaved && self.last_save.elapsed() >= SAVE_INTERVAL
    }

    pub fn info(&self, stream: &str, store: &StreamStore) -> Value {
        let ack_floor_dseq = self
            .state
            .pending
            .keys()
            .filter_map(|seq| self.deliveries.get(seq).map(|d| d.dseq))
            .min()
            .map_or(self.dseq, |d| d - 1);
        json!({
            "stream_name": stream,
            "name": self.name,
            "created": rfc3339(self.created),
            "config": self.config,
            "delivered": {"consumer_seq": self.dseq, "stream_seq": self.state.delivered},
            "ack_floor": {"consumer_seq": ack_floor_dseq, "stream_seq": self.state.ack_floor},
            "num_ack_pending": self.state.pending.len(),
            "num_redelivered": self.state.pending.values().filter(|c| **c > 1).count(),
            "num_waiting": self.waiting.len(),
            "num_pending": self.num_pending(store),
            "ts": rfc3339(now_nanos()),
        })
    }
}

fn push_decimal(out: &mut String, mut n: u64) {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for d in &digits[i..] {
        out.push(char::from(*d));
    }
}

fn status(reply: &Bytes, status: &str, pending: u64) -> Message {
    Message {
        subject: reply.clone(),
        reply: None,
        headers: Some(status_headers(
            status,
            &[
                ("Nats-Pending-Messages", pending.to_string()),
                ("Nats-Pending-Bytes", "0".to_string()),
            ],
        )),
        payload: Bytes::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_decimal_numbers() {
        let mut s = String::new();
        for n in [0, 7, 10, 1_765_280_000_123_456_789, u64::MAX] {
            s.clear();
            push_decimal(&mut s, n);
            assert_eq!(s, n.to_string());
        }
    }
}
