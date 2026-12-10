//! NATS and MQTT clients talking to one broker at the same time: what each
//! sends is mostly well-formed operations and packets, so the fuzzer gets
//! past the parsers into subscriptions, routing, sessions and permissions
#![no_main]

use arbitrary::Arbitrary;
use camino::Utf8Path;
use tedge_broker::fuzzing::Protocol;

#[derive(Arbitrary, Debug)]
struct Input {
    config: Config,
    persist: bool,
    steps: Vec<(u8, Step)>,
}

/// Broker configurations: open, with users and permissions, or anything
#[derive(Arbitrary, Debug)]
enum Config {
    Open,
    Users,
    Token,
    Small,
    Text(String),
}

#[derive(Arbitrary, Debug)]
enum Step {
    Nats(Vec<NatsOp>),
    Mqtt(Vec<MqttPacket>),
}

#[derive(Arbitrary, Debug)]
enum NatsOp {
    Connect {
        user: Option<Word>,
        pass: Option<Word>,
        headers: bool,
        echo: bool,
        no_responders: bool,
        verbose: bool,
    },
    Pub {
        subject: Subject,
        reply: Option<Subject>,
        payload: Vec<u8>,
    },
    HPub {
        subject: Subject,
        reply: Option<Subject>,
        headers: Vec<u8>,
        payload: Vec<u8>,
    },
    Sub {
        subject: Subject,
        queue: Option<Word>,
        sid: u8,
    },
    Unsub {
        sid: u8,
        max: Option<u8>,
    },
    Ping,
    Pong,
    Raw(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
enum MqttPacket {
    Connect {
        level: u8,
        client_id: Word,
        clean: bool,
        keep_alive: u8,
        will: Option<(Topic, Vec<u8>, u8, bool)>,
        user: Option<Word>,
        pass: Option<Word>,
    },
    Publish {
        topic: Topic,
        payload: Vec<u8>,
        qos: u8,
        retain: bool,
        dup: bool,
        pid: u16,
    },
    PubAck(u16),
    PubRec(u16),
    PubRel(u16),
    PubComp(u16),
    Subscribe(u16, Vec<(Topic, u8)>),
    Unsubscribe(u16, Vec<Topic>),
    PingReq,
    Disconnect,
    Raw(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
enum Word {
    Alice,
    Bob,
    Secret,
    Device,
    Other(String),
}

#[derive(Arbitrary, Debug)]
enum Subject {
    Tokens(Vec<SubjectToken>),
    Raw(String),
}

#[derive(Arbitrary, Debug)]
enum SubjectToken {
    A,
    B,
    Te,
    Star,
    Gt,
    Slash,
    Inbox,
    Dollar,
    Other(String),
}

#[derive(Arbitrary, Debug)]
enum Topic {
    Levels(Vec<TopicLevel>),
    Raw(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
enum TopicLevel {
    A,
    B,
    Te,
    Plus,
    Hash,
    Empty,
    Dot,
    Star,
    Dollar,
    Other(String),
}

impl Word {
    fn text(&self) -> &str {
        match self {
            Word::Alice => "alice",
            Word::Bob => "bob",
            Word::Secret => "secret",
            Word::Device => "device",
            Word::Other(s) => s,
        }
    }
}

impl Subject {
    fn text(&self) -> String {
        match self {
            Subject::Tokens(tokens) if !tokens.is_empty() => tokens
                .iter()
                .map(|t| match t {
                    SubjectToken::A => "a",
                    SubjectToken::B => "b",
                    SubjectToken::Te => "te",
                    SubjectToken::Star => "*",
                    SubjectToken::Gt => ">",
                    SubjectToken::Slash => "/",
                    SubjectToken::Inbox => "_INBOX",
                    SubjectToken::Dollar => "$MQTT",
                    SubjectToken::Other(s) => s,
                })
                .collect::<Vec<_>>()
                .join("."),
            Subject::Tokens(_) => "a".to_string(),
            Subject::Raw(s) => s.clone(),
        }
    }
}

impl Topic {
    fn bytes(&self) -> Vec<u8> {
        match self {
            Topic::Levels(levels) => levels
                .iter()
                .map(|l| match l {
                    TopicLevel::A => "a",
                    TopicLevel::B => "b",
                    TopicLevel::Te => "te",
                    TopicLevel::Plus => "+",
                    TopicLevel::Hash => "#",
                    TopicLevel::Empty => "",
                    TopicLevel::Dot => "x.y",
                    TopicLevel::Star => "*",
                    TopicLevel::Dollar => "$SYS",
                    TopicLevel::Other(s) => s,
                })
                .collect::<Vec<_>>()
                .join("/")
                .into_bytes(),
            Topic::Raw(raw) => raw.clone(),
        }
    }
}

fn nats(ops: &[NatsOp]) -> Vec<u8> {
    let mut out = Vec::new();
    for op in ops {
        match op {
            NatsOp::Connect {
                user,
                pass,
                headers,
                echo,
                no_responders,
                verbose,
            } => {
                let mut c = serde_json::json!({
                    "headers": headers, "echo": echo, "no_responders": no_responders,
                    "verbose": verbose, "protocol": 1,
                });
                if let Some(u) = user {
                    c["user"] = u.text().into();
                }
                if let Some(p) = pass {
                    c["pass"] = p.text().into();
                    c["auth_token"] = p.text().into();
                }
                out.extend_from_slice(format!("CONNECT {c}\r\n").as_bytes());
            }
            NatsOp::Pub {
                subject,
                reply,
                payload,
            } => {
                let reply = reply
                    .as_ref()
                    .map(|r| format!(" {}", r.text()))
                    .unwrap_or_default();
                out.extend_from_slice(
                    format!("PUB {}{reply} {}\r\n", subject.text(), payload.len()).as_bytes(),
                );
                out.extend_from_slice(payload);
                out.extend_from_slice(b"\r\n");
            }
            NatsOp::HPub {
                subject,
                reply,
                headers,
                payload,
            } => {
                let reply = reply
                    .as_ref()
                    .map(|r| format!(" {}", r.text()))
                    .unwrap_or_default();
                let mut h = b"NATS/1.0\r\n".to_vec();
                h.extend_from_slice(headers);
                h.extend_from_slice(b"\r\n\r\n");
                out.extend_from_slice(
                    format!(
                        "HPUB {}{reply} {} {}\r\n",
                        subject.text(),
                        h.len(),
                        h.len() + payload.len()
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(&h);
                out.extend_from_slice(payload);
                out.extend_from_slice(b"\r\n");
            }
            NatsOp::Sub {
                subject,
                queue,
                sid,
            } => {
                let queue = queue
                    .as_ref()
                    .map(|q| format!(" {}", q.text()))
                    .unwrap_or_default();
                out.extend_from_slice(
                    format!("SUB {}{queue} {sid}\r\n", subject.text()).as_bytes(),
                );
            }
            NatsOp::Unsub { sid, max } => {
                let max = max.map(|m| format!(" {m}")).unwrap_or_default();
                out.extend_from_slice(format!("UNSUB {sid}{max}\r\n").as_bytes());
            }
            NatsOp::Ping => out.extend_from_slice(b"PING\r\n"),
            NatsOp::Pong => out.extend_from_slice(b"PONG\r\n"),
            NatsOp::Raw(raw) => out.extend_from_slice(raw),
        }
    }
    out
}

fn string(out: &mut Vec<u8>, s: &[u8]) {
    let s = &s[..s.len().min(u16::MAX as usize)];
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s);
}

fn packet(out: &mut Vec<u8>, first: u8, body: &[u8]) {
    out.push(first);
    let mut len = body.len();
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(body);
}

fn mqtt(packets: &[MqttPacket]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in packets {
        let mut body = Vec::new();
        match p {
            MqttPacket::Connect {
                level,
                client_id,
                clean,
                keep_alive,
                will,
                user,
                pass,
            } => {
                let level = match level % 4 {
                    0 | 1 => 4,
                    2 => 3,
                    _ => *level,
                };
                string(&mut body, if level == 3 { b"MQIsdp" } else { b"MQTT" });
                body.push(level);
                let mut flags = u8::from(*clean) << 1;
                if let Some((_, _, qos, retain)) = will {
                    flags |= 4 | ((qos & 3) << 3) | (u8::from(*retain) << 5);
                }
                if user.is_some() {
                    flags |= 0x80;
                }
                if pass.is_some() {
                    flags |= 0x40;
                }
                body.push(flags);
                body.extend_from_slice(&u16::from(*keep_alive).to_be_bytes());
                string(&mut body, client_id.text().as_bytes());
                if let Some((topic, payload, _, _)) = will {
                    string(&mut body, &topic.bytes());
                    string(&mut body, payload);
                }
                if let Some(u) = user {
                    string(&mut body, u.text().as_bytes());
                }
                if let Some(p) = pass {
                    string(&mut body, p.text().as_bytes());
                }
                packet(&mut out, 0x10, &body);
            }
            MqttPacket::Publish {
                topic,
                payload,
                qos,
                retain,
                dup,
                pid,
            } => {
                let qos = qos % 3;
                string(&mut body, &topic.bytes());
                if qos > 0 {
                    body.extend_from_slice(&pid.to_be_bytes());
                }
                body.extend_from_slice(payload);
                let flags = (u8::from(*dup) << 3) | (qos << 1) | u8::from(*retain);
                packet(&mut out, 0x30 | flags, &body);
            }
            MqttPacket::PubAck(pid) => packet(&mut out, 0x40, &pid.to_be_bytes()),
            MqttPacket::PubRec(pid) => packet(&mut out, 0x50, &pid.to_be_bytes()),
            MqttPacket::PubRel(pid) => packet(&mut out, 0x62, &pid.to_be_bytes()),
            MqttPacket::PubComp(pid) => packet(&mut out, 0x70, &pid.to_be_bytes()),
            MqttPacket::Subscribe(pid, filters) => {
                body.extend_from_slice(&pid.to_be_bytes());
                for (filter, qos) in filters {
                    string(&mut body, &filter.bytes());
                    body.push(*qos);
                }
                packet(&mut out, 0x82, &body);
            }
            MqttPacket::Unsubscribe(pid, filters) => {
                body.extend_from_slice(&pid.to_be_bytes());
                for filter in filters {
                    string(&mut body, &filter.bytes());
                }
                packet(&mut out, 0xa2, &body);
            }
            MqttPacket::PingReq => packet(&mut out, 0xc0, &[]),
            MqttPacket::Disconnect => packet(&mut out, 0xe0, &[]),
            MqttPacket::Raw(raw) => out.extend_from_slice(raw),
        }
    }
    out
}

const USERS: &str = r#"
authorization {
  token: secret
  users = [
    {user: alice, password: secret}
    {user: bob, password: secret, permissions: {
      publish: {allow: ["a.>", "te.>", "_INBOX.>"], deny: ["a.b"]}
      subscribe: {allow: ["a", "a.>", "te", "te.>", "_INBOX.>"], deny: ["a.*.b"]}
    }}
    {user: device, permissions: {publish: "te.>", subscribe: ["te", "te.>"]}}
    {user: "CN=fuzz", permissions: {publish: {deny: ">"}}}
  ]
}
no_auth_user: device
mqtt { authorization { users = [ {user: alice, password: secret} ] } }
"#;

libfuzzer_sys::fuzz_target!(|input: Input| {
    let config = match &input.config {
        Config::Open => "",
        Config::Users => USERS,
        Config::Token => "authorization { token: secret }",
        Config::Small => "max_payload: 64",
        Config::Text(text) => text,
    };
    let steps: Vec<(u8, Protocol, Vec<u8>)> = input
        .steps
        .iter()
        .take(32)
        .map(|(client, step)| match step {
            Step::Nats(ops) => (*client, Protocol::Nats, nats(ops)),
            Step::Mqtt(packets) => (*client, Protocol::Mqtt, mqtt(packets)),
        })
        .collect();
    let tmp = tempfile::tempdir().unwrap();
    let dir = input
        .persist
        .then(|| Utf8Path::from_path(tmp.path()).unwrap());
    tedge_broker::fuzzing::session(config, dir, &steps);
});
