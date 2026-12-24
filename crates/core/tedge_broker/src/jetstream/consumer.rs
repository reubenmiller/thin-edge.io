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
use super::api::NakOptions;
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

/// Pull requests a consumer queues unless its `max_waiting` says otherwise
const DEFAULT_MAX_WAITING: usize = super::api::DEFAULT_MAX_WAITING as usize;

/// How often unsaved ack progress of a durable consumer is written. A crash
/// delivers the messages acknowledged since again; saving more often would
/// write to the flash all the time while a consumer is busy.
const SAVE_INTERVAL: Duration = Duration::from_secs(10);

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
    /// Consumer sequence of its first delivery
    dseq: u64,
    /// When it is delivered again without an ack; `None` for never
    due: Option<Instant>,
}

struct Waiting {
    reply: Bytes,
    remaining: u64,
    /// What is left of the request's `max_bytes`, if it set one
    max_bytes: Option<u64>,
    expires: Option<Instant>,
    heartbeat: Option<Duration>,
    last_heartbeat: Instant,
    no_wait: bool,
}

impl Waiting {
    /// A status that ends this request, with what it did not get
    fn status(&self, status: &str) -> Message {
        pull_status(
            &self.reply,
            status,
            self.remaining,
            self.max_bytes.unwrap_or_default(),
        )
    }
}

/// What happened to a delivery attempt
enum Delivered {
    /// Routed; the size counted against `max_bytes` and flow control
    Yes(u64),
    /// Nobody listens on the target subject
    NoInterest,
    /// Larger than the request's remaining `max_bytes`
    TooBig,
}

/// Flow control of a push consumer: how much was delivered since the
/// subscriber last answered, and the request it has not answered yet
#[derive(Default)]
struct FlowControl {
    pending_bytes: u64,
    /// Reply subject of the outstanding request, and `pending_bytes` when it was sent
    outstanding: Option<(String, u64)>,
    requests: u64,
}

/// Bytes delivered without an answer before a flow control request is sent
const FC_REQUEST_AT: u64 = 1024 * 1024;
/// Bytes delivered without an answer at which delivery stops
const FC_STALL_AT: u64 = 2 * 1024 * 1024;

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
    /// No delivery is due again before this, `None` for never: saves looking
    /// at every pending message for each one delivered
    redeliver_at: Option<Instant>,
    next_seq: u64,
    /// Messages to deliver before `next_seq`, for `last_per_subject`
    initial: VecDeque<u64>,
    /// Matching messages at or after `next_seq`; kept only for filtered consumers
    filtered_pending: u64,
    waiting: VecDeque<Waiting>,
    last_active: Instant,
    last_heartbeat: Instant,
    /// When a message was last delivered, and last acknowledged, since the start
    last_delivery: Option<i64>,
    last_ack: Option<i64>,
    unsaved: bool,
    last_save: Instant,
    flow: FlowControl,
    /// Whether someone listened on the deliver subject at the last look
    push_bound: bool,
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
            // Looks once, at what was pending before a restart.
            redeliver_at: Some(now),
            next_seq: 1,
            initial: VecDeque::new(),
            filtered_pending: 0,
            waiting: VecDeque::new(),
            last_active: now,
            last_heartbeat: now,
            last_delivery: None,
            last_ack: None,
            unsaved: true,
            last_save: now,
            flow: FlowControl::default(),
            push_bound: false,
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
            // Looks once, at what was pending before a restart.
            redeliver_at: Some(now),
            next_seq: saved.next_seq.max(first_seq),
            initial,
            filtered_pending: 0,
            waiting: VecDeque::new(),
            last_active: now,
            last_heartbeat: now,
            last_delivery: None,
            last_ack: None,
            unsaved: false,
            last_save: now,
            flow: FlowControl::default(),
            push_bound: false,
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
        crate::files::write_atomically(&dir.join(format!("{}.json", self.name)), &json)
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

    /// Queues a pull request, or answers it with the status that refuses it
    pub fn add_pull(&mut self, reply: Bytes, request: PullRequest, router: &dyn Router) {
        let now = Instant::now();
        self.last_active = now;
        let refuse = |status: String| {
            router.route(
                &reply,
                Message {
                    subject: reply.clone(),
                    reply: None,
                    headers: Some(status_headers(&status, &[])),
                    payload: Bytes::new(),
                },
            );
        };
        if self.config.deliver_subject.is_some() {
            return refuse("409 Consumer is push based".into());
        }
        let config = &self.config;
        if config.max_batch > 0 && request.batch as i64 > config.max_batch {
            return refuse(format!(
                "409 Exceeded MaxRequestBatch of {}",
                config.max_batch
            ));
        }
        if config.max_expires > 0 && request.expires > config.max_expires {
            return refuse(format!(
                "409 Exceeded MaxRequestExpires of {}",
                go_duration(config.max_expires)
            ));
        }
        if config.max_bytes > 0 && request.max_bytes as i64 > config.max_bytes {
            return refuse(format!(
                "409 Exceeded MaxRequestMaxBytes of {}",
                config.max_bytes
            ));
        }
        let max_waiting = if config.max_waiting > 0 {
            config.max_waiting as usize
        } else {
            DEFAULT_MAX_WAITING
        };
        if self.waiting.len() >= max_waiting {
            return refuse("409 Exceeded MaxWaiting".into());
        }
        // Without an expiry a request would wait forever; nats-server
        // gives it the consumer's maximum, if it has one.
        let expires = match (nanos(request.expires), nanos(self.config.max_expires)) {
            (None, Some(max)) if !request.no_wait => Some(max),
            (expires, _) => expires,
        };
        self.waiting.push_back(Waiting {
            reply,
            remaining: request.batch.max(1),
            max_bytes: (request.max_bytes > 0).then_some(request.max_bytes),
            // Beyond what an Instant can hold means never
            expires: expires.and_then(|d| now.checked_add(d)),
            heartbeat: nanos(request.idle_heartbeat),
            last_heartbeat: now,
            no_wait: request.no_wait,
        });
    }

    /// Whether `pause_until` is in the future
    pub fn is_paused(&self) -> bool {
        self.pause_remaining().is_some()
    }

    fn pause_remaining(&self) -> Option<i64> {
        let until = self.config.pause_until.as_deref().and_then(parse_rfc3339)?;
        let remaining = until - now_nanos();
        (remaining > 0).then_some(remaining)
    }

    /// Pauses the consumer until `until`, or resumes it
    pub fn pause(&mut self, until: Option<String>) -> Value {
        self.config.pause_until = until;
        self.unsaved = true;
        let mut reply = json!({
            "paused": self.is_paused(),
            "pause_until": self.config.pause_until.as_deref().unwrap_or("0001-01-01T00:00:00Z"),
        });
        if let Some(remaining) = self.pause_remaining() {
            reply["pause_remaining"] = json!(remaining);
        }
        reply
    }

    /// Delivers whatever can be delivered now
    pub fn pump(
        &mut self,
        stream: &str,
        store: &mut StreamStore,
        router: &dyn Router,
    ) -> Result<(), ApiError> {
        if self.is_paused() {
            return Ok(());
        }
        let now = Instant::now();
        loop {
            let (target, budget) = match &self.config.deliver_subject {
                Some(subject) => {
                    let bound = router.has_interest(subject.as_bytes());
                    if bound != self.push_bound {
                        // A new subscriber starts with a clean slate.
                        self.push_bound = bound;
                        self.flow = FlowControl::default();
                    }
                    if !bound || self.flow_stalled() {
                        break;
                    }
                    (Bytes::from(subject.clone()), None)
                }
                None => match self.waiting.front() {
                    Some(w) => (w.reply.clone(), w.max_bytes),
                    None => break,
                },
            };
            let Some((msg, source)) = self.next_message(store, now)? else {
                break;
            };
            let delivered =
                self.deliver_to(stream, store, &target, &msg, &source, budget, router, now);
            if self.config.deliver_subject.is_some() {
                match delivered {
                    Delivered::Yes(size) => self.after_push(stream, size, router),
                    Delivered::NoInterest | Delivered::TooBig => break,
                }
                continue;
            }
            match delivered {
                Delivered::Yes(size) => {
                    // Take turns between the waiting requests, as nats-server
                    // does, so that readers sharing a consumer share the work.
                    if let Some(mut w) = self.waiting.pop_front() {
                        w.remaining -= 1;
                        if let Some(left) = &mut w.max_bytes {
                            *left = left.saturating_sub(size);
                        }
                        if w.remaining > 0 {
                            self.waiting.push_back(w);
                        }
                    }
                }
                Delivered::TooBig => {
                    if let Some(w) = self.waiting.pop_front() {
                        router.route(&w.reply, w.status("409 Message Size Exceeds MaxBytes"));
                    }
                }
                Delivered::NoInterest => {
                    // Nobody is listening on this request's reply subject any more.
                    self.waiting.pop_front();
                }
            }
        }
        self.finish_no_wait(router);
        Ok(())
    }

    /// Counts a push delivery for flow control, asking the subscriber for
    /// an answer once enough is unanswered
    fn after_push(&mut self, stream: &str, size: u64, router: &dyn Router) {
        if !self.config.flow_control {
            return;
        }
        self.flow.pending_bytes += size;
        if self.flow.outstanding.is_some() || self.flow.pending_bytes < FC_REQUEST_AT {
            return;
        }
        let Some(subject) = &self.config.deliver_subject else {
            return;
        };
        self.flow.requests += 1;
        let reply = format!("$JS.FC.{stream}.{}.{}", self.name, self.flow.requests);
        router.route(
            subject.as_bytes(),
            Message {
                subject: Bytes::from(subject.clone()),
                reply: Some(Bytes::from(reply.clone())),
                headers: Some(status_headers("100 FlowControl Request", &[])),
                payload: Bytes::new(),
            },
        );
        self.flow.outstanding = Some((reply, self.flow.pending_bytes));
    }

    fn flow_stalled(&self) -> bool {
        self.config.flow_control && self.flow.pending_bytes >= FC_STALL_AT
    }

    /// The subscriber answered a flow control request
    pub fn flow_control_reply(&mut self, subject: &[u8]) {
        let answered = self
            .flow
            .outstanding
            .as_ref()
            .is_some_and(|(reply, _)| reply.as_bytes() == subject);
        if answered {
            if let Some((_, at)) = self.flow.outstanding.take() {
                self.flow.pending_bytes = self.flow.pending_bytes.saturating_sub(at);
            }
        }
    }

    /// Answers `no_wait` requests that could not be filled right away
    fn finish_no_wait(&mut self, router: &dyn Router) {
        self.waiting.retain(|w| {
            if !w.no_wait {
                return true;
            }
            // With an expiry, no_wait returns once something was delivered
            // or the time is up.
            if w.expires.is_some() {
                return true;
            }
            router.route(&w.reply, w.status("404 No Messages"));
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
        if self.redeliver_at.is_none_or(|at| now < at) {
            return Ok(None);
        }
        let due: Vec<u64> = self
            .state
            .pending
            .keys()
            .copied()
            .filter(|seq| {
                self.deliveries
                    .get(seq)
                    .is_none_or(|d| d.due.is_some_and(|due| now >= due))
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
        self.redeliver_at = self.deliveries.values().filter_map(|d| d.due).min();
        Ok(None)
    }

    /// Looks for redeliveries again at `due`, or earlier
    fn wake_at(&mut self, due: Option<Instant>) {
        self.redeliver_at = match (self.redeliver_at, due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_to(
        &mut self,
        stream: &str,
        store: &StreamStore,
        target: &Bytes,
        msg: &StoredMessage,
        source: &Source,
        budget: Option<u64>,
        router: &dyn Router,
        now: Instant,
    ) -> Delivered {
        // Every delivery takes a consumer sequence, a redelivery too.
        let dseq = self.dseq.saturating_add(1);
        let count = match source {
            Source::Redelivery => self.state.pending.get(&msg.seq).copied().unwrap_or(0) + 1,
            Source::Initial | Source::New => 1,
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
        let size = (msg.subject.len()
            + ack.len()
            + headers.as_ref().map_or(0, Bytes::len)
            + payload.len()) as u64;
        if budget.is_some_and(|left| size > left) {
            return Delivered::TooBig;
        }
        let out = Message {
            subject: msg.subject.clone(),
            reply: Some(Bytes::from(ack)),
            headers,
            payload,
        };
        if router.route(target, out) == 0 {
            return Delivered::NoInterest;
        }

        match source {
            Source::Redelivery => {}
            Source::Initial => {
                self.initial.pop_front();
            }
            Source::New => {
                self.next_seq = msg.seq + 1;
                if !self.filters.is_empty() {
                    self.filtered_pending = self.filtered_pending.saturating_sub(1);
                }
            }
        }
        self.dseq = dseq;
        self.last_delivery = Some(now_nanos());
        if self.config.acks() {
            self.state.deliver(msg.seq);
            let due = now.checked_add(self.config.ack_wait_of(count));
            self.deliveries
                .entry(msg.seq)
                .and_modify(|d| d.due = due)
                .or_insert(Delivery { dseq, due });
            self.wake_at(due);
        } else {
            self.state.delivered = self.state.delivered.max(msg.seq);
            self.state.ack_floor = self.state.delivered;
            self.release(msg.seq);
        }
        self.unsaved = true;
        self.last_active = now;
        self.last_heartbeat = now;
        Delivered::Yes(size)
    }

    /// Handles a message sent to the ack subject of a delivery
    pub fn ack(&mut self, seq: u64, payload: &[u8]) -> Vec<u64> {
        let now = Instant::now();
        self.last_active = now;
        let (kind, options) = match payload.iter().position(|b| *b == b' ') {
            Some(i) => (&payload[..i], &payload[i..]),
            None => (payload, &b""[..]),
        };
        match kind {
            b"-NAK" => {
                if let Some(d) = self.deliveries.get_mut(&seq) {
                    let options: NakOptions = serde_json::from_slice(options).unwrap_or_default();
                    let due = now.checked_add(nanos(options.delay).unwrap_or_default());
                    d.due = due;
                    self.wake_at(due);
                }
                Vec::new()
            }
            b"+WPI" => {
                if let Some(d) = self.deliveries.get_mut(&seq) {
                    let count = self.state.pending.get(&seq).copied().unwrap_or(1);
                    d.due = now.checked_add(self.config.ack_wait_of(count));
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
                if !acked.is_empty() {
                    self.unsaved = true;
                    self.last_ack = Some(now_nanos());
                }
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
        self.waiting.retain(|w| {
            if w.expires.is_some_and(|e| now >= e) {
                router.route(&w.reply, w.status("408 Request Timeout"));
                return false;
            }
            true
        });
        for w in &mut self.waiting {
            if let Some(hb) = w.heartbeat {
                if now.duration_since(w.last_heartbeat) >= hb {
                    w.last_heartbeat = now;
                    router.route(&w.reply, w.status("100 Idle Heartbeat"));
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
                    let mut extra = vec![
                        ("Nats-Last-Consumer", self.dseq.to_string()),
                        ("Nats-Last-Stream", self.state.delivered.to_string()),
                    ];
                    if self.flow_stalled() {
                        if let Some((reply, _)) = &self.flow.outstanding {
                            // Lets a subscriber that missed the request answer it.
                            extra.push(("Nats-Consumer-Stalled", reply.clone()));
                        }
                    }
                    let headers = status_headers("100 Idle Heartbeat", &extra);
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
        let mut info = json!({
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
        });
        for (key, time) in [
            ("delivered", self.last_delivery),
            ("ack_floor", self.last_ack),
        ] {
            if let Some(time) = time {
                info[key]["last_active"] = json!(rfc3339(time));
            }
        }
        if let Some(remaining) = self.pause_remaining() {
            info["paused"] = json!(true);
            info["pause_remaining"] = json!(remaining);
        }
        if self.config.deliver_subject.is_some() && self.push_bound {
            info["push_bound"] = json!(true);
        }
        info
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

/// A status for a pull request, with the messages and bytes it did not get
fn pull_status(reply: &Bytes, status: &str, messages: u64, bytes: u64) -> Message {
    Message {
        subject: reply.clone(),
        reply: None,
        headers: Some(status_headers(
            status,
            &[
                ("Nats-Pending-Messages", messages.to_string()),
                ("Nats-Pending-Bytes", bytes.to_string()),
            ],
        )),
        payload: Bytes::new(),
    }
}

/// A duration as Go's `time.Duration` prints it (`5s`, `1m30s`, `1.5s`,
/// `250ms`), as nats-server writes it in status descriptions
fn go_duration(nanos: i64) -> String {
    let n = nanos.unsigned_abs();
    let sign = if nanos < 0 { "-" } else { "" };
    if n == 0 {
        return "0s".into();
    }
    let frac = |value: u64, unit: u64, suffix: &str| {
        let whole = value / unit;
        let rest = value % unit;
        if rest == 0 {
            format!("{whole}{suffix}")
        } else {
            let digits = unit.to_string().len() - 1;
            let rest = format!("{rest:0digits$}");
            format!("{whole}.{}{suffix}", rest.trim_end_matches('0'))
        }
    };
    if n < 1_000 {
        return format!("{sign}{n}ns");
    }
    if n < 1_000_000 {
        return format!("{sign}{}", frac(n, 1_000, "µs"));
    }
    if n < 1_000_000_000 {
        return format!("{sign}{}", frac(n, 1_000_000, "ms"));
    }
    let hours = n / 3_600_000_000_000;
    let minutes = (n / 60_000_000_000) % 60;
    let seconds = frac(n % 60_000_000_000, 1_000_000_000, "s");
    match (hours, minutes) {
        (0, 0) => format!("{sign}{seconds}"),
        (0, m) => format!("{sign}{m}m{seconds}"),
        (h, m) => format!("{sign}{h}h{m}m{seconds}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_as_go_does() {
        for (nanos, text) in [
            (0, "0s"),
            (5_000_000_000, "5s"),
            (1_500_000_000, "1.5s"),
            (90_000_000_000, "1m30s"),
            (3_600_000_000_000, "1h0m0s"),
            (250_000_000, "250ms"),
            (1_500, "1.5µs"),
        ] {
            assert_eq!(go_duration(nanos), text);
        }
    }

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
