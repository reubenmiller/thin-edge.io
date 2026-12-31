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
use super::api::AckKind;
use super::api::ApiError;
use super::api::ConsumerConfig;
use super::api::PullRequest;
use super::error_log::ErrorLog;
use super::subjects::SubjectIndex;
use super::Router;
use crate::protocol::Message;
use crate::store::now_nanos;
use crate::store::ConsumerState;
use crate::store::StoredMessage;
use crate::store::StreamStore;
use bytes::Bytes;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

/// Pull requests a consumer queues unless its `max_waiting` says otherwise
const DEFAULT_MAX_WAITING: usize = super::api::DEFAULT_MAX_WAITING as usize;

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
    /// When it was saved, in nanoseconds since the epoch
    #[serde(default)]
    pub saved_at: i64,
    /// Of the messages waiting for an ack
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub waits: BTreeMap<u64, SavedWait>,
}

/// A message waiting for an ack: the milliseconds from `saved_at` until it is
/// delivered again, and its consumer sequence
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct SavedWait(u64, u64);

struct Delivery {
    /// Consumer sequence of its first delivery; 0 if it is not known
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
    /// It got a message
    served: bool,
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

/// Most bytes delivered without an answer at which delivery stops. Half of
/// them are delivered before a flow control request is sent
const FC_STALL_AT: usize = 2 * 1024 * 1024;

/// [FC_STALL_AT], or half of what a client may have waiting before it is
/// disconnected if that is less
fn stall_at(router: &dyn Router) -> u64 {
    (router.limits().pending / 2).min(FC_STALL_AT) as u64
}

enum Source {
    Redelivery,
    Initial,
    New,
}

enum Next {
    Message(StoredMessage, Source),
    /// Too many messages wait for an ack
    Blocked,
    Empty,
}

pub(super) struct Consumer {
    pub name: String,
    pub config: ConsumerConfig,
    pub created: i64,
    filters: Vec<Bytes>,
    state: ConsumerState,
    dseq: u64,
    deliveries: HashMap<u64, Delivery>,
    /// The deliveries by when they are due, so that finding the next one does
    /// not take looking at all of them
    due: BTreeSet<(Instant, u64)>,
    next_seq: u64,
    /// Messages to deliver before `next_seq`, for `last_per_subject`
    initial: VecDeque<u64>,
    /// Messages in the stream at or after `next_seq` that it will deliver
    undelivered: u64,
    waiting: VecDeque<Waiting>,
    last_active: Instant,
    last_heartbeat: Instant,
    /// When a message was last delivered, and last acknowledged, since the start
    last_delivery: Option<i64>,
    last_ack: Option<i64>,
    unsaved: bool,
    /// The state to save once the store has synced up to a mark
    set_aside: Option<(u64, Vec<u8>)>,
    pub errors: ErrorLog,
    flow: FlowControl,
    /// Whether someone listened on the deliver subject at the last look
    push_bound: bool,
    /// Messages this consumer finished with (acknowledged, or delivered
    /// without acks), for streams whose retention removes them; `None`
    /// when the stream keeps messages by limits only
    released: Option<Vec<u64>>,
}

impl Consumer {
    pub fn create(
        config: ConsumerConfig,
        store: &mut StreamStore,
        subjects: &mut SubjectIndex,
    ) -> Result<Self, ApiError> {
        let mut consumer = Consumer::new(config, now_nanos());
        consumer.unsaved = true;
        consumer.start(store, subjects)?;
        Ok(consumer)
    }

    fn new(config: ConsumerConfig, created: i64) -> Self {
        let now = Instant::now();
        Consumer {
            name: config.name.clone().unwrap_or_default(),
            filters: config.filters(),
            config,
            created,
            state: ConsumerState::default(),
            dseq: 0,
            deliveries: HashMap::new(),
            due: BTreeSet::new(),
            next_seq: 1,
            initial: VecDeque::new(),
            undelivered: 0,
            waiting: VecDeque::new(),
            last_active: now,
            last_heartbeat: now,
            last_delivery: None,
            last_ack: None,
            unsaved: false,
            set_aside: None,
            errors: ErrorLog::default(),
            flow: FlowControl::default(),
            push_bound: false,
            released: None,
        }
    }

    /// A consumer as it was saved
    ///
    /// The stream may have lost its last messages in a power cut. Their
    /// sequences are used again, for messages that this consumer has yet to
    /// deliver, whatever it saved: then [`Self::is_unsaved`] says so, and it
    /// has to be saved before the stream takes messages.
    pub fn restore(
        saved: SavedConsumer,
        store: &mut StreamStore,
        subjects: &SubjectIndex,
    ) -> Result<Self, ApiError> {
        let mut consumer = Consumer::new(saved.config, saved.created);
        let stream = store.state();
        consumer.dseq = saved.dseq;
        consumer.next_seq = saved.next_seq;
        consumer.initial = saved.initial;
        consumer.state = saved.state;
        let last = stream.last_seq;
        let state = &mut consumer.state;
        if consumer.next_seq > last + 1 || state.delivered > last || state.ack_floor > last {
            consumer.next_seq = consumer.next_seq.min(last + 1);
            state.delivered = state.delivered.min(last);
            state.ack_floor = state.ack_floor.min(last);
            state.pending.retain(|seq, _| *seq <= last);
            consumer.initial.retain(|seq| *seq <= last);
            consumer.unsaved = true;
        }
        let (now, now_nanos) = (Instant::now(), now_nanos());
        // The clock may have been set back since
        let passed = now_nanos.saturating_sub(saved.saved_at).max(0) as u64 / 1_000_000;
        for seq in consumer.state.pending.keys() {
            let SavedWait(wait, dseq) = saved.waits.get(seq).copied().unwrap_or(SavedWait(0, 0));
            let due = now.checked_add(Duration::from_millis(wait.saturating_sub(passed)));
            consumer.deliveries.insert(*seq, Delivery { dseq, due });
            consumer.due.extend(due.map(|at| (at, *seq)));
        }
        consumer.forget_removed(store);
        consumer.count_undelivered(store, subjects)?;
        Ok(consumer)
    }

    fn saved(&self) -> SavedConsumer {
        let now = Instant::now();
        let wait = |d: &Delivery| match d.due {
            Some(at) => at.saturating_duration_since(now).as_millis() as u64,
            None => u64::MAX,
        };
        SavedConsumer {
            config: self.config.clone(),
            created: self.created,
            state: self.state.clone(),
            dseq: self.dseq,
            next_seq: self.next_seq,
            initial: self.initial.clone(),
            saved_at: now_nanos(),
            waits: self
                .deliveries
                .iter()
                .map(|(seq, d)| (*seq, SavedWait(wait(d), d.dseq)))
                .collect(),
        }
    }

    /// Whether its state is written to disk now and then. That of an
    /// ephemeral consumer is on a clean shutdown only: it spares the flash,
    /// and after a crash such a client creates another consumer anyway.
    pub fn is_unsaved(&self) -> bool {
        self.config.is_durable() && self.unsaved
    }

    /// Writes the state now. The stream may have to be synced before.
    pub fn save(&mut self, dir: &Utf8Path) -> Result<(), ApiError> {
        let json = serde_json::to_vec(&self.saved()).map_err(ApiError::internal)?;
        self.write(dir, &json)?;
        self.unsaved = false;
        self.set_aside = None;
        Ok(())
    }

    fn write(&self, dir: &Utf8Path, json: &[u8]) -> Result<(), ApiError> {
        crate::files::create_private_dir(dir).map_err(ApiError::internal)?;
        crate::files::write_atomically(&saved_path(dir, &self.name), json)
            .map_err(ApiError::internal)
    }

    /// Takes the state as it is now, to be saved once the store has synced up
    /// to `mark`; does nothing while an earlier one waits to be saved
    pub fn set_aside(&mut self, mark: u64) -> Result<(), ApiError> {
        if self.is_unsaved() && self.set_aside.is_none() {
            let json = serde_json::to_vec(&self.saved()).map_err(ApiError::internal)?;
            self.set_aside = Some((mark, json));
            self.unsaved = false;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn pending_acks(&self) -> Vec<u64> {
        self.state.pending.keys().copied().collect()
    }

    #[cfg(test)]
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// The mark that the state set aside waits for
    pub fn waits_for(&self) -> Option<u64> {
        self.set_aside.as_ref().map(|(mark, _)| *mark)
    }

    /// Saves the state that was set aside
    pub fn save_set_aside(&mut self, dir: &Utf8Path) -> Result<(), ApiError> {
        if let Some((mark, json)) = self.set_aside.take() {
            if let Err(e) = self.write(dir, &json) {
                self.set_aside = Some((mark, json));
                return Err(e);
            }
        }
        Ok(())
    }

    /// On a clean shutdown, everything written so far being synced: saves
    /// what is not saved yet, and ephemeral consumers too
    pub fn save_on_shutdown(&mut self, dir: &Utf8Path) -> Result<(), ApiError> {
        let in_memory = self.config.extra.get("mem_storage") == Some(&Value::Bool(true));
        let ephemeral = !self.config.is_durable() && !in_memory;
        if self.is_unsaved() || self.set_aside.is_some() || ephemeral {
            self.save(dir)?;
        }
        Ok(())
    }

    /// Changes settings that can change on a live consumer; delivery position is kept
    ///
    /// Like nats-server, refuses to change where the consumer starts, how it
    /// is acknowledged, or whether it is a push or a pull consumer.
    pub fn update(
        &mut self,
        mut config: ConsumerConfig,
        store: &mut StreamStore,
        subjects: &SubjectIndex,
    ) -> Result<(), ApiError> {
        // As nats-server: only CONSUMER.PAUSE changes it
        config.pause_until = self.config.pause_until.clone();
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
        if same_config(old, &config) {
            return Ok(());
        }
        let filters = config.filters();
        let old = std::mem::replace(&mut self.config, config);
        self.unsaved = true;
        self.shift_ack_waits(&old);
        if old.deliver_subject != self.config.deliver_subject {
            // Other subscribers, who answer for what they get only
            self.push_bound = false;
            self.flow = FlowControl::default();
        }
        if filters != self.filters {
            self.filters = filters;
            let mut initial = std::mem::take(&mut self.initial);
            for seq in initial.drain(..) {
                if store.get(seq)?.is_some_and(|msg| self.wants(&msg.subject)) {
                    self.initial.push_back(seq);
                }
            }
            self.count_undelivered(store, subjects)?;
        }
        Ok(())
    }

    /// Whether the consumer already is what `config` asks to create
    pub fn is_same(&self, config: &ConsumerConfig) -> bool {
        let mut config = config.clone();
        config.pause_until = self.config.pause_until.clone();
        same_config(&self.config, &config)
    }

    /// Applies a new `ack_wait` or `backoff` to the messages already waiting
    /// for an ack, counted from when they were delivered
    fn shift_ack_waits(&mut self, old: &ConsumerConfig) {
        if !self.config.acks()
            || (old.ack_wait == self.config.ack_wait && old.backoff == self.config.backoff)
        {
            return;
        }
        let now = Instant::now();
        for (seq, count) in &self.state.pending {
            let Some(d) = self.deliveries.get_mut(seq) else {
                continue;
            };
            let (before, after) = (old.ack_wait_of(*count), self.config.ack_wait_of(*count));
            if let Some(due) = d.due {
                self.due.remove(&(due, *seq));
                d.due = (due + after).checked_sub(before).or(Some(now));
            }
            self.due.extend(d.due.map(|at| (at, *seq)));
        }
    }

    /// Positions a new consumer according to its deliver policy
    fn start(
        &mut self,
        store: &mut StreamStore,
        subjects: &mut SubjectIndex,
    ) -> Result<(), ApiError> {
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
                let last = match self.filters.is_empty() {
                    true => store.prev_from(state.last_seq)?,
                    false => subjects.last_matching(store, &self.filters)?,
                };
                last.map_or(state.last_seq + 1, |msg| msg.seq)
            }
            "last_per_subject" => {
                let last = subjects.last_seqs(store, &self.filters, usize::MAX)?;
                self.initial = last.unwrap_or_default().into();
                state.last_seq + 1
            }
            other => return Err(ApiError::bad_request(format!("deliver policy {other}"))),
        };
        self.state.delivered = self.next_seq - 1;
        self.state.ack_floor = self.next_seq - 1;
        self.count_undelivered(store, subjects)
    }

    pub fn count_undelivered(
        &mut self,
        store: &mut StreamStore,
        subjects: &SubjectIndex,
    ) -> Result<(), ApiError> {
        self.undelivered = subjects.count_matching(store, &self.filters, self.next_seq)?;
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
    pub fn num_pending(&self) -> u64 {
        self.initial.len() as u64 + self.undelivered
    }

    /// A message was appended to the stream
    pub fn on_append(&mut self, seq: u64, subject: &[u8]) {
        if seq >= self.next_seq && self.wants(subject) {
            self.undelivered += 1;
        }
    }

    /// The removals this consumer has to know about: the messages from the
    /// first sequence on, with their subjects from the second on
    pub fn watches(&self) -> (u64, u64) {
        let pending = self.state.pending.keys().next().copied();
        let initial = self.initial.front().copied();
        let first = pending.into_iter().chain(initial).min();
        let subjects_from = match self.filters.is_empty() {
            true => u64::MAX,
            false => self.next_seq,
        };
        (first.unwrap_or(u64::MAX).min(self.next_seq), subjects_from)
    }

    /// The stream removed a message; `subject` is needed only if the consumer
    /// has filters and has not come to the message yet
    pub fn on_removed(&mut self, seq: u64, subject: Option<&[u8]>) {
        if seq >= self.next_seq {
            if self.filters.is_empty() || subject.is_some_and(|s| self.wants(s)) {
                self.undelivered = self.undelivered.saturating_sub(1);
            }
        } else if self.state.pending.contains_key(&seq) {
            self.settle(seq);
        } else if let Ok(i) = self.initial.binary_search(&seq) {
            self.initial.remove(i);
            self.unsaved = true;
        }
    }

    /// The stream removed any number of messages; [`Self::count_undelivered`]
    /// has to follow
    pub fn forget_removed(&mut self, store: &StreamStore) {
        let first = store.state().first_seq;
        let (next_seq, initial) = (self.next_seq, self.initial.len());
        self.next_seq = self.next_seq.max(first);
        self.initial.retain(|seq| store.contains(*seq));
        let gone: Vec<u64> = self
            .state
            .pending
            .keys()
            .copied()
            .filter(|seq| !store.contains(*seq))
            .collect();
        for seq in &gone {
            self.settle(*seq);
        }
        self.state.skip_to(first);
        if next_seq != self.next_seq || initial != self.initial.len() || !gone.is_empty() {
            self.unsaved = true;
        }
    }

    /// Stops waiting for an ack of the message; returns whether it did wait
    fn settle(&mut self, seq: u64) -> bool {
        if !self.state.ack(seq) {
            return false;
        }
        if let Some(due) = self.deliveries.remove(&seq).and_then(|d| d.due) {
            self.due.remove(&(due, seq));
        }
        self.unsaved = true;
        true
    }

    /// Sets when a message waiting for an ack is delivered again
    fn redeliver_in(&mut self, seq: u64, wait: Duration, now: Instant) {
        if let Some(d) = self.deliveries.get_mut(&seq) {
            if let Some(due) = d.due.take() {
                self.due.remove(&(due, seq));
            }
            // Beyond what an Instant can hold means never
            d.due = now.checked_add(wait);
            self.due.extend(d.due.map(|at| (at, seq)));
            self.unsaved = true;
        }
    }

    /// Queues a pull request, or answers it with the status that refuses it
    pub fn add_pull(&mut self, reply: Bytes, request: &[u8], router: &dyn Router) {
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
        let request = match PullRequest::parse(request) {
            Ok(request) => request,
            Err(e) => return refuse(format!("400 Bad Request - {e}")),
        };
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
            served: false,
        });
    }

    /// Whether `pause_until` is in the future
    pub fn is_paused(&self) -> bool {
        self.pause_remaining().is_some()
    }

    fn pause_remaining(&self) -> Option<i64> {
        let until = self.config.pause_until.as_deref().and_then(parse_rfc3339)?;
        let remaining = until.saturating_sub(now_nanos());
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
            self.finish_no_wait(false, router);
            return Ok(());
        }
        let now = Instant::now();
        let mut empty = false;
        loop {
            let (target, budget) = match &self.config.deliver_subject {
                Some(subject) => {
                    let bound = router.has_interest(subject.as_bytes());
                    if bound != self.push_bound {
                        // A new subscriber starts with a clean slate.
                        self.push_bound = bound;
                        self.flow = FlowControl::default();
                    }
                    if !bound || self.flow_stalled(router) {
                        break;
                    }
                    (Bytes::from(subject.clone()), None)
                }
                None => match self.waiting.front() {
                    Some(w) => (w.reply.clone(), w.max_bytes),
                    None => break,
                },
            };
            let (msg, source) = match self.next_message(store, now)? {
                Next::Message(msg, source) => (msg, source),
                Next::Blocked => break,
                Next::Empty => {
                    empty = true;
                    break;
                }
            };
            let delivered = self.deliver_to(stream, &target, &msg, &source, budget, router, now);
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
                        w.served = true;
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
        self.finish_no_wait(empty, router);
        Ok(())
    }

    /// Counts a push delivery for flow control, asking the subscriber for
    /// an answer once enough is unanswered
    fn after_push(&mut self, stream: &str, size: u64, router: &dyn Router) {
        if !self.config.flow_control {
            return;
        }
        self.flow.pending_bytes += size;
        self.request_flow_control(stream, router);
    }

    /// Asks the subscriber for an answer if enough is unanswered
    fn request_flow_control(&mut self, stream: &str, router: &dyn Router) {
        if self.flow.outstanding.is_some() || self.flow.pending_bytes < stall_at(router) / 2 {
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

    fn flow_stalled(&self, router: &dyn Router) -> bool {
        self.config.flow_control && self.flow.pending_bytes >= stall_at(router)
    }

    /// The subscriber answered a flow control request
    pub fn flow_control_reply(&mut self, subject: &[u8], stream: &str, router: &dyn Router) {
        let answered = self
            .flow
            .outstanding
            .as_ref()
            .is_some_and(|(reply, _)| reply.as_bytes() == subject);
        if answered {
            if let Some((_, at)) = self.flow.outstanding.take() {
                self.flow.pending_bytes = self.flow.pending_bytes.saturating_sub(at);
            }
            // What was delivered since the request may fill the window on its
            // own, and then no delivery would come to ask again.
            self.request_flow_control(stream, router);
        }
    }

    /// Answers the `no_wait` requests that could not be filled right away;
    /// `empty` says that there are no more messages
    fn finish_no_wait(&mut self, empty: bool, router: &dyn Router) {
        self.waiting.retain(|w| {
            if !w.no_wait {
                return true;
            }
            // With an expiry, it returns once something was delivered or the
            // time is up.
            let status = match w.expires {
                None => "404 No Messages",
                Some(_) if empty && w.served => "408 Request Timeout",
                Some(_) => return true,
            };
            router.route(&w.reply, w.status(status));
            false
        });
    }

    fn next_message(&mut self, store: &mut StreamStore, now: Instant) -> Result<Next, ApiError> {
        if self.config.acks() {
            if let Some(msg) = self.next_redelivery(store, now)? {
                return Ok(Next::Message(msg, Source::Redelivery));
            }
            let max = self.config.max_ack_pending;
            if max > 0 && self.state.pending.len() as i64 >= max {
                return Ok(Next::Blocked);
            }
        }
        while let Some(&seq) = self.initial.front() {
            match store.get(seq)? {
                Some(msg) => return Ok(Next::Message(msg, Source::Initial)),
                None => {
                    self.initial.pop_front();
                }
            }
        }
        while let Some(msg) = store.next_from(self.next_seq)? {
            if self.wants(&msg.subject) {
                return Ok(Next::Message(msg, Source::New));
            }
            self.next_seq = msg.seq + 1;
        }
        self.undelivered = 0;
        self.next_seq = self.next_seq.max(store.state().last_seq + 1);
        Ok(Next::Empty)
    }

    fn next_redelivery(
        &mut self,
        store: &mut StreamStore,
        now: Instant,
    ) -> Result<Option<StoredMessage>, ApiError> {
        while let Some(&(due, seq)) = self.due.first() {
            if due > now {
                break;
            }
            let count = self.state.pending.get(&seq).copied().unwrap_or(0);
            let max = self.config.max_deliver;
            if max <= 0 || i64::from(count) < max {
                if let Some(msg) = store.get(seq)? {
                    return Ok(Some(msg));
                }
            }
            // Out of delivery attempts, or no longer stored: stop tracking it.
            if !self.settle(seq) {
                self.due.pop_first();
            }
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_to(
        &mut self,
        stream: &str,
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
            Source::Redelivery => self.num_pending(),
            Source::Initial | Source::New => self.num_pending().saturating_sub(1),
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
                self.undelivered = self.undelivered.saturating_sub(1);
            }
        }
        self.dseq = dseq;
        self.last_delivery = Some(now_nanos());
        if self.config.acks() {
            self.state.deliver(msg.seq);
            let delivery = Delivery { dseq, due: None };
            let delivery = self.deliveries.entry(msg.seq).or_insert(delivery);
            if delivery.dseq == 0 {
                delivery.dseq = dseq;
            }
            self.redeliver_in(msg.seq, self.config.ack_wait_of(count), now);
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
    pub fn ack(
        &mut self,
        seq: u64,
        kind: &AckKind,
        store: &mut StreamStore,
    ) -> Result<(), ApiError> {
        let now = Instant::now();
        self.last_active = now;
        match kind {
            AckKind::Nak(delay) => {
                self.redeliver_in(seq, nanos(*delay).unwrap_or_default(), now);
            }
            AckKind::InProgress => {
                let count = self.state.pending.get(&seq).copied().unwrap_or(1);
                self.redeliver_in(seq, self.config.ack_wait_of(count), now);
            }
            AckKind::Ack | AckKind::Next(_) | AckKind::Term => return self.finish(seq, store),
            AckKind::Unknown => {}
        }
        Ok(())
    }

    /// The subscriber is done with the message
    fn finish(&mut self, seq: u64, store: &mut StreamStore) -> Result<(), ApiError> {
        if !self.config.acks() {
            return Ok(());
        }
        let seqs: Vec<u64> = if self.config.ack_policy == "all" {
            self.state.pending.range(..=seq).map(|(s, _)| *s).collect()
        } else {
            vec![seq]
        };
        for s in seqs {
            if self.settle(s) {
                self.release(s);
                self.last_ack = Some(now_nanos());
            }
        }
        // An ack that comes after the last delivery attempt was given up, or
        // of a message delivered before a crash: the stream still has it.
        let late = self.released.as_ref().is_some_and(|r| !r.contains(&seq))
            && seq < self.next_seq
            && self.initial.binary_search(&seq).is_err();
        if late && store.get(seq)?.is_some_and(|m| self.wants(&m.subject)) {
            self.release(seq);
        }
        Ok(())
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
        if let Some(subject) = &self.config.deliver_subject {
            if router.has_interest(subject.as_bytes()) {
                self.last_active = now;
                let heartbeat = nanos(self.config.idle_heartbeat);
                if heartbeat.is_some_and(|hb| now.duration_since(self.last_heartbeat) >= hb) {
                    self.last_heartbeat = now;
                    let mut extra = vec![
                        ("Nats-Last-Consumer", self.dseq.to_string()),
                        ("Nats-Last-Stream", self.state.delivered.to_string()),
                    ];
                    if self.flow_stalled(router) {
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

    /// Whether nobody has used the consumer for its inactive threshold, which
    /// an ephemeral one always has
    pub fn is_abandoned(&self) -> bool {
        self.waiting.is_empty()
            && nanos(self.config.inactive_threshold)
                .is_some_and(|t| self.last_active.elapsed() >= t)
    }

    pub fn info(&self, stream: &str) -> Value {
        let ack_floor_dseq = self
            .state
            .pending
            .keys()
            .filter_map(|seq| self.deliveries.get(seq).map(|d| d.dseq))
            .filter(|dseq| *dseq > 0)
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
            "num_pending": self.num_pending(),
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

/// The file in the directory `dir` that the consumer `name` is saved to
pub(super) fn saved_path(dir: &Utf8Path, name: &str) -> Utf8PathBuf {
    dir.join(format!("{name}.json"))
}

fn same_config(a: &ConsumerConfig, b: &ConsumerConfig) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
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
