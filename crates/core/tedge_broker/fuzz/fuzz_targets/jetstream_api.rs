//! JetStream API requests, publishes and acks, handled by the engine with a
//! store in a temporary directory, and the engine reopened from what it saved
#![no_main]

use arbitrary::Arbitrary;
use camino::Utf8Path;
use tedge_broker::fuzzing::JetStreamHarness;

#[derive(Arbitrary, Debug)]
enum Op {
    Api {
        api: Api,
        payload: Payload,
        reply: bool,
    },
    /// Anything below `$JS.API.`
    RawApi {
        tokens: Vec<Token>,
        payload: Payload,
    },
    Publish {
        subject: Token,
        last: Token,
        headers: Vec<(HeaderName, Token)>,
        payload: Vec<u8>,
        reply: bool,
    },
    Ack {
        stream: Name,
        consumer: Name,
        numbers: [Num; 5],
        kind: AckKind,
        reply: bool,
    },
    Interest(bool),
    Commit,
    Tick,
    Reopen,
}

#[derive(Arbitrary, Debug)]
enum Api {
    Info,
    StreamCreate(Name),
    StreamUpdate(Name),
    StreamInfo(Name),
    StreamDelete(Name),
    StreamPurge(Name),
    StreamNames,
    StreamList,
    MsgGet(Name),
    MsgDelete(Name),
    DirectGet(Name),
    DirectGetLast(Name, Token),
    ConsumerCreate(Name, Option<Name>, Option<Token>),
    DurableCreate(Name, Name),
    ConsumerInfo(Name, Name),
    ConsumerDelete(Name, Name),
    ConsumerNames(Name),
    ConsumerList(Name),
    Next(Name, Name),
}

/// Stream and consumer names: mostly a few that collide
#[derive(Arbitrary, Debug)]
enum Name {
    S,
    T,
    C,
    D,
    Other(String),
}

#[derive(Arbitrary, Debug)]
enum Token {
    A,
    B,
    Star,
    Gt,
    Other(String),
}

#[derive(Arbitrary, Debug)]
enum HeaderName {
    MsgId,
    ExpectedStream,
    ExpectedLastSequence,
    ExpectedLastSubjectSequence,
    Other(String),
}

#[derive(Arbitrary, Debug)]
enum AckKind {
    Ack,
    Empty,
    Nak,
    Progress,
    Term,
    Next,
    Other(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
enum Num {
    Small(u8),
    Any(i64),
    Max,
    Min,
}

#[derive(Arbitrary, Debug)]
enum Payload {
    Empty,
    Json(Json),
    Raw(Vec<u8>),
}

/// JSON with the keys and values the API reads, and some it does not
#[derive(Arbitrary, Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(Num),
    Float(f64),
    Str(Value),
    Array(Vec<Json>),
    Object(Vec<(Key, Json)>),
}

#[derive(Arbitrary, Debug)]
enum Key {
    Name,
    Subjects,
    Retention,
    MaxConsumers,
    MaxMsgs,
    MaxBytes,
    MaxAge,
    MaxMsgsPerSubject,
    MaxMsgSize,
    Discard,
    Storage,
    NumReplicas,
    DuplicateWindow,
    AllowDirect,
    Config,
    Action,
    DurableName,
    DeliverPolicy,
    OptStartSeq,
    OptStartTime,
    AckPolicy,
    AckWait,
    MaxDeliver,
    FilterSubject,
    FilterSubjects,
    DeliverSubject,
    IdleHeartbeat,
    HeadersOnly,
    InactiveThreshold,
    MaxAckPending,
    Batch,
    Expires,
    NoWait,
    Seq,
    LastBySubj,
    NextBySubj,
    Filter,
    Offset,
    Subject,
    Other(String),
}

#[derive(Arbitrary, Debug)]
enum Value {
    S,
    T,
    C,
    A,
    AGt,
    AStar,
    Gt,
    WorkQueue,
    Limits,
    Interest,
    New,
    Old,
    File,
    Memory,
    All,
    Explicit,
    None,
    Last,
    LastPerSubject,
    ByStartSequence,
    ByStartTime,
    Time,
    Create,
    Update,
    Empty,
    Other(String),
}

impl Name {
    fn text(&self) -> &str {
        match self {
            Name::S => "S",
            Name::T => "T",
            Name::C => "C",
            Name::D => "D",
            Name::Other(s) => s,
        }
    }
}

impl Token {
    fn text(&self) -> &str {
        match self {
            Token::A => "a",
            Token::B => "b",
            Token::Star => "*",
            Token::Gt => ">",
            Token::Other(s) => s,
        }
    }
}

impl Num {
    fn value(&self) -> serde_json::Value {
        match self {
            Num::Small(n) => (*n).into(),
            Num::Any(n) => (*n).into(),
            Num::Max => u64::MAX.into(),
            Num::Min => i64::MIN.into(),
        }
    }

    fn text(&self) -> String {
        self.value().to_string()
    }
}

impl Key {
    fn text(&self) -> &str {
        match self {
            Key::Name => "name",
            Key::Subjects => "subjects",
            Key::Retention => "retention",
            Key::MaxConsumers => "max_consumers",
            Key::MaxMsgs => "max_msgs",
            Key::MaxBytes => "max_bytes",
            Key::MaxAge => "max_age",
            Key::MaxMsgsPerSubject => "max_msgs_per_subject",
            Key::MaxMsgSize => "max_msg_size",
            Key::Discard => "discard",
            Key::Storage => "storage",
            Key::NumReplicas => "num_replicas",
            Key::DuplicateWindow => "duplicate_window",
            Key::AllowDirect => "allow_direct",
            Key::Config => "config",
            Key::Action => "action",
            Key::DurableName => "durable_name",
            Key::DeliverPolicy => "deliver_policy",
            Key::OptStartSeq => "opt_start_seq",
            Key::OptStartTime => "opt_start_time",
            Key::AckPolicy => "ack_policy",
            Key::AckWait => "ack_wait",
            Key::MaxDeliver => "max_deliver",
            Key::FilterSubject => "filter_subject",
            Key::FilterSubjects => "filter_subjects",
            Key::DeliverSubject => "deliver_subject",
            Key::IdleHeartbeat => "idle_heartbeat",
            Key::HeadersOnly => "headers_only",
            Key::InactiveThreshold => "inactive_threshold",
            Key::MaxAckPending => "max_ack_pending",
            Key::Batch => "batch",
            Key::Expires => "expires",
            Key::NoWait => "no_wait",
            Key::Seq => "seq",
            Key::LastBySubj => "last_by_subj",
            Key::NextBySubj => "next_by_subj",
            Key::Filter => "filter",
            Key::Offset => "offset",
            Key::Subject => "subject",
            Key::Other(s) => s,
        }
    }
}

impl Value {
    fn text(&self) -> &str {
        match self {
            Value::S => "S",
            Value::T => "T",
            Value::C => "C",
            Value::A => "a",
            Value::AGt => "a.>",
            Value::AStar => "a.*",
            Value::Gt => ">",
            Value::WorkQueue => "workqueue",
            Value::Limits => "limits",
            Value::Interest => "interest",
            Value::New => "new",
            Value::Old => "old",
            Value::File => "file",
            Value::Memory => "memory",
            Value::All => "all",
            Value::Explicit => "explicit",
            Value::None => "none",
            Value::Last => "last",
            Value::LastPerSubject => "last_per_subject",
            Value::ByStartSequence => "by_start_sequence",
            Value::ByStartTime => "by_start_time",
            Value::Time => "2024-01-01T00:00:00.000000001Z",
            Value::Create => "create",
            Value::Update => "update",
            Value::Empty => "",
            Value::Other(s) => s,
        }
    }
}

impl Json {
    fn value(&self) -> serde_json::Value {
        match self {
            Json::Null => serde_json::Value::Null,
            Json::Bool(b) => (*b).into(),
            Json::Num(n) => n.value(),
            Json::Float(f) => {
                serde_json::Number::from_f64(*f).map_or(serde_json::Value::Null, Into::into)
            }
            Json::Str(s) => s.text().into(),
            Json::Array(items) => items.iter().map(Json::value).collect(),
            Json::Object(entries) => entries
                .iter()
                .map(|(k, v)| (k.text().to_string(), v.value()))
                .collect::<serde_json::Map<_, _>>()
                .into(),
        }
    }
}

impl Payload {
    fn bytes(&self) -> Vec<u8> {
        match self {
            Payload::Empty => Vec::new(),
            Payload::Json(json) => json.value().to_string().into_bytes(),
            Payload::Raw(raw) => raw.clone(),
        }
    }
}

impl Api {
    fn subject(&self) -> String {
        let s = match self {
            Api::Info => "INFO".to_string(),
            Api::StreamCreate(n) => format!("STREAM.CREATE.{}", n.text()),
            Api::StreamUpdate(n) => format!("STREAM.UPDATE.{}", n.text()),
            Api::StreamInfo(n) => format!("STREAM.INFO.{}", n.text()),
            Api::StreamDelete(n) => format!("STREAM.DELETE.{}", n.text()),
            Api::StreamPurge(n) => format!("STREAM.PURGE.{}", n.text()),
            Api::StreamNames => "STREAM.NAMES".to_string(),
            Api::StreamList => "STREAM.LIST".to_string(),
            Api::MsgGet(n) => format!("STREAM.MSG.GET.{}", n.text()),
            Api::MsgDelete(n) => format!("STREAM.MSG.DELETE.{}", n.text()),
            Api::DirectGet(n) => format!("DIRECT.GET.{}", n.text()),
            Api::DirectGetLast(n, t) => format!("DIRECT.GET.{}.a.{}", n.text(), t.text()),
            Api::ConsumerCreate(s, None, _) => format!("CONSUMER.CREATE.{}", s.text()),
            Api::ConsumerCreate(s, Some(c), None) => {
                format!("CONSUMER.CREATE.{}.{}", s.text(), c.text())
            }
            Api::ConsumerCreate(s, Some(c), Some(f)) => {
                format!("CONSUMER.CREATE.{}.{}.a.{}", s.text(), c.text(), f.text())
            }
            Api::DurableCreate(s, c) => {
                format!("CONSUMER.DURABLE.CREATE.{}.{}", s.text(), c.text())
            }
            Api::ConsumerInfo(s, c) => format!("CONSUMER.INFO.{}.{}", s.text(), c.text()),
            Api::ConsumerDelete(s, c) => format!("CONSUMER.DELETE.{}.{}", s.text(), c.text()),
            Api::ConsumerNames(s) => format!("CONSUMER.NAMES.{}", s.text()),
            Api::ConsumerList(s) => format!("CONSUMER.LIST.{}", s.text()),
            Api::Next(s, c) => format!("CONSUMER.MSG.NEXT.{}.{}", s.text(), c.text()),
        };
        format!("$JS.API.{s}")
    }
}

fn headers(headers: &[(HeaderName, Token)]) -> Option<Vec<u8>> {
    if headers.is_empty() {
        return None;
    }
    let mut h = b"NATS/1.0\r\n".to_vec();
    for (name, value) in headers {
        let name = match name {
            HeaderName::MsgId => "Nats-Msg-Id",
            HeaderName::ExpectedStream => "Nats-Expected-Stream",
            HeaderName::ExpectedLastSequence => "Nats-Expected-Last-Sequence",
            HeaderName::ExpectedLastSubjectSequence => "Nats-Expected-Last-Subject-Sequence",
            HeaderName::Other(s) => s,
        };
        h.extend_from_slice(format!("{name}: {}\r\n", value.text()).as_bytes());
    }
    h.extend_from_slice(b"\r\n");
    Some(h)
}

const REPLY: &[u8] = b"_INBOX.fuzz";

libfuzzer_sys::fuzz_target!(|ops: Vec<Op>| {
    let dir = tempfile::tempdir().unwrap();
    let dir = Utf8Path::from_path(dir.path()).unwrap();
    let mut js = JetStreamHarness::open(dir).expect("an empty store opens");
    for op in ops.iter().take(64) {
        match op {
            Op::Api {
                api,
                payload,
                reply,
            } => {
                let reply = reply.then_some(REPLY);
                js.handle(api.subject().as_bytes(), reply, None, &payload.bytes());
            }
            Op::RawApi { tokens, payload } => {
                let mut subject = "$JS.API".to_string();
                for t in tokens {
                    subject.push('.');
                    subject.push_str(t.text());
                }
                js.handle(subject.as_bytes(), Some(REPLY), None, &payload.bytes());
            }
            Op::Publish {
                subject,
                last,
                headers: h,
                payload,
                reply,
            } => {
                let subject = format!("{}.{}", subject.text(), last.text());
                let reply = reply.then_some(REPLY);
                js.handle(subject.as_bytes(), reply, headers(h).as_deref(), payload);
            }
            Op::Ack {
                stream,
                consumer,
                numbers,
                kind,
                reply,
            } => {
                let mut subject = format!("$JS.ACK.{}.{}", stream.text(), consumer.text());
                for n in numbers {
                    subject.push('.');
                    subject.push_str(&n.text());
                }
                let payload: &[u8] = match kind {
                    AckKind::Ack => b"+ACK",
                    AckKind::Empty => b"",
                    AckKind::Nak => b"-NAK",
                    AckKind::Progress => b"+WPI",
                    AckKind::Term => b"+TERM",
                    AckKind::Next => b"+NXT {\"batch\":2}",
                    AckKind::Other(raw) => raw,
                };
                let reply = reply.then_some(REPLY);
                js.handle(subject.as_bytes(), reply, None, payload);
            }
            Op::Interest(on) => js.set_interest(*on),
            Op::Commit => js.commit(),
            Op::Tick => js.tick(),
            Op::Reopen => js = reopen(js, dir),
        }
    }
    reopen(js, dir).close();
});

/// Stops the engine and starts it again: every stream must come back
fn reopen(js: JetStreamHarness, dir: &Utf8Path) -> JetStreamHarness {
    let before = js.streams();
    js.close();
    let js = JetStreamHarness::open(dir).expect("a store the engine wrote opens");
    assert_eq!(js.streams(), before, "streams changed across a restart");
    js
}
