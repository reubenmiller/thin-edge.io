//! What the broker reads from its state directory on start, damaged: stream
//! segments, head.json, stream and consumer configurations, and the MQTT
//! session queue, retained messages and mqtt.dat, also those kept in RAM
#![no_main]

use arbitrary::Arbitrary;
use camino::Utf8Path;
use tedge_broker::fuzzing::JetStreamHarness;
use tedge_broker::fuzzing::StoreConfig;
use tedge_broker::fuzzing::StreamStore;

#[derive(Arbitrary, Debug)]
struct Input {
    place: Place,
    segments: Vec<(SegmentName, Vec<Record>, Option<Vec<u8>>)>,
    head: Option<Head>,
    stream_config: Option<Json>,
    consumer: Option<Json>,
    mqtt_dat: Option<Vec<u8>>,
    limits: (Option<u8>, Option<u16>, Option<u8>),
    ops: Vec<StoreOp>,
}

/// Whose segments they are
#[derive(Arbitrary, Debug)]
enum Place {
    /// A store opened on its own, then used
    Store,
    /// The messages of stream S
    Stream,
    MqttQueue,
    MqttRetained,
}

#[derive(Arbitrary, Debug)]
enum SegmentName {
    Seq(u8),
    Any(u64),
    Zero,
    Max,
    Raw(String),
}

#[derive(Arbitrary, Debug)]
enum Record {
    Message {
        ts_delta: i64,
        subject: Vec<u8>,
        headers: Option<Vec<u8>>,
        payload: Vec<u8>,
    },
    /// What the MQTT logs write: a client id or subject, and a record body
    Mqtt {
        subject: Small,
        qos: u8,
        retain: u8,
        topic: Vec<u8>,
        payload: Vec<u8>,
        order: Option<u64>,
    },
    Delete(u64),
    Skip(u64),
    /// A record with any body, and a valid checksum
    Body(Vec<u8>),
    /// A record with any length and checksum
    Raw(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
enum Small {
    A,
    B,
    Other(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
enum Head {
    FirstSeq(u64),
    Raw(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(u64),
    Neg(i64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(Key, Json)>),
}

#[derive(Arbitrary, Debug)]
enum Key {
    Config,
    Created,
    State,
    Delivered,
    AckFloor,
    Pending,
    Dseq,
    NextSeq,
    Initial,
    Name,
    DurableName,
    Subjects,
    AckPolicy,
    DeliverPolicy,
    FilterSubject,
    MaxMsgs,
    MaxAge,
    MaxMsgsPerSubject,
    DuplicateWindow,
    Retention,
    Seq(u64),
    Other(String),
}

#[derive(Arbitrary, Debug)]
enum StoreOp {
    Get(u64),
    NextFrom(u64),
    SeqAtTime(i64),
    LastForSubject(Small),
    Append(Small, Option<Vec<u8>>, Vec<u8>, i64),
    Delete(u64),
    Purge,
    PurgeBefore(u64),
    Sync,
    CountFrom(u64),
    Expire(i64),
    Reopen,
}

impl Small {
    fn bytes(&self) -> &[u8] {
        match self {
            Small::A => b"a",
            Small::B => b"b",
            Small::Other(b) => b,
        }
    }
}

impl Json {
    fn value(&self) -> serde_json::Value {
        match self {
            Json::Null => serde_json::Value::Null,
            Json::Bool(b) => (*b).into(),
            Json::Num(n) => (*n).into(),
            Json::Neg(n) => (*n).into(),
            Json::Str(s) => s.as_str().into(),
            Json::Array(items) => items.iter().map(Json::value).collect(),
            Json::Object(entries) => entries
                .iter()
                .map(|(k, v)| (k.text(), v.value()))
                .collect::<serde_json::Map<_, _>>()
                .into(),
        }
    }
}

impl Key {
    fn text(&self) -> String {
        match self {
            Key::Config => "config",
            Key::Created => "created",
            Key::State => "state",
            Key::Delivered => "delivered",
            Key::AckFloor => "ack_floor",
            Key::Pending => "pending",
            Key::Dseq => "dseq",
            Key::NextSeq => "next_seq",
            Key::Initial => "initial",
            Key::Name => "name",
            Key::DurableName => "durable_name",
            Key::Subjects => "subjects",
            Key::AckPolicy => "ack_policy",
            Key::DeliverPolicy => "deliver_policy",
            Key::FilterSubject => "filter_subject",
            Key::MaxMsgs => "max_msgs",
            Key::MaxAge => "max_age",
            Key::MaxMsgsPerSubject => "max_msgs_per_subject",
            Key::DuplicateWindow => "duplicate_window",
            Key::Retention => "retention",
            Key::Seq(n) => return n.to_string(),
            Key::Other(s) => s,
        }
        .to_string()
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// As the store's record format (src/store/record.rs) has it
fn encode(out: &mut Vec<u8>, record: &Record) {
    let mut body = Vec::new();
    match record {
        Record::Message {
            ts_delta,
            subject,
            headers,
            payload,
        } => {
            body.push(if headers.is_some() { 2 } else { 1 });
            put_varint(&mut body, ((ts_delta << 1) ^ (ts_delta >> 63)) as u64);
            put_varint(&mut body, subject.len() as u64);
            if let Some(h) = headers {
                put_varint(&mut body, h.len() as u64);
            }
            body.extend_from_slice(subject);
            if let Some(h) = headers {
                body.extend_from_slice(h);
            }
            body.extend_from_slice(payload);
        }
        Record::Mqtt {
            subject,
            qos,
            retain,
            topic,
            payload,
            order,
        } => {
            body.push(if order.is_some() { 2 } else { 1 });
            put_varint(&mut body, 2);
            put_varint(&mut body, subject.bytes().len() as u64);
            if order.is_some() {
                put_varint(&mut body, 8);
            }
            body.extend_from_slice(subject.bytes());
            if let Some(order) = order {
                body.extend_from_slice(&order.to_be_bytes());
            }
            body.push(*qos);
            body.push(*retain);
            body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
            body.extend_from_slice(topic);
            body.extend_from_slice(payload);
        }
        Record::Delete(seq) => {
            body.push(3);
            put_varint(&mut body, *seq);
        }
        Record::Skip(count) => {
            body.push(4);
            put_varint(&mut body, *count);
        }
        Record::Body(b) => body.extend_from_slice(b),
        Record::Raw(raw) => {
            out.extend_from_slice(raw);
            return;
        }
    }
    put_varint(out, body.len() as u64 + 4);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
}

fn write_segments(dir: &Utf8Path, input: &Input) {
    std::fs::create_dir_all(dir).unwrap();
    for (name, records, tail) in input.segments.iter().take(4) {
        let name = match name {
            SegmentName::Seq(n) => format!("{:020}.seg", n),
            SegmentName::Any(n) => format!("{n:020}.seg"),
            SegmentName::Zero => "00000000000000000000.seg".to_string(),
            SegmentName::Max => format!("{}.seg", u64::MAX),
            SegmentName::Raw(s)
                if !s.contains(['/', '\\', '\0']) && !s.is_empty() && s != "." && s != ".." =>
            {
                s.clone()
            }
            SegmentName::Raw(_) => continue,
        };
        let mut data = Vec::new();
        for record in records {
            encode(&mut data, record);
        }
        if let Some(tail) = tail {
            data.extend_from_slice(tail);
        }
        let _ = std::fs::write(dir.join(name), data);
    }
    match &input.head {
        Some(Head::FirstSeq(n)) => {
            std::fs::write(dir.join("head.json"), format!("{{\"first_seq\":{n}}}")).unwrap()
        }
        Some(Head::Raw(raw)) => std::fs::write(dir.join("head.json"), raw).unwrap(),
        None => {}
    }
}

fn store_config(input: &Input) -> StoreConfig {
    let (msgs, bytes, age) = input.limits;
    StoreConfig {
        max_msgs: msgs.map(u64::from),
        max_bytes: bytes.map(u64::from),
        max_age: age.map(|s| std::time::Duration::from_millis(u64::from(s))),
        segment_size: 256,
        ..StoreConfig::default()
    }
}

libfuzzer_sys::fuzz_target!(|input: Input| {
    let tmp = tempfile::tempdir().unwrap();
    let dir = Utf8Path::from_path(tmp.path()).unwrap();
    match input.place {
        Place::Store => {
            let msgs = dir.join("msgs");
            write_segments(&msgs, &input);
            let Ok(mut store) = StreamStore::open(&msgs, store_config(&input)) else {
                return;
            };
            for op in input.ops.iter().take(32) {
                let state = store.state();
                assert!(state.first_seq <= state.last_seq.saturating_add(1));
                let result = match op {
                    StoreOp::Get(seq) => store.get(*seq).map(drop),
                    StoreOp::NextFrom(seq) => store.next_from(*seq).map(drop),
                    StoreOp::SeqAtTime(ts) => store.seq_at_time(*ts).map(drop),
                    StoreOp::LastForSubject(s) => store.last_for_subject(s.bytes()).map(drop),
                    StoreOp::Append(s, h, p, ts) => {
                        store.append(s.bytes(), h.as_deref(), p, *ts).map(drop)
                    }
                    StoreOp::Delete(seq) => store.delete(*seq).map(drop),
                    StoreOp::Purge => store.purge().map(drop),
                    StoreOp::PurgeBefore(seq) => store.purge_before(*seq).map(drop),
                    StoreOp::Sync => store.sync(),
                    StoreOp::CountFrom(seq) => {
                        assert!(store.count_from(*seq) <= store.state().msgs);
                        Ok(())
                    }
                    StoreOp::Expire(now) => store.expire(*now),
                    StoreOp::Reopen => {
                        drop(store);
                        match StreamStore::open(&msgs, store_config(&input)) {
                            Ok(s) => {
                                store = s;
                                Ok(())
                            }
                            Err(_) => return,
                        }
                    }
                };
                if result.is_err() {
                    return;
                }
            }
        }
        Place::Stream => {
            let stream = dir.join("jetstream").join("S");
            write_segments(&stream.join("msgs"), &input);
            if let Some(config) = &input.stream_config {
                std::fs::write(stream.join("config.json"), config.value().to_string()).unwrap();
            }
            if let Some(consumer) = &input.consumer {
                let consumers = stream.join("consumers");
                std::fs::create_dir_all(&consumers).unwrap();
                std::fs::write(consumers.join("C.json"), consumer.value().to_string()).unwrap();
            }
            let Ok(mut js) = JetStreamHarness::open(dir) else {
                return;
            };
            // Use what was restored.
            js.set_interest(true);
            for (subject, payload) in [
                (&b"$JS.API.STREAM.INFO.S"[..], &b""[..]),
                (b"$JS.API.CONSUMER.INFO.S.C", b""),
                (b"$JS.API.CONSUMER.MSG.NEXT.S.C", b"{\"batch\":3}"),
                (b"$JS.API.STREAM.MSG.GET.S", b"{\"last_by_subj\":\"a\"}"),
                (b"$JS.API.DIRECT.GET.S", b"{\"seq\":1}"),
            ] {
                js.handle(subject, Some(b"_INBOX.r"), None, payload);
            }
            js.handle(b"a", Some(b"_INBOX.r"), None, b"x");
            js.handle(b"$JS.ACK.S.C.1.1.1.0.0", None, None, b"+ACK");
            js.commit();
            js.tick();
            js.close();
            if let Ok(js) = JetStreamHarness::open(dir) {
                js.close();
            }
        }
        Place::MqttQueue | Place::MqttRetained => {
            let name = match input.place {
                Place::MqttQueue => "mqtt-queue",
                _ => "mqtt-retained",
            };
            write_segments(&dir.join(name), &input);
            // Every second file is one of the log in RAM, which has names of its own
            let ram = dir.join("recent").join(name);
            std::fs::create_dir_all(&ram).unwrap();
            for (i, file) in dir.join(name).read_dir_utf8().unwrap().enumerate() {
                let file = file.unwrap();
                if let (1, Some(stem)) = (i % 2, file.file_name().strip_suffix(".seg")) {
                    std::fs::rename(file.path(), ram.join(format!("{stem}.log"))).unwrap();
                }
            }
            if let Some(dat) = &input.mqtt_dat {
                std::fs::write(dir.join("mqtt.dat"), dat).unwrap();
            }
            tedge_broker::fuzzing::open_state(dir);
            tedge_broker::fuzzing::open_state(dir);
        }
    }
});
