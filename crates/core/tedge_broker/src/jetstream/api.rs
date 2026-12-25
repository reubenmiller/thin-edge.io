//! JSON types of the JetStream API and small helpers shared by the engine
//!
//! Only the fields the broker acts on are typed. Everything else a client
//! sends is kept in `extra` and echoed back, so clients that compare the
//! configuration they sent with the one they get back see no difference.

use bytes::Bytes;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use std::time::Duration;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

pub(crate) const DEFAULT_DUPLICATE_WINDOW: i64 = 120_000_000_000;
pub(crate) const DEFAULT_ACK_WAIT: i64 = 30_000_000_000;
pub(crate) const DEFAULT_MAX_ACK_PENDING: i64 = 1000;
pub(crate) const DEFAULT_EPHEMERAL_INACTIVE: i64 = 5_000_000_000;
pub(crate) const DEFAULT_MAX_WAITING: i64 = 512;
/// The shortest maximum age, duplicate window and heartbeat, in nanoseconds
const MIN_INTERVAL: i64 = 100_000_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StreamConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
    #[serde(default = "limits")]
    pub retention: String,
    #[serde(default = "unlimited")]
    pub max_consumers: i64,
    #[serde(default = "unlimited")]
    pub max_msgs: i64,
    #[serde(default = "unlimited")]
    pub max_bytes: i64,
    /// Nanoseconds; 0 means no limit
    #[serde(default)]
    pub max_age: i64,
    #[serde(default = "unlimited")]
    pub max_msgs_per_subject: i64,
    #[serde(default = "unlimited")]
    pub max_msg_size: i64,
    #[serde(default = "old")]
    pub discard: String,
    #[serde(default = "file")]
    pub storage: String,
    #[serde(default = "one")]
    pub num_replicas: i64,
    /// Nanoseconds
    #[serde(default)]
    pub duplicate_window: i64,
    #[serde(default)]
    pub allow_direct: bool,
    #[serde(default)]
    pub mirror_direct: bool,
    #[serde(default)]
    pub sealed: bool,
    #[serde(default)]
    pub deny_delete: bool,
    #[serde(default)]
    pub deny_purge: bool,
    #[serde(default)]
    pub allow_rollup_hdrs: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub discard_new_per_subject: bool,
    /// Publishers get no reply
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_ack: bool,
    /// Sequence of the first message; 0 for 1
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub first_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<SourceConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<SourceConfig>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Settings of nats-server streams that change what is stored or delivered,
/// and that this broker does not implement: a stream asking for one is
/// refused rather than created without it
const UNSUPPORTED_STREAM_SETTINGS: &[(&str, &str)] = &[
    ("subject_transform", "stream subject transforms"),
    ("republish", "republish"),
    ("allow_msg_ttl", "per-message TTL"),
    ("subject_delete_marker_ttl", "subject delete markers"),
    ("allow_msg_counter", "counters"),
    ("allow_msg_schedules", "message schedules"),
];

/// Settings that a server of the version this broker reports does not know,
/// and which clients such as `nats bench js pub` set whatever the version:
/// taken off the configuration, so that clients see they are off. The broker
/// refuses to store an atomic batch, rather than store it as single messages.
const IGNORED_STREAM_SETTINGS: &[&str] = &["allow_atomic", "allow_batched"];

/// Settings of nats-server consumers that change what is delivered or when,
/// and that this broker does not implement
const UNSUPPORTED_CONSUMER_SETTINGS: &[(&str, &str)] = &[
    ("rate_limit_bps", "a rate limit"),
    ("priority_groups", "priority groups"),
];

/// Where a mirror or a source takes its messages from
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SourceConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub opt_start_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_subject: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subject_transforms: Vec<SubjectTransform>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SubjectTransform {
    pub src: String,
    pub dest: String,
}

impl SourceConfig {
    /// Identifies a source among the sources of a stream, as nats-server
    /// does: the same stream may be sourced twice with different filters
    pub fn key(&self) -> String {
        let (filter, dest) = self.filter_and_dest();
        format!("{} {filter} {dest}", self.name)
    }

    /// The filter and destination written in `Nats-Stream-Source`; several
    /// transforms are joined with form feeds, as nats-server joins them
    pub fn filter_and_dest(&self) -> (String, String) {
        let or_all = |s: &str| {
            if s.is_empty() {
                ">".to_string()
            } else {
                s.to_string()
            }
        };
        if self.subject_transforms.is_empty() {
            return (
                or_all(self.filter_subject.as_deref().unwrap_or_default()),
                ">".into(),
            );
        }
        let join = |f: fn(&SubjectTransform) -> &str| {
            self.subject_transforms
                .iter()
                .map(|t| or_all(f(t)))
                .collect::<Vec<_>>()
                .join("\x0c")
        };
        (join(|t| &t.src), join(|t| &t.dest))
    }

    /// The subjects taken from the origin and what they become
    pub fn mappings(&self) -> Result<Vec<SubjectMapping>, ApiError> {
        if self.subject_transforms.is_empty() {
            let filter = self.filter_subject.as_deref().unwrap_or(">");
            return Ok(vec![SubjectMapping::new(filter, ">")?]);
        }
        self.subject_transforms
            .iter()
            .map(|t| SubjectMapping::new(&t.src, &t.dest))
            .collect()
    }
}

/// A subject transform of a source, as nats-server applies them: `src` may
/// hold wildcards, which `dest` refers to as `{{wildcard(n)}}` or `$n`
#[derive(Debug, Clone)]
pub(crate) struct SubjectMapping {
    src: Vec<String>,
    dest: Vec<DestToken>,
}

#[derive(Debug, Clone, PartialEq)]
enum DestToken {
    Literal(String),
    Wildcard(usize),
    /// `>` copied from the source
    Rest,
}

impl SubjectMapping {
    pub fn new(src: &str, dest: &str) -> Result<Self, ApiError> {
        let invalid = |why: &str| {
            ApiError::new(
                400,
                10092,
                format!("invalid subject transform {src:?} -> {dest:?}: {why}"),
            )
        };
        let src_tokens: Vec<String> = if src.is_empty() { ">" } else { src }
            .split('.')
            .map(str::to_string)
            .collect();
        if src_tokens.iter().any(String::is_empty) {
            return Err(invalid("empty token"));
        }
        let wildcards = src_tokens.iter().filter(|t| *t == "*").count();
        let src_has_rest = src_tokens.last().is_some_and(|t| t == ">");
        let mut out = Vec::new();
        if dest.is_empty() || dest == ">" {
            // Filters only; the subject stays as it is.
            return Ok(SubjectMapping {
                src: src_tokens,
                dest: vec![DestToken::Rest],
            });
        }
        for token in dest.split('.') {
            let token = token.trim();
            let index = if let Some(n) = token
                .strip_prefix('$')
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                Some(n)
            } else {
                token
                    .strip_prefix("{{")
                    .and_then(|t| t.strip_suffix("}}"))
                    .map(|t| t.trim())
                    .map(|t| {
                        t.strip_prefix("wildcard(")
                            .or_else(|| t.strip_prefix("Wildcard("))
                            .and_then(|t| t.strip_suffix(')'))
                            .ok_or_else(|| invalid("only the wildcard() function is supported"))
                    })
                    .transpose()?
            };
            match index {
                Some(n) => {
                    let n: usize = n
                        .trim()
                        .parse()
                        .map_err(|_| invalid("bad wildcard index"))?;
                    if n == 0 || n > wildcards {
                        return Err(invalid("wildcard index out of range"));
                    }
                    out.push(DestToken::Wildcard(n));
                }
                None if token == ">" => {
                    if !src_has_rest {
                        return Err(invalid("'>' in the destination needs '>' in the source"));
                    }
                    out.push(DestToken::Rest);
                }
                None if token == "*" || token.is_empty() => {
                    return Err(invalid("the destination can not contain '*'"));
                }
                None => out.push(DestToken::Literal(token.to_string())),
            }
        }
        Ok(SubjectMapping {
            src: src_tokens,
            dest: out,
        })
    }

    /// The transformed subject, or `None` if `subject` does not match the source
    pub fn apply(&self, subject: &[u8]) -> Option<Bytes> {
        let subject = std::str::from_utf8(subject).ok()?;
        let tokens: Vec<&str> = subject.split('.').collect();
        let mut wildcards = Vec::new();
        let mut rest: &[&str] = &[];
        for (i, s) in self.src.iter().enumerate() {
            match s.as_str() {
                ">" => {
                    rest = tokens.get(i..).filter(|r| !r.is_empty())?;
                    break;
                }
                "*" => wildcards.push(*tokens.get(i)?),
                lit => {
                    if tokens.get(i) != Some(&lit) {
                        return None;
                    }
                }
            }
            if i + 1 == self.src.len() && tokens.len() != self.src.len() {
                return None;
            }
        }
        let mut out: Vec<&str> = Vec::new();
        for d in &self.dest {
            match d {
                DestToken::Literal(l) => out.push(l),
                DestToken::Wildcard(n) => out.push(wildcards.get(n - 1)?),
                DestToken::Rest if self.dest.len() == 1 => {
                    return Some(Bytes::copy_from_slice(subject.as_bytes()))
                }
                DestToken::Rest => out.extend_from_slice(rest),
            }
        }
        Some(Bytes::from(out.join(".")))
    }
}

impl StreamConfig {
    /// Fills in what nats-server fills in when a field is left out
    pub fn normalize(&mut self) {
        if self.subjects.is_empty() && self.mirror.is_none() && self.sources.is_empty() {
            self.subjects.push(self.name.clone());
        }
        if self.duplicate_window == 0 {
            self.duplicate_window = if self.max_age > 0 {
                self.max_age.min(DEFAULT_DUPLICATE_WINDOW)
            } else {
                DEFAULT_DUPLICATE_WINDOW
            };
        }
        self.num_replicas = self.num_replicas.max(1);
        for key in IGNORED_STREAM_SETTINGS {
            self.extra.remove(*key);
        }
        for source in self.mirror.iter_mut().chain(self.sources.iter_mut()) {
            if source.filter_subject.as_deref() == Some("") {
                source.filter_subject = None;
            }
        }
    }

    /// Checks what nats-server checks of a new configuration, and refuses
    /// settings this broker does not implement
    pub fn validate(&self, original: Option<&StreamConfig>) -> Result<(), ApiError> {
        for (key, what) in UNSUPPORTED_STREAM_SETTINGS {
            if self.extra.get(*key).is_some_and(is_set) {
                return Err(ApiError::new(
                    400,
                    10052,
                    format!("{what} ({key}) is not supported"),
                ));
            }
        }
        self.validate_subjects()?;
        self.validate_times()?;
        if !matches!(self.retention.as_str(), "limits" | "interest" | "workqueue") {
            return Err(ApiError::bad_request(format!(
                "invalid retention policy {:?}",
                self.retention
            )));
        }
        if !matches!(self.discard.as_str(), "old" | "new") {
            return Err(ApiError::bad_request(format!(
                "invalid discard policy {:?}",
                self.discard
            )));
        }
        if self.allow_rollup_hdrs && self.deny_purge {
            return Err(ApiError::new(
                500,
                10052,
                "roll-ups require the purge permission",
            ));
        }
        if self.discard_new_per_subject {
            if !self.discards_new() {
                return Err(ApiError::new(
                    500,
                    10052,
                    "discard new per subject requires discard new policy to be set",
                ));
            }
            if self.max_msgs_per_subject <= 0 {
                return Err(ApiError::new(
                    500,
                    10052,
                    "discard new per subject requires max msgs per subject > 0",
                ));
            }
        }
        if let Some(mirror) = &self.mirror {
            if !self.subjects.is_empty() {
                return Err(ApiError::new(
                    400,
                    10034,
                    "stream mirrors can not contain subjects",
                ));
            }
            if !self.sources.is_empty() {
                return Err(ApiError::new(
                    400,
                    10031,
                    "stream mirrors can not also contain other sources",
                ));
            }
            if self.first_seq > 0 {
                return Err(ApiError::new(
                    400,
                    10143,
                    "stream mirrors can not have first sequence configured",
                ));
            }
            if mirror.filter_subject.is_some() && !mirror.subject_transforms.is_empty() {
                return Err(ApiError::new(
                    400,
                    10033,
                    "stream mirror can not contain both a filter subject and subject transforms",
                ));
            }
        }
        for source in self.mirror.iter().chain(&self.sources) {
            source.validate()?;
            if source.name == self.name {
                return Err(ApiError::detected_cycle());
            }
        }
        let mut keys: Vec<String> = self.sources.iter().map(SourceConfig::key).collect();
        keys.sort();
        if keys.windows(2).any(|w| w[0] == w[1]) {
            return Err(ApiError::new(
                400,
                10140,
                "duplicate source configuration detected",
            ));
        }
        let Some(original) = original else {
            if self.sealed {
                return Err(ApiError::invalid_stream(
                    "stream configuration for create can not be sealed",
                ));
            }
            return Ok(());
        };
        if original.mirror != self.mirror {
            return Err(ApiError::new(
                400,
                10055,
                "stream mirror configuration can not be updated",
            ));
        }
        if original.sealed && !self.sealed {
            return Err(ApiError::new(
                500,
                10052,
                "stream configuration update can not unseal a sealed stream",
            ));
        }
        if original.deny_delete && !self.deny_delete {
            return Err(ApiError::new(
                500,
                10052,
                "stream configuration update can not cancel deny message deletes",
            ));
        }
        if original.deny_purge && !self.deny_purge {
            return Err(ApiError::new(
                500,
                10052,
                "stream configuration update can not cancel deny purge",
            ));
        }
        if original.retention != self.retention
            && (original.is_work_queue() || self.is_work_queue())
        {
            return Err(ApiError::new(
                500,
                10052,
                "stream configuration update can not change retention policy to/from workqueue",
            ));
        }
        Ok(())
    }

    fn validate_subjects(&self) -> Result<(), ApiError> {
        for (i, subject) in self.subjects.iter().enumerate() {
            let s = subject.as_bytes();
            if !crate::protocol::is_valid_subscribe_subject(s) {
                return Err(ApiError::invalid_stream("invalid subject"));
            }
            if !self.no_ack && subject == ">" {
                return Err(ApiError::invalid_stream(
                    "capturing all subjects requires no-ack to be true",
                ));
            }
            // The reply to a request, and to a publish that is stored, would
            // come twice, and the client would take the first for the only one.
            let reserved = [("$JS.>", "$JS.EVENT.>"), ("$SYS.>", "$SYS.ACCOUNT.>")];
            let answered = reserved.iter().any(|(api, except)| {
                subjects_overlap(s, api.as_bytes()) && !subject_is_subset(s, except.as_bytes())
            });
            if !self.no_ack && answered {
                return Err(ApiError::invalid_stream(
                    "subjects that overlap with jetstream or system api require no-ack to be true",
                ));
            }
            for other in &self.subjects[..i] {
                if other == subject {
                    return Err(ApiError::invalid_stream("duplicate subjects detected"));
                }
                if subjects_overlap(s, other.as_bytes()) {
                    return Err(ApiError::invalid_stream(format!(
                        "subject {other:?} overlaps with {subject:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_times(&self) -> Result<(), ApiError> {
        let (age, window) = (self.max_age, self.duplicate_window);
        let problem = if age < 0 {
            "max age can not be negative"
        } else if age != 0 && age < MIN_INTERVAL {
            "max age needs to be >= 100ms"
        } else if window < 0 {
            "duplicates window can not be negative"
        } else if age != 0 && window > age {
            "duplicates window can not be larger then max age"
        } else if window != 0 && window < MIN_INTERVAL {
            "duplicates window needs to be >= 100ms"
        } else {
            return Ok(());
        };
        Err(ApiError::invalid_stream(problem))
    }

    /// A sealed stream never changes again, so nothing may expire, be
    /// replaced or be removed; nats-server sets the same settings
    pub fn apply_seal(&mut self) {
        if self.sealed {
            self.max_age = 0;
            self.discard = "new".into();
            self.deny_delete = true;
            self.deny_purge = true;
            self.allow_rollup_hdrs = false;
        }
    }

    /// Only file storage is supported: refuses memory storage as nats-server
    /// does when no memory is reserved for JetStream
    pub fn check_storage(&self) -> Result<(), ApiError> {
        match self.storage.as_str() {
            "file" => Ok(()),
            "memory" => Err(ApiError::new(
                500,
                10028,
                "insufficient memory resources available",
            )),
            other => Err(ApiError::bad_request(format!(
                "invalid storage type {other:?}"
            ))),
        }
    }

    pub fn is_work_queue(&self) -> bool {
        self.retention == "workqueue"
    }

    pub fn discards_new(&self) -> bool {
        self.discard == "new"
    }

    pub fn is_interest(&self) -> bool {
        self.retention == "interest"
    }
}

impl SourceConfig {
    fn validate(&self) -> Result<(), ApiError> {
        if self.extra.get("external").is_some_and(is_set) {
            return Err(ApiError::new(
                400,
                10052,
                "sources and mirrors in another domain or account (external) are not supported",
            ));
        }
        if self.filter_subject.is_some() && !self.subject_transforms.is_empty() {
            return Err(ApiError::new(
                400,
                10145,
                "source with multiple subject transforms cannot also have a single subject filter",
            ));
        }
        if self.opt_start_seq > 0 && self.opt_start_time.is_some() {
            return Err(ApiError::bad_request(
                "a source can not have both a start sequence and a start time",
            ));
        }
        if let Some(time) = &self.opt_start_time {
            if parse_rfc3339(time).is_none() {
                return Err(ApiError::bad_request(format!(
                    "invalid opt_start_time {time:?}"
                )));
            }
        }
        self.mappings().map(|_| ())
    }
}

/// A JSON value that turns a setting on: anything but null, false, zero or empty
fn is_set(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ConsumerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_name: Option<String>,
    #[serde(default = "all")]
    pub deliver_policy: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub opt_start_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_start_time: Option<String>,
    #[serde(default = "none")]
    pub ack_policy: String,
    /// Nanoseconds
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ack_wait: i64,
    /// Nanoseconds to wait for an ack of the first delivery, the second and
    /// so on, instead of `ack_wait`; the last one repeats
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backoff: Vec<i64>,
    #[serde(default = "unlimited")]
    pub max_deliver: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_subject: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filter_subjects: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver_subject: Option<String>,
    /// Nanoseconds
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub idle_heartbeat: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub headers_only: bool,
    /// Nanoseconds
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub inactive_threshold: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub max_ack_pending: i64,
    /// Pull requests queued at most
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub max_waiting: i64,
    /// Largest `batch` of a pull request
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub max_batch: i64,
    /// Longest `expires` of a pull request, nanoseconds
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub max_expires: i64,
    /// Largest `max_bytes` of a pull request
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub max_bytes: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub flow_control: bool,
    /// The consumer delivers nothing until this time
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_until: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ConsumerConfig {
    pub fn normalize(&mut self) {
        if self.durable_name.as_deref() == Some("") {
            self.durable_name = None;
        }
        if self.name.is_none() {
            self.name = self.durable_name.clone();
        }
        if self.acks() {
            if let Some(first) = self.backoff.first() {
                self.ack_wait = *first;
            }
            if self.ack_wait == 0 {
                self.ack_wait = DEFAULT_ACK_WAIT;
            }
            if self.max_ack_pending == 0 {
                self.max_ack_pending = DEFAULT_MAX_ACK_PENDING;
            }
        }
        if !self.is_durable() && self.inactive_threshold <= 0 {
            self.inactive_threshold = DEFAULT_EPHEMERAL_INACTIVE;
        }
        if self.filter_subject.as_deref() == Some("") {
            self.filter_subject = None;
        }
        if self.deliver_subject.as_deref() == Some("") {
            self.deliver_subject = None;
        }
        if self.deliver_subject.is_none() && self.max_waiting == 0 {
            self.max_waiting = DEFAULT_MAX_WAITING;
        }
    }

    /// Checks the settings nats-server checks against each other
    pub fn validate(&self) -> Result<(), ApiError> {
        for (key, what) in UNSUPPORTED_CONSUMER_SETTINGS {
            if self.extra.get(*key).is_some_and(is_set) {
                return Err(ApiError::unsupported_consumer(what, key));
            }
        }
        let is = |key: &str, off: &str| {
            self.extra
                .get(key)
                .is_none_or(|v| !is_set(v) || v.as_str() == Some(off))
        };
        if !is("replay_policy", "instant") {
            return Err(ApiError::unsupported_consumer(
                "replay at the original pace",
                "replay_policy",
            ));
        }
        if !is("priority_policy", "none") {
            return Err(ApiError::unsupported_consumer(
                "priority groups",
                "priority_policy",
            ));
        }
        if !matches!(self.ack_policy.as_str(), "none" | "all" | "explicit") {
            return Err(ApiError::unsupported_consumer(
                &format!("ack policy {:?}", self.ack_policy),
                "ack_policy",
            ));
        }
        if let (Some(name), Some(durable)) = (&self.name, &self.durable_name) {
            if name != durable {
                return Err(ApiError::new(
                    400,
                    10132,
                    "Consumer Durable and Name have to be equal if both are provided",
                ));
            }
        }
        if self.backoff.iter().any(|b| *b < 0) {
            return Err(ApiError::new(
                400,
                10184,
                "consumer backoff needs to be positive",
            ));
        }
        if self.ack_wait < 0 {
            return Err(ApiError::new(
                400,
                10183,
                "consumer ack wait needs to be positive",
            ));
        }
        self.validate_start()?;
        self.validate_deliver_subject()?;
        if self.max_deliver > 0 && self.backoff.len() as i64 > self.max_deliver {
            return Err(ApiError::new(
                400,
                10116,
                "max deliver is required to be > length of backoff values",
            ));
        }
        let push = self.deliver_subject.is_some();
        if !push && (self.idle_heartbeat > 0 || self.flow_control) {
            return Err(ApiError::new(
                400,
                10088,
                "consumer idle heartbeat requires a push based consumer",
            ));
        }
        if self.flow_control && self.idle_heartbeat <= 0 {
            return Err(ApiError::new(
                400,
                10108,
                "consumer with flow control also needs heartbeats",
            ));
        }
        if push && self.max_waiting > 0 {
            return Err(ApiError::new(
                400,
                10080,
                "consumer in push mode can not set max waiting",
            ));
        }
        if self.max_waiting < 0 || self.max_batch < 0 || self.max_expires < 0 || self.max_bytes < 0
        {
            return Err(ApiError::bad_request("negative pull request limit"));
        }
        self.validate_filters()
    }

    /// Whether the start position goes with the deliver policy
    fn validate_start(&self) -> Result<(), ApiError> {
        let (seq, time) = (self.opt_start_seq > 0, self.opt_start_time.is_some());
        let (policy, wants_seq, wants_time) = match self.deliver_policy.as_str() {
            "all" | "" => ("all", false, false),
            "last" => ("last", false, false),
            "last_per_subject" => ("last per subject", false, false),
            "new" => ("new", false, false),
            "by_start_sequence" => ("by start sequence", true, false),
            "by_start_time" => ("by start time", false, true),
            other => return Err(ApiError::bad_request(format!("deliver policy {other:?}"))),
        };
        let what = match () {
            _ if wants_seq && !seq => "start sequence is not set",
            _ if wants_time && !time => "start time is not set",
            _ if seq && !wants_seq => "start sequence is also set",
            _ if time && !wants_time => "start time is also set",
            _ if self.deliver_policy == "last_per_subject"
                && self.filter_subject.is_none()
                && self.filter_subjects.is_empty() =>
            {
                "filter subject is not set"
            }
            _ => return Ok(()),
        };
        Err(ApiError::new(
            400,
            10094,
            format!("consumer delivery policy is deliver {policy}, but optional {what}"),
        ))
    }

    fn validate_deliver_subject(&self) -> Result<(), ApiError> {
        let Some(subject) = &self.deliver_subject else {
            return Ok(());
        };
        if subject.split('.').any(|t| t == "*" || t == ">") {
            return Err(ApiError::new(
                400,
                10079,
                "consumer deliver subject has wildcards",
            ));
        }
        // The subjects under $MQTT. are the broker's own: a message sent to
        // one could acknowledge what an MQTT client published.
        if !crate::protocol::is_valid_publish_subject(subject.as_bytes())
            || subject.starts_with("$MQTT.")
        {
            return Err(ApiError::new(
                400,
                10112,
                "invalid push consumer deliver subject",
            ));
        }
        if self.max_ack_pending > 0 && !self.acks() {
            return Err(ApiError::new(
                400,
                10082,
                "consumer requires ack policy for max ack pending",
            ));
        }
        if self.idle_heartbeat > 0 && self.idle_heartbeat < MIN_INTERVAL {
            return Err(ApiError::new(
                400,
                10083,
                "consumer idle heartbeat needs to be >= 100ms",
            ));
        }
        Ok(())
    }

    /// Checks the filters as nats-server does. Like nats-server, it does
    /// not check them against the stream's subjects: a mirror or a stream
    /// with sources holds subjects it does not list.
    fn validate_filters(&self) -> Result<(), ApiError> {
        if self.filter_subject.is_some() && !self.filter_subjects.is_empty() {
            return Err(ApiError::new(
                400,
                10136,
                "consumer cannot have both FilterSubject and FilterSubjects specified",
            ));
        }
        if self.filter_subjects.iter().any(String::is_empty) {
            return Err(ApiError::new(
                400,
                10139,
                "consumer filter in FilterSubjects cannot be empty",
            ));
        }
        let filters: Vec<&String> = self
            .filter_subject
            .iter()
            .chain(&self.filter_subjects)
            .collect();
        for (i, filter) in filters.iter().enumerate() {
            if !crate::protocol::is_valid_subscribe_subject(filter.as_bytes()) {
                return Err(ApiError::new(500, 10052, "invalid subject"));
            }
            let overlaps = filters
                .iter()
                .enumerate()
                .any(|(j, other)| i != j && subject_is_subset(filter.as_bytes(), other.as_bytes()));
            if overlaps {
                return Err(ApiError::new(
                    400,
                    10138,
                    "consumer subject filters cannot overlap",
                ));
            }
        }
        Ok(())
    }

    /// How long to wait for the ack of delivery number `count`
    pub fn ack_wait_of(&self, count: u32) -> Duration {
        let i = (count.max(1) as usize - 1).min(self.backoff.len().saturating_sub(1));
        let wait = self.backoff.get(i).copied().unwrap_or(self.ack_wait);
        nanos(wait).unwrap_or(Duration::from_secs(30))
    }

    pub fn is_durable(&self) -> bool {
        self.durable_name.is_some()
    }

    pub fn acks(&self) -> bool {
        self.ack_policy != "none"
    }

    /// Subject filters; empty means every message of the stream
    pub fn filters(&self) -> Vec<Bytes> {
        self.filter_subject
            .iter()
            .chain(&self.filter_subjects)
            .filter(|f| f.as_str() != ">")
            .map(|f| Bytes::from(f.clone()))
            .collect()
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CreateConsumerRequest {
    #[serde(default)]
    pub config: ConsumerConfig,
    #[serde(default)]
    pub action: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PullRequest {
    pub batch: u64,
    /// Most bytes of messages to deliver; 0 for no limit
    pub max_bytes: u64,
    /// Nanoseconds
    pub expires: i64,
    pub no_wait: bool,
    /// Nanoseconds
    pub idle_heartbeat: i64,
}

impl PullRequest {
    /// Reads the body of a pull request, or what follows `+NXT` in an ack:
    /// JSON, only the number of messages, or nothing for one message
    pub fn parse(payload: &[u8]) -> Result<Self, String> {
        let body = payload.trim_ascii();
        if body.first() != Some(&b'{') {
            let batch = std::str::from_utf8(body).ok().and_then(|n| n.parse().ok());
            return Ok(PullRequest {
                batch: batch.unwrap_or(1),
                ..PullRequest::default()
            });
        }
        let request: PullRequest = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if request.idle_heartbeat > 0 && request.idle_heartbeat.saturating_mul(2) > request.expires
        {
            return Err("heartbeat value too large".into());
        }
        Ok(request)
    }
}

/// What the payload of an ack asks for
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AckKind<'a> {
    Ack,
    /// Acknowledges, and requests more messages as [`PullRequest::parse`] reads it
    Next(&'a [u8]),
    /// Deliver again after this many nanoseconds
    Nak(i64),
    InProgress,
    Term,
    Unknown,
}

impl AckKind<'_> {
    pub fn parse(payload: &[u8]) -> AckKind<'_> {
        if let b"" | b"+ACK" | b"+OK" = payload {
            AckKind::Ack
        } else if let Some(request) = payload.strip_prefix(b"+NXT") {
            AckKind::Next(request)
        } else if let Some(delay) = payload.strip_prefix(b"-NAK") {
            AckKind::Nak(nak_delay(delay.trim_ascii()))
        } else if payload == b"+WPI" {
            AckKind::InProgress
        } else if payload.starts_with(b"+TERM") {
            AckKind::Term
        } else {
            AckKind::Unknown
        }
    }
}

/// The delay after `-NAK`: `{"delay": <nanoseconds>}` or a Go duration;
/// anything else counts as no delay
fn nak_delay(text: &[u8]) -> i64 {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct NakOptions {
        delay: i64,
    }
    if text.first() == Some(&b'{') {
        return serde_json::from_slice(text).map_or(0, |o: NakOptions| o.delay);
    }
    std::str::from_utf8(text)
        .ok()
        .and_then(parse_go_duration)
        .unwrap_or(0)
}

/// Nanoseconds of a duration as Go's `time.ParseDuration` reads it, such as
/// `3s`, `1.5h` or `1m30s`
pub(crate) fn parse_go_duration(text: &str) -> Option<i64> {
    let (negative, mut rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total = 0.0;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (number, unit) = rest.split_at(digits);
        let end = unit
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(unit.len());
        let (unit, more) = unit.split_at(end);
        let scale = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        total += number.parse::<f64>().ok()? * scale;
        rest = more;
    }
    // Beyond what an i64 holds it saturates
    let nanos = total.round() as i64;
    Some(if negative { -nanos } else { nanos })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct StreamInfoRequest {
    /// Count the messages of each subject matching this
    pub subjects_filter: Option<String>,
    pub offset: usize,
    /// List the sequences of deleted messages
    pub deleted_details: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PauseRequest {
    pub pause_until: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct MsgGetRequest {
    pub seq: u64,
    pub last_by_subj: Option<String>,
    pub next_by_subj: Option<String>,
    /// Direct get only: up to this many messages, then `204 EOB`. Signed,
    /// as nats-server reads it.
    pub batch: i64,
    /// Direct get only: stop once this many bytes were sent (0: 64 MiB)
    pub max_bytes: i64,
    /// Start at the first message at or after this time, in nanoseconds
    #[serde(deserialize_with = "rfc3339_opt")]
    pub start_time: Option<i64>,
    /// Direct get only: the newest message of each subject matching these
    pub multi_last: Vec<String>,
    /// Direct get only: `multi_last` up to this sequence
    pub up_to_seq: u64,
    /// Direct get only: `multi_last` up to this time, in nanoseconds
    #[serde(deserialize_with = "rfc3339_opt")]
    pub up_to_time: Option<i64>,
    /// Leave out the headers, stored and added
    pub no_hdr: bool,
}

impl MsgGetRequest {
    /// Asks for nothing at all, so a direct get answers `408 Empty Request`
    pub fn is_empty(&self) -> bool {
        self.seq == 0
            && self.last_by_subj.is_none()
            && self.next_by_subj.is_none()
            && self.multi_last.is_empty()
            && self.start_time.is_none()
    }

    /// Options a direct get refuses together with `408 Bad Request`, as
    /// nats-server does
    pub fn direct_conflict(&self) -> bool {
        let last = self.last_by_subj.is_some();
        let next = self.next_by_subj.is_some();
        let multi = !self.multi_last.is_empty();
        (self.seq > 0 && last)
            || (self.seq > 0 && self.start_time.is_some())
            || (self.start_time.is_some() && last)
            || (last && next)
            || (last && self.batch > 0)
            || (last && multi)
            || (next && multi)
            || (self.up_to_seq > 0 && self.up_to_time.is_some())
    }

    /// Whether `STREAM.MSG.GET` refuses the request as a bad request: it
    /// answers one message, found one way
    pub fn msg_get_conflict(&self) -> bool {
        let last = self.last_by_subj.is_some();
        self.batch > 0
            || self.max_bytes > 0
            || (self.seq > 0 && last)
            || (self.seq == 0 && !last && self.next_by_subj.is_none() && self.start_time.is_none())
            || (self.seq > 0 && self.start_time.is_some())
            || (self.start_time.is_some() && last)
            || (last && self.next_by_subj.is_some())
    }
}

/// An optional RFC 3339 time, as nanoseconds since the epoch
fn rfc3339_opt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    match Option::<String>::deserialize(d)? {
        None => Ok(None),
        Some(s) => match OffsetDateTime::parse(&s, &Rfc3339) {
            // Times beyond the range, such as Go's zero time, are clamped.
            Ok(t) => Ok(Some(
                t.unix_timestamp_nanos()
                    .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
            )),
            Err(_) => Err(serde::de::Error::custom(format!("invalid time {s:?}"))),
        },
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PurgeRequest {
    pub filter: Option<String>,
    /// Purge messages before this sequence
    pub seq: u64,
    /// Keep this many of the newest messages
    pub keep: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PagedRequest {
    pub offset: usize,
    /// `STREAM.NAMES`: only streams whose subjects overlap this one
    pub subject: Option<String>,
}

/// An error reply in the shape nats-server uses
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub code: u16,
    pub err_code: u32,
    pub description: String,
    /// The disk refused it, rather than a limit or a rule
    pub disk: bool,
}

impl ApiError {
    pub fn new(code: u16, err_code: u32, description: impl Into<String>) -> Self {
        ApiError {
            code,
            err_code,
            description: description.into(),
            disk: false,
        }
    }

    pub fn bad_request(description: impl std::fmt::Display) -> Self {
        ApiError::new(400, 10003, format!("bad request: {description}"))
    }

    fn unsupported_consumer(what: &str, key: &str) -> Self {
        ApiError::new(400, 10012, format!("{what} ({key}) is not supported"))
    }

    pub fn invalid_stream(description: impl Into<String>) -> Self {
        ApiError::new(500, 10052, description)
    }

    /// A message that could not be written to the disk
    pub fn store_failed(e: impl std::fmt::Display) -> Self {
        ApiError {
            disk: true,
            ..ApiError::new(503, 10077, e.to_string())
        }
    }

    pub fn stream_not_found() -> Self {
        ApiError::new(404, 10059, "stream not found")
    }

    /// A stream that mirrors or sources itself, through others or not
    pub fn detected_cycle() -> Self {
        ApiError::new(500, 10052, "detected cycle")
    }

    pub fn consumer_not_found() -> Self {
        ApiError::new(404, 10014, "consumer not found")
    }

    pub fn message_not_found() -> Self {
        ApiError::new(404, 10037, "no message found")
    }

    pub fn internal(e: impl std::fmt::Display) -> Self {
        ApiError::new(500, 10049, e.to_string())
    }

    /// The `{"code":..,"err_code":..,"description":..}` object
    pub fn error_json(&self) -> Value {
        json!({
            "code": self.code,
            "err_code": self.err_code,
            "description": self.description,
        })
    }

    pub fn to_json(&self, kind: &str) -> Value {
        json!({
            "type": format!("io.nats.jetstream.api.v1.{kind}"),
            "error": {
                "code": self.code,
                "err_code": self.err_code,
                "description": self.description,
            }
        })
    }
}

impl From<crate::store::StoreError> for ApiError {
    fn from(e: crate::store::StoreError) -> Self {
        ApiError::internal(e)
    }
}

/// Whether some subject matches both `a` and `b`, which may hold wildcards
pub(crate) fn subjects_overlap(a: &[u8], b: &[u8]) -> bool {
    let mut a = a.split(|c| *c == b'.');
    let mut b = b.split(|c| *c == b'.');
    loop {
        match (a.next(), b.next()) {
            (Some(b">"), Some(_)) | (Some(_), Some(b">")) => return true,
            (Some(x), Some(y)) if x == y || x == b"*" || y == b"*" => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Whether every subject `subject` matches is also matched by `of`; both
/// may hold wildcards (nats-server's `subjectIsSubsetMatch`)
pub(crate) fn subject_is_subset(subject: &[u8], of: &[u8]) -> bool {
    let tokens: Vec<&[u8]> = subject.split(|b| *b == b'.').collect();
    let mut n = 0;
    for (i, t2) in of.split(|b| *b == b'.').enumerate() {
        n = i + 1;
        let Some(t1) = tokens.get(i) else {
            return false;
        };
        if t2.is_empty() {
            return false;
        }
        if t2 == b">" {
            return true;
        }
        if t1.is_empty() || *t1 == b">" {
            return false;
        }
        if *t1 == b"*" {
            if t2 != b"*" {
                return false;
            }
            continue;
        }
        if t2 != b"*" && t1 != &t2 {
            return false;
        }
    }
    tokens.len() == n
}

/// Whether `subject` matches `filter`, which may hold `*` and `>` wildcards
pub(crate) fn subject_matches(filter: &[u8], subject: &[u8]) -> bool {
    let mut f = filter.split(|b| *b == b'.');
    let mut s = subject.split(|b| *b == b'.');
    loop {
        match (f.next(), s.next()) {
            (Some(b">"), Some(_)) => return true,
            (Some(b"*"), Some(_)) => {}
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Value of a header in a NATS header block (`NATS/1.0\r\nKey: Value\r\n...`)
pub(crate) fn header<'a>(headers: &'a [u8], name: &str) -> Option<&'a str> {
    let text = std::str::from_utf8(headers).ok()?;
    text.split("\r\n").skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

/// The `Key: Value\r\n` lines of a header block, without the status line
/// and the blank line that ends it
pub(crate) fn header_lines(headers: &[u8]) -> &[u8] {
    let start = headers
        .windows(2)
        .position(|w| w == b"\r\n")
        .map_or(headers.len(), |p| p + 2);
    let body = &headers[start.min(headers.len())..];
    body.strip_suffix(b"\r\n").unwrap_or(body)
}

/// A header block holding only a status, such as `404 No Messages`
pub(crate) fn status_headers(status: &str, extra: &[(&str, String)]) -> Bytes {
    let mut h = format!("NATS/1.0 {status}\r\n");
    for (key, value) in extra {
        h.push_str(&format!("{key}: {value}\r\n"));
    }
    h.push_str("\r\n");
    Bytes::from(h)
}

/// RFC 3339 with nanoseconds, as Go's `time.Time` marshals to JSON
pub(crate) fn rfc3339(nanos: i64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos))
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_else(|| "0001-01-01T00:00:00Z".to_string())
}

pub(crate) fn parse_rfc3339(s: &str) -> Option<i64> {
    let t = OffsetDateTime::parse(s, &Rfc3339).ok()?;
    i64::try_from(t.unix_timestamp_nanos()).ok()
}

pub(crate) fn nanos(d: i64) -> Option<Duration> {
    (d > 0).then(|| Duration::from_nanos(d as u64))
}

fn limits() -> String {
    "limits".into()
}
fn old() -> String {
    "old".into()
}
fn file() -> String {
    "file".into()
}
fn all() -> String {
    "all".into()
}
fn none() -> String {
    "none".into()
}
fn unlimited() -> i64 {
    -1
}
fn one() -> i64 {
    1
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_false(v: &bool) -> bool {
    !*v
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn subject_transforms_map_as_nats_server_maps_them() {
        let map = |src: &str, dest: &str, subject: &str| {
            SubjectMapping::new(src, dest)
                .unwrap()
                .apply(subject.as_bytes())
                .map(|s| String::from_utf8(s.to_vec()).unwrap())
        };
        assert_eq!(map("o.*", "t.{{wildcard(1)}}", "o.a"), Some("t.a".into()));
        assert_eq!(map("o.*.*", "t.$2.$1", "o.a.b"), Some("t.b.a".into()));
        assert_eq!(
            map("$KV.A.>", "$KV.B.>", "$KV.A.k.x"),
            Some("$KV.B.k.x".into())
        );
        assert_eq!(map("o.*", "", "o.a"), Some("o.a".into()));
        assert_eq!(map("o.*", ">", "p.a"), None);
        assert_eq!(map("o.a", "t", "o.a.b"), None);
        assert_eq!(map(">", ">", "x.y"), Some("x.y".into()));
        assert!(SubjectMapping::new("o.*", "t.$2").is_err());
        assert!(SubjectMapping::new("o.a", "t.>").is_err());
        assert!(SubjectMapping::new("o.*", "t.*").is_err());
    }

    #[test]
    fn parses_go_durations() {
        for (text, nanos) in [
            ("3s", Some(3_000_000_000)),
            ("1m30s", Some(90_000_000_000)),
            ("1.5h", Some(5_400_000_000_000)),
            ("250ms", Some(250_000_000)),
            ("1.5µs", Some(1_500)),
            ("-2ns", Some(-2)),
            ("0", Some(0)),
            ("", None),
            ("5", None),
            ("s", None),
            ("1x", None),
            ("1.2.3s", None),
            ("999999999h", Some(i64::MAX)),
        ] {
            assert_eq!(parse_go_duration(text), nanos, "{text:?}");
        }
    }

    #[test]
    fn reads_acks_as_nats_server_does() {
        use AckKind::*;
        for (payload, kind) in [
            ("", Ack),
            ("+ACK", Ack),
            ("+OK", Ack),
            ("+NXT", Next(b"")),
            ("+NXT 5", Next(b" 5")),
            ("-NAK", Nak(0)),
            ("-NAK {\"delay\": 5}", Nak(5)),
            ("-NAK 2s", Nak(2_000_000_000)),
            ("-NAK soon", Nak(0)),
            ("+WPI", InProgress),
            ("+TERM", Term),
            ("+TERM no use", Term),
            ("+ack", Unknown),
            ("+ACK ", Unknown),
            ("hello", Unknown),
        ] {
            assert_eq!(AckKind::parse(payload.as_bytes()), kind, "{payload:?}");
        }
    }

    #[test]
    fn reads_pull_requests_in_every_form() {
        let batch = |body: &str| PullRequest::parse(body.as_bytes()).map(|r| r.batch);
        assert_eq!(batch(""), Ok(1));
        assert_eq!(batch(" 7 "), Ok(7));
        assert_eq!(batch("what?"), Ok(1));
        assert_eq!(batch(r#"{"batch": 3, "no_wait": true}"#), Ok(3));
        assert!(batch(r#"{"batch": "#).is_err());
        assert!(batch(r#"{"batch": 1, "expires": 10, "idle_heartbeat": 6}"#).is_err());
    }

    #[test]
    fn overlapping_subjects() {
        assert!(subject_is_subset(b"a.b", b"a.b"));
        assert!(subject_is_subset(b"a.b", b"a.*"));
        assert!(subject_is_subset(b"a.*", b"a.>"));
        assert!(subject_is_subset(b"a.b.c", b">"));
        assert!(subject_is_subset(b"a.*", b"*.*"));
        assert!(!subject_is_subset(b"a.>", b"a.*"));
        assert!(!subject_is_subset(b"a.*", b"a.b"));
        assert!(!subject_is_subset(b"a", b"a.b"));
        assert!(!subject_is_subset(b"a.b", b"a"));
        assert!(!subject_is_subset(b"a.b", b"a.c"));
        assert!(subjects_overlap(b"a.b", b"a.b"));
        assert!(subjects_overlap(b"a.*", b"a.b"));
        assert!(subjects_overlap(b"a.b", b"*.b"));
        assert!(subjects_overlap(b"a.>", b"a.b.c"));
        assert!(subjects_overlap(b"a.b.>", b"a.>"));
        assert!(subjects_overlap(b">", b"x"));
        assert!(!subjects_overlap(b"a.>", b"a"));
        assert!(!subjects_overlap(b"a.*", b"b.*"));
        assert!(!subjects_overlap(b"a.b", b"a.b.c"));
    }

    #[test]
    fn matches_subjects_with_wildcards() {
        assert!(subject_matches(b"a.b", b"a.b"));
        assert!(subject_matches(b"a.*", b"a.b"));
        assert!(subject_matches(b"a.>", b"a.b.c"));
        assert!(!subject_matches(b"a.>", b"a"));
        assert!(!subject_matches(b"a.*", b"a.b.c"));
        assert!(!subject_matches(b"a.b", b"a.bc"));
    }

    #[test]
    fn reads_headers_case_insensitively() {
        let h = b"NATS/1.0\r\nNats-Msg-Id: m-1\r\nKV-Operation: DEL\r\n\r\n";
        assert_eq!(header(h, "nats-msg-id"), Some("m-1"));
        assert_eq!(header(h, "KV-Operation"), Some("DEL"));
        assert_eq!(header(h, "Missing"), None);
        assert_eq!(
            header_lines(h),
            b"Nats-Msg-Id: m-1\r\nKV-Operation: DEL\r\n".as_slice()
        );
    }

    #[test]
    fn formats_and_parses_times_with_nanoseconds() {
        let t = 1_765_280_000_123_456_789;
        assert_eq!(rfc3339(t), "2025-12-09T11:33:20.123456789Z");
        assert_eq!(parse_rfc3339(&rfc3339(t)), Some(t));
        assert_eq!(
            parse_rfc3339("2025-12-09T12:33:20.5+01:00"),
            Some(1_765_280_000_500_000_000)
        );
    }

    #[test]
    fn echoes_unknown_stream_settings() {
        let mut config: StreamConfig =
            serde_json::from_str(r#"{"name":"S","deny_delete":true}"#).unwrap();
        config.normalize();
        let back = serde_json::to_value(&config).unwrap();
        assert_eq!(back["deny_delete"], true);
        assert_eq!(back["subjects"], json!(["S"]));
        assert_eq!(back["max_msgs"], -1);
        assert_eq!(back["duplicate_window"], DEFAULT_DUPLICATE_WINDOW);
    }
}
