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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StreamConfig {
    pub name: String,
    #[serde(default)]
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
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl StreamConfig {
    /// Fills in what nats-server fills in when a field is left out
    pub fn normalize(&mut self) {
        if self.subjects.is_empty() {
            self.subjects.push(self.name.clone());
        }
        if self.duplicate_window <= 0 {
            self.duplicate_window = if self.max_age > 0 {
                self.max_age.min(DEFAULT_DUPLICATE_WINDOW)
            } else {
                DEFAULT_DUPLICATE_WINDOW
            };
        }
        self.num_replicas = self.num_replicas.max(1);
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
            if self.ack_wait <= 0 {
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
    /// Nanoseconds
    pub expires: i64,
    pub no_wait: bool,
    /// Nanoseconds
    pub idle_heartbeat: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct MsgGetRequest {
    pub seq: u64,
    pub last_by_subj: Option<String>,
    pub next_by_subj: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PurgeRequest {
    pub filter: Option<String>,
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
}

impl ApiError {
    pub fn new(code: u16, err_code: u32, description: impl Into<String>) -> Self {
        ApiError {
            code,
            err_code,
            description: description.into(),
        }
    }

    pub fn bad_request(description: impl std::fmt::Display) -> Self {
        ApiError::new(400, 10003, format!("bad request: {description}"))
    }

    pub fn stream_not_found() -> Self {
        ApiError::new(404, 10059, "stream not found")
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
    fn overlapping_subjects() {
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
