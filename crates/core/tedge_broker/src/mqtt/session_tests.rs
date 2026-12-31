//! Tests of sessions over whole connections: who is served when a client is
//! stuck, what is kept for an offline client, and what a restart changes

use super::*;
use crate::auth::account::Accounts;
use crate::config::BrokerConfig;
use crate::security::Scope;
use camino::Utf8Path;
use pretty_assertions::assert_eq;
use tokio::io::duplex;
use tokio::io::DuplexStream;
use tokio::time::timeout;

const USERS: &str = r#"
authorization { users = [
  {user: admin, password: a}
  {user: dev, password: d, permissions: {subscribe: {allow: [">"], deny: ["te.secret.>"]}}}
  {user: few, password: f, permissions: {subscribe: ["te.public", "te.public.>"]}}
] }
"#;

/// A broker configured by `text` and an `mqtt` block with `limits`, with its
/// state in `dir` if given
fn broker(text: &str, limits: &str, dir: Option<&Utf8Path>) -> Arc<Mqtt> {
    let persistence = dir.map(|dir| Persistence {
        dir: dir.to_owned(),
        recent: Some(dir.join("recent")),
        sync_always: false,
    });
    broker_with(text, limits, persistence)
}

fn broker_with(text: &str, limits: &str, persistence: Option<Persistence>) -> Arc<Mqtt> {
    let config: BrokerConfig = format!("{text}\nmqtt {{ listen: 127.0.0.1:0\n{limits}\n}}")
        .parse()
        .unwrap();
    let accounts = Accounts::single();
    let auth =
        Authenticator::new(config.auth.as_ref(), None, false, &accounts, Scope::Mqtt).unwrap();
    Mqtt::new(
        Broker::new(config),
        persistence,
        Duration::from_secs(60),
        None,
        auth,
    )
}

fn temp() -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = Utf8Path::from_path(dir.path()).unwrap().to_owned();
    (dir, path)
}

/// A PUBLISH that a client got
#[derive(Debug, Clone, PartialEq, Eq)]
struct Got {
    topic: String,
    payload: String,
    qos: u8,
    pid: u16,
    dup: bool,
}

struct Client {
    stream: DuplexStream,
    buf: BytesMut,
}

#[derive(Default)]
struct Login<'a> {
    id: &'a str,
    persistent: bool,
    keep_alive: u16,
    user: Option<(&'a str, &'a str)>,
    /// topic, payload, delay in seconds
    will: Option<(&'a str, &'a str, u32)>,
    /// Session expiry and receive maximum, for an MQTT 5 client
    v5: Option<(u32, u16)>,
}

impl Login<'_> {
    fn packet(&self) -> Vec<u8> {
        let mut flags = u8::from(!self.persistent) << 1;
        if self.user.is_some() {
            flags |= 0xc0;
        }
        if self.will.is_some() {
            flags |= 0x2c; // QoS 1, retained
        }
        let level = if self.v5.is_some() { 5 } else { 4 };
        let mut body = string("MQTT");
        body.extend([level, flags]);
        body.extend(self.keep_alive.to_be_bytes());
        if let Some((expiry, receive_maximum)) = self.v5 {
            body.extend([8, 0x11]);
            body.extend(expiry.to_be_bytes());
            body.push(0x21);
            body.extend(receive_maximum.to_be_bytes());
        }
        body.extend(string(self.id));
        if let Some((topic, payload, delay)) = self.will {
            if self.v5.is_some() {
                body.extend([5, 0x18]);
                body.extend(delay.to_be_bytes());
            }
            body.extend(string(topic));
            body.extend(string(payload));
        }
        if let Some((user, password)) = self.user {
            body.extend(string(user));
            body.extend(string(password));
        }
        packet(0x10, &body)
    }
}

fn string(s: &str) -> Vec<u8> {
    [&(s.len() as u16).to_be_bytes()[..], s.as_bytes()].concat()
}

fn packet(first: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![first];
    let mut len = body.len();
    loop {
        let more = len > 127;
        out.push((len % 128) as u8 | if more { 0x80 } else { 0 });
        len /= 128;
        if !more {
            break;
        }
    }
    out.extend_from_slice(body);
    out
}

fn publish(topic: &str, payload: &str, qos: u8, pid: u16) -> Vec<u8> {
    publish_with(topic, payload, qos, pid, false, false)
}

fn publish_with(topic: &str, payload: &str, qos: u8, pid: u16, retain: bool, dup: bool) -> Vec<u8> {
    let mut out = BytesMut::new();
    let (topic, payload) = (topic.as_bytes(), payload.as_bytes());
    codec::encode_publish(&mut out, topic, payload, qos, retain, dup, pid, None);
    out.to_vec()
}

fn subscribe(filter: &str, qos: u8) -> Vec<u8> {
    packet(0x82, &[&[0, 1], &string(filter)[..], &[qos]].concat())
}

fn ack(first: u8, pid: u16) -> Vec<u8> {
    packet(first, &pid.to_be_bytes())
}

const PUBACK: u8 = 0x40;
const PUBREC: u8 = 0x50;
const PUBREL: u8 = 0x62;
const PUBCOMP: u8 = 0x70;
const PINGREQ: [u8; 2] = [0xc0, 0];

impl Client {
    fn open(mqtt: &Arc<Mqtt>) -> Client {
        Client::open_with_task(mqtt).0
    }

    /// Also returns the task that serves the connection
    fn open_with_task(mqtt: &Arc<Mqtt>) -> (Client, tokio::task::JoinHandle<()>) {
        let (stream, mut server) = duplex(64 * 1024);
        let mqtt = mqtt.clone();
        let task = tokio::spawn(async move {
            let security = mqtt.security.clone();
            let _ = mqtt
                .serve_connection(&mut server, None, Vec::new(), &security.auth)
                .await;
        });
        let client = Client {
            stream,
            buf: BytesMut::new(),
        };
        (client, task)
    }

    /// Connects; returns whether there was a session too
    async fn login(mqtt: &Arc<Mqtt>, login: Login<'_>) -> (Client, bool) {
        let mut client = Client::open(mqtt);
        client.send(&login.packet()).await;
        let (first, body) = client.read().await.expect("the connection was closed");
        assert_eq!((first, body[1]), (0x20, 0), "refused");
        let present = body[0] == 1;
        (client, present)
    }

    async fn connect(mqtt: &Arc<Mqtt>, id: &str) -> Client {
        let login = Login {
            id,
            ..Login::default()
        };
        Client::login(mqtt, login).await.0
    }

    /// Connects with a session that is kept
    async fn resume(mqtt: &Arc<Mqtt>, id: &str) -> Client {
        let login = Login {
            id,
            persistent: true,
            ..Login::default()
        };
        Client::login(mqtt, login).await.0
    }

    async fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    /// The next packet, or `None` once the connection is closed
    async fn read(&mut self) -> Option<(u8, Vec<u8>)> {
        self.read_within(Duration::from_secs(300))
            .await
            .expect("timed out waiting for a packet")
    }

    /// The next packet; an error if there is none for `wait`
    async fn read_within(&mut self, wait: Duration) -> Result<Option<(u8, Vec<u8>)>, ()> {
        loop {
            let mut len = 0;
            for i in 0..4 {
                let Some(byte) = self.buf.get(1 + i) else {
                    break;
                };
                len |= usize::from(byte & 0x7f) << (7 * i);
                if byte & 0x80 == 0 {
                    if self.buf.len() >= 2 + i + len {
                        let packet = self.buf.split_to(2 + i + len);
                        return Ok(Some((packet[0], packet[2 + i..].to_vec())));
                    }
                    break;
                }
            }
            match timeout(wait, self.stream.read_buf(&mut self.buf)).await {
                Ok(Ok(n)) if n > 0 => {}
                Ok(_) => return Ok(None),
                Err(_) => return Err(()),
            }
        }
    }

    /// Everything until nothing arrives for a while, or the connection is closed
    async fn packets(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut packets = Vec::new();
        while let Ok(Some(packet)) = self.read_within(Duration::from_millis(200)).await {
            packets.push(packet);
        }
        packets
    }

    /// The messages among them
    async fn messages(&mut self) -> Vec<Got> {
        self.packets().await.iter().filter_map(message).collect()
    }

    async fn payloads(&mut self) -> Vec<String> {
        self.messages()
            .await
            .into_iter()
            .map(|m| m.payload)
            .collect()
    }

    /// Waits for the answer to a PINGREQ, skipping what comes before it
    async fn ping(&mut self) {
        self.send(&PINGREQ).await;
        while self.read().await.expect("closed").0 != 0xd0 {}
    }

    async fn subscribe(&mut self, filter: &str, qos: u8) {
        self.send(&subscribe(filter, qos)).await;
        let suback = self.read().await.expect("closed");
        assert_eq!(suback, (0x90, vec![0, 1, qos]));
    }

    /// Publishes with QoS 1 and waits until it is acknowledged
    async fn publish(&mut self, topic: &str, payload: &str) {
        self.send(&publish(topic, payload, 1, 1)).await;
        while self.read().await.expect("closed").0 != PUBACK {}
    }

    async fn disconnect(mut self) {
        self.send(&[0xe0, 0]).await;
        while self.read().await.is_some() {}
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    /// Goes away without a DISCONNECT
    async fn vanish(self) {
        drop(self);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn message((first, body): &(u8, Vec<u8>)) -> Option<Got> {
    if first >> 4 != 3 {
        return None;
    }
    let mut body = Bytes::copy_from_slice(body);
    let mut take = |n: usize| body.split_to(n);
    let len = take(2);
    let topic = take(usize::from(u16::from_be_bytes([len[0], len[1]])));
    let qos = (first >> 1) & 3;
    let pid = match qos {
        0 => 0,
        _ => {
            let pid = take(2);
            u16::from_be_bytes([pid[0], pid[1]])
        }
    };
    Some(Got {
        topic: String::from_utf8(topic.to_vec()).unwrap(),
        payload: String::from_utf8(body.to_vec()).unwrap(),
        qos,
        pid,
        dup: first & 8 == 8,
    })
}

// ---- Stuck clients

/// A client that never acknowledges its QoS 1 messages, so its queue fills up
async fn stuck_subscriber(
    mqtt: &Arc<Mqtt>,
    publisher: &mut Client,
    topic: &str,
    queue: usize,
) -> Client {
    let mut stuck = Client::connect(mqtt, &format!("stuck-{topic}")).await;
    stuck.subscribe(topic, 1).await;
    for _ in 0..MAX_INFLIGHT + queue {
        publisher.publish(topic, "x").await;
    }
    stuck
}

#[tokio::test(start_paused = true)]
async fn stuck_subscribers_hold_up_a_publisher_for_five_seconds_in_all() {
    let mqtt = broker("", "max_queued_messages: 3", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    let mut stuck = Vec::new();
    for topic in ["a", "b", "c"] {
        stuck.push(stuck_subscriber(&mqtt, &mut publisher, topic, 3).await);
    }

    let started = Instant::now();
    let batch: Vec<u8> = (0..20)
        .flat_map(|_| ["a", "b", "c"].map(|topic| publish(topic, "x", 0, 0)))
        .flatten()
        .collect();
    publisher.send(&batch).await;
    publisher.ping().await;
    // Not read before the subscriber was waited for
    publisher.ping().await;
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(5), "waited {waited:?}");
    assert!(waited < Duration::from_secs(6), "waited {waited:?}");

    // They lag now: nobody waits for them any more
    let started = Instant::now();
    publisher.send(&batch).await;
    publisher.ping().await;
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn a_publisher_that_is_held_up_still_gets_messages_and_can_reconnect() {
    let mqtt = broker("", "max_queued_messages: 3", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.subscribe("news", 0).await;
    let _stuck = stuck_subscriber(&mqtt, &mut publisher, "t", 3).await;
    let started = Instant::now();
    publisher.send(&publish("t", "x", 1, 7)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut other = Client::connect(&mqtt, "other").await;
    other.publish("news", "hello").await;
    // Not its PUBACK, as the message is not queued yet
    assert_eq!(publisher.payloads().await, ["hello"]);

    Client::connect(&mqtt, "publisher").await;
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// Subscribes and stops reading, with more on the way than the connection holds
async fn deaf_subscriber(mqtt: &Arc<Mqtt>, login: Login<'_>, qos: u8) -> Client {
    let (mut deaf, _) = Client::login(mqtt, login).await;
    deaf.subscribe("t", qos).await;
    let mut publisher = Client::connect(mqtt, "publisher").await;
    for i in 0..50 {
        let payload = format!("{i:05000}");
        publisher.publish("t", &payload).await;
    }
    deaf
}

#[tokio::test(start_paused = true)]
async fn a_client_that_does_not_read_is_held_to_its_keep_alive() {
    let mqtt = broker("", "", None);
    let mut observer = Client::connect(&mqtt, "observer").await;
    observer.subscribe("will", 0).await;
    let login = Login {
        id: "deaf",
        keep_alive: 4,
        will: Some(("will", "gone", 0)),
        ..Login::default()
    };
    let started = Instant::now();
    let _deaf = deaf_subscriber(&mqtt, login, 0).await;
    observer.read().await.unwrap();
    let after = started.elapsed();
    assert!(after < Duration::from_secs(7), "after {after:?}");
}

#[tokio::test(start_paused = true)]
async fn a_client_without_keep_alive_that_does_not_read_is_disconnected() {
    let mqtt = broker("", "", None);
    let mut observer = Client::connect(&mqtt, "observer").await;
    observer.subscribe("will", 0).await;
    let login = Login {
        id: "deaf",
        will: Some(("will", "gone", 0)),
        ..Login::default()
    };
    let started = Instant::now();
    let _deaf = deaf_subscriber(&mqtt, login, 0).await;
    observer.read().await.unwrap();
    assert!(started.elapsed() >= WRITE_DEADLINE);
    assert!(started.elapsed() <= 3 * WRITE_DEADLINE);
}

#[tokio::test(start_paused = true)]
async fn a_client_that_does_not_read_can_be_replaced_and_loses_no_qos_1_message() {
    let mqtt = broker("", "", None);
    let login = || Login {
        id: "deaf",
        persistent: true,
        ..Login::default()
    };
    let _deaf = deaf_subscriber(&mqtt, login(), 1).await;
    let started = Instant::now();
    let (mut again, present) = Client::login(&mqtt, login()).await;
    assert!(present);
    assert!(started.elapsed() < Duration::from_secs(1));
    let got: Vec<usize> = again
        .payloads()
        .await
        .iter()
        .map(|p| p.parse().unwrap())
        .collect();
    assert_eq!(got, (0..50).collect::<Vec<_>>());
}

#[tokio::test(start_paused = true)]
async fn a_slow_reader_gets_everything() {
    // Far more than fits into the connection at once, in one large message
    // and many small ones: reading a little at a time is progress
    let mqtt = broker("max_payload: 1000000", "", None);
    let mut slow = Client::connect(&mqtt, "slow").await;
    slow.subscribe("t", 0).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.publish("t", &"x".repeat(900_000)).await;
    for i in 0..100 {
        publisher.publish("t", &i.to_string()).await;
    }
    for _ in 0..30 {
        tokio::time::sleep(WRITE_DEADLINE / 2).await;
        let mut part = vec![0; 30_000];
        slow.stream.read_exact(&mut part).await.unwrap();
        slow.buf.extend_from_slice(&part);
    }
    let got = slow.payloads().await;
    assert_eq!(got.len(), 101);
    assert_eq!(got[0].len(), 900_000);
    assert_eq!(got[100], "99");
}

/// Puts a connection in place that never ends
fn occupy(mqtt: &Mqtt, id: &str) -> Arc<Notify> {
    let released = Arc::new(Notify::new());
    let slot = Slot::Online {
        conn: 0,
        kick: CancellationToken::new(),
        released: released.clone(),
        waiting: None,
    };
    mqtt.sessions.lock().unwrap().insert(id.into(), slot);
    released
}

#[tokio::test(start_paused = true)]
async fn a_client_does_not_wait_forever_for_its_previous_connection() {
    let mqtt = broker("", "", None);
    occupy(&mqtt, "dev");
    let mut client = Client::open(&mqtt);
    let login = Login {
        id: "dev",
        ..Login::default()
    };
    let started = Instant::now();
    client.send(&login.packet()).await;
    // Server unavailable
    assert_eq!(client.read().await, Some((0x20, vec![0, 3])));
    assert_eq!(client.read().await, None);
    assert!(started.elapsed() < Duration::from_secs(6));
}

#[tokio::test(start_paused = true)]
async fn only_the_latest_client_that_waits_for_a_session_gets_it() {
    let mqtt = broker("", "", None);
    let released = occupy(&mqtt, "dev");
    let login = Login {
        id: "dev",
        ..Login::default()
    };
    let mut clients = Vec::new();
    for _ in 0..3 {
        let mut client = Client::open(&mqtt);
        client.send(&login.packet()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        clients.push(client);
    }
    let mut last = clients.pop().unwrap();
    // The others were told as soon as a later one came
    for client in &mut clients {
        assert_eq!(client.read_within(Duration::ZERO).await, Ok(None));
    }
    mqtt.sessions.lock().unwrap().remove("dev");
    released.notify_waiters();
    assert_eq!(last.read().await, Some((0x20, vec![0, 0])));
    last.ping().await;
}

#[tokio::test(start_paused = true)]
async fn a_client_that_gave_up_waiting_for_a_session_does_not_get_it() {
    let mqtt = broker("", "", None);
    let released = occupy(&mqtt, "dev");
    let login = Login {
        id: "dev",
        ..Login::default()
    };
    let (mut client, task) = Client::open_with_task(&mqtt);
    client.send(&login.packet()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.vanish().await;
    assert!(task.is_finished());
    mqtt.sessions.lock().unwrap().remove("dev");
    released.notify_waiters();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(mqtt.sessions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn packets_sent_along_with_the_connect_are_handled() {
    let mqtt = broker("", "", None);
    let mut client = Client::open(&mqtt);
    let login = Login {
        id: "dev",
        ..Login::default()
    };
    let all = [login.packet(), subscribe("t", 0), publish("t", "x", 1, 9)].concat();
    client.send(&all).await;
    let types: Vec<u8> = client.packets().await.iter().map(|(t, _)| *t).collect();
    assert_eq!(types.len(), 4);
    assert_eq!(types[..2], [0x20, 0x90]);
    assert!(types.contains(&PUBACK) && types.contains(&0x30));
}

// ---- Topics

#[tokio::test]
async fn topics_with_too_many_levels_are_refused() {
    let (_guard, dir) = temp();
    let deep = vec!["a"; 20_000].join("/");
    // One saved by an earlier version
    let snapshot = Snapshot {
        sessions: vec![SavedSession {
            client_id: "dev".into(),
            expiry: NEVER,
            filters: [&deep[..], "t"]
                .iter()
                .map(|f| SavedFilter {
                    filter: Bytes::copy_from_slice(f.as_bytes()),
                    options: 1,
                    sub_id: 0,
                })
                .collect(),
            exchanges: None,
        }],
        ..Snapshot::default()
    };
    snapshot.save(&dir.join("mqtt.dat")).unwrap();
    let mqtt = broker("", "", Some(&dir));
    let mut client = Client::resume(&mqtt, "dev").await;
    client.publish("t", "x").await;

    client.send(&subscribe(&deep, 1)).await;
    let suback = client.packets().await.pop();
    assert_eq!(suback, Some((0x90, vec![0, 1, 0x80])));
    client
        .send(&packet(0xa2, &[&[0, 2], &string(&deep)[..]].concat()))
        .await;
    assert_eq!(client.read().await, Some((0xb0, vec![0, 2])));
    client.send(&publish(&deep, "x", 1, 1)).await;
    assert_eq!(client.read().await, None);

    // Clean start: removes the subscriptions
    Client::connect(&mqtt, "dev").await.ping().await;
    let will = Login {
        id: "will",
        will: Some((&deep, "x", 0)),
        ..Login::default()
    };
    Client::login(&mqtt, will).await.0.vanish().await;
}

#[tokio::test]
async fn topics_can_have_spaces() {
    let (_guard, dir) = temp();
    let mqtt = broker("", "", Some(&dir));
    let mut client = Client::resume(&mqtt, "dev").await;
    client.subscribe("c8y/s/us/my child", 1).await;
    client.subscribe("my topic/#", 1).await;
    client.disconnect().await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.publish("c8y/s/us/my child", "1").await;
    let retained = publish_with("my topic/ x", "2", 1, 1, true, false);
    publisher.send(&retained).await;
    publisher.ping().await;
    mqtt.shutdown().await;

    let mqtt = broker("", "", Some(&dir));
    let mut client = Client::resume(&mqtt, "dev").await;
    let got = client.messages().await;
    let topics: Vec<&str> = got.iter().map(|m| &m.topic[..]).collect();
    assert_eq!(topics, ["c8y/s/us/my child", "my topic/ x"]);
    client.send(&subscribe("my topic/+", 0)).await;
    assert_eq!(client.messages().await[0].topic, "my topic/ x");
}

#[tokio::test]
async fn wildcards_do_not_match_topics_that_start_with_a_dollar() {
    let mqtt = broker("", "", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    for topic in ["$foo/bar", "foo/bar"] {
        let message = publish_with(topic, "retained", 1, 1, true, false);
        publisher.send(&message).await;
    }
    publisher.ping().await;
    let mut client = Client::connect(&mqtt, "client").await;
    // The filter on `$` topics does not make the others match them
    for filter in ["#", "+/bar", "$foo/none"] {
        client.send(&subscribe(filter, 0)).await;
    }
    for topic in ["$foo/bar", "$foo/none", "foo/bar"] {
        publisher.publish(topic, "live").await;
    }
    let topics: Vec<String> = client
        .messages()
        .await
        .into_iter()
        .map(|m| m.topic)
        .filter(|t| t.starts_with('$'))
        .collect();
    assert_eq!(topics, ["$foo/none"]);
    client.send(&subscribe("$foo/#", 0)).await;
    assert_eq!(client.messages().await[0].topic, "$foo/bar");
}

#[tokio::test]
async fn subjects_that_are_no_mqtt_topic_are_not_sent_to_mqtt_clients() {
    let mqtt = broker("", "", None);
    let mut client = Client::connect(&mqtt, "client").await;
    client.subscribe("#", 1).await;
    for subject in [&b"a.+"[..], b"b.c#d", b"\xff\xfe", b"n\0l", b"fine"] {
        let msg = Message {
            subject: Bytes::copy_from_slice(subject),
            reply: None,
            headers: None,
            payload: Bytes::from_static(b"x"),
        };
        mqtt.broker.publish(msg, 0, false, 0);
    }
    let got = client.messages().await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].topic, "fine");
}

#[tokio::test]
async fn retained_messages_are_found_by_every_kind_of_filter() {
    let mqtt = broker("", "", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    let topics = [
        "a", "a/", "a/b", "a/b/c", "a/bb", "a b/c", "aa", "b/a", "/a", "a.b/c", "te/x/y/z",
    ];
    for topic in topics {
        let message = publish_with(topic, "x", 0, 0, true, false);
        publisher.send(&message).await;
    }
    publisher.ping().await;
    let mut client = Client::connect(&mqtt, "client").await;
    for (filter, expected) in [
        ("a", vec!["a"]),
        ("a/b", vec!["a/b"]),
        ("a/#", vec!["a", "a/", "a/b", "a/b/c", "a/bb"]),
        ("a/+", vec!["a/", "a/b", "a/bb"]),
        ("a/+/c", vec!["a/b/c"]),
        ("+/a", vec!["/a", "b/a"]),
        ("a.b/+", vec!["a.b/c"]),
        ("a b/#", vec!["a b/c"]),
        ("te/x/+/z", vec!["te/x/y/z"]),
        ("none/#", vec![]),
    ] {
        client.send(&subscribe(filter, 0)).await;
        let mut got: Vec<String> = client
            .messages()
            .await
            .into_iter()
            .map(|m| m.topic)
            .collect();
        got.sort();
        assert_eq!(got, expected, "{filter}");
    }
}

#[test]
fn many_filters_do_not_each_look_at_every_retained_message() {
    let mqtt = broker("", "", None);
    for i in 0..20_000 {
        let subject = Bytes::from(format!("te.device.child{i}././.m.env"));
        let payload = Bytes::from_static(b"x");
        mqtt.retained.lock().unwrap().set(subject, payload, 0, None);
    }
    let started = std::time::Instant::now();
    for i in 0..3_000 {
        let subject = Bytes::from(format!("te.device.child{i}.*.*.m.env"));
        let store = mqtt.retained.lock().unwrap();
        let mut cursor = store.cursor("filter".into(), vec![subject], 0);
        assert!(matches!(store.next(&mut cursor, 0), Next::Message(..)));
        assert!(matches!(store.next(&mut cursor, 0), Next::End));
    }
    // 60 million comparisons take far longer, 3,000 lookups a few ms
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "took {took:?}");
}

// ---- Permissions

async fn login_as(mqtt: &Arc<Mqtt>, id: &str, user: &str, persistent: bool) -> Client {
    let login = Login {
        id,
        persistent,
        user: Some((user, &user[..1])),
        ..Login::default()
    };
    Client::login(mqtt, login).await.0
}

#[tokio::test]
async fn denied_topics_are_withheld_from_retained_messages_too() {
    let mqtt = broker(USERS, "", None);
    let mut admin = login_as(&mqtt, "admin", "admin", false).await;
    for topic in ["te/secret/k", "te/public/k"] {
        admin
            .send(&publish_with(topic, topic, 1, 1, true, false))
            .await;
    }
    admin.ping().await;
    let mut dev = login_as(&mqtt, "dev", "dev", false).await;
    dev.send(&subscribe("te/#", 1)).await;
    assert_eq!(dev.payloads().await, ["te/public/k"]);
}

#[tokio::test]
async fn denied_topics_are_withheld_from_a_session_resumed_after_a_restart() {
    let (_guard, dir) = temp();
    let mqtt = broker(USERS, "", Some(&dir));
    let mut dev = login_as(&mqtt, "dev", "dev", true).await;
    dev.subscribe("te/#", 1).await;
    dev.disconnect().await;
    mqtt.shutdown().await;

    let mqtt = broker(USERS, "", Some(&dir));
    let mut admin = login_as(&mqtt, "admin", "admin", false).await;
    admin.publish("te/secret/k", "offline secret").await;
    admin.publish("te/public/k", "offline").await;
    let mut dev = login_as(&mqtt, "dev", "dev", true).await;
    let mut got = dev.messages().await;
    admin.publish("te/secret/k", "live secret").await;
    admin.publish("te/public/k", "live").await;
    got.extend(dev.messages().await);
    let payloads: Vec<&str> = got.iter().map(|m| &m.payload[..]).collect();
    assert_eq!(payloads, ["offline", "live"]);

    // What was withheld is not owed any more
    for m in got {
        dev.send(&ack(PUBACK, m.pid)).await;
    }
    dev.disconnect().await;
    mqtt.shutdown().await;
    drop(mqtt);
    let (_, owed) = Journal::open(&dir.join("mqtt-queue"), None, true).unwrap();
    assert!(owed.is_empty(), "{owed:?}");
}

#[tokio::test]
async fn another_user_that_resumes_a_session_gets_only_what_it_may_receive() {
    another_user_resumes(false).await;
    another_user_resumes(true).await;
}

#[tokio::test]
async fn a_resumed_session_matches_literal_wildcards_literally() {
    literal_wildcards(false).await;
    literal_wildcards(true).await;
}

async fn literal_wildcards(restarted: bool) {
    const USERS: &str = r#"authorization { users = [
      {user: admin, password: a}
      {user: star, password: s, permissions: {subscribe: {deny: "te.*.k"}}}
    ] }"#;
    let (_guard, dir) = temp();
    let mut mqtt = broker(USERS, "", Some(&dir));
    let mut dev = login_as(&mqtt, "dev", "admin", true).await;
    dev.subscribe("te/#", 1).await;
    dev.disconnect().await;
    for subject in ["te.>.k", "te.*.k", "te.a.b"] {
        let message = Message {
            subject: subject.into(),
            reply: None,
            headers: None,
            payload: subject.into(),
        };
        mqtt.broker.publish(message, 0, false, 1);
    }
    if restarted {
        mqtt.shutdown().await;
        mqtt = broker(USERS, "", Some(&dir));
    }
    // Queued, then sent but not acknowledged
    for _ in 0..2 {
        let mut dev = login_as(&mqtt, "dev", "admin", true).await;
        assert_eq!(dev.payloads().await, ["te.>.k", "te.*.k", "te.a.b"]);
        dev.disconnect().await;
    }
    let mut star = login_as(&mqtt, "dev", "star", true).await;
    assert_eq!(star.payloads().await, ["te.a.b"]);
}

#[tokio::test]
async fn a_message_still_on_its_way_to_a_session_is_withheld_too() {
    let (_guard, dir) = temp();
    let mqtt = broker(
        r#"authorization { users = [
          {user: admin, password: a}
          {user: star, password: s, permissions: {subscribe: {deny: "te.*.k"}}}
        ] }"#,
        "",
        Some(&dir),
    );
    let mut dev = login_as(&mqtt, "dev", "admin", true).await;
    dev.subscribe("te/#", 1).await;
    dev.disconnect().await;
    for subject in ["te.>.k", "te.a.b"] {
        let message = Message {
            subject: subject.into(),
            reply: None,
            headers: None,
            payload: subject.into(),
        };
        mqtt.broker.publish(message, 0, false, 1);
    }
    let mut star = login_as(&mqtt, "dev", "star", true).await;
    assert_eq!(star.payloads().await, ["te.a.b"]);
}

async fn another_user_resumes(restarted: bool) {
    let (_guard, dir) = temp();
    let mut mqtt = broker(USERS, "", Some(&dir));
    let mut dev = login_as(&mqtt, "dev", "admin", true).await;
    for filter in ["te/#", "te/public/#", "te/public/a"] {
        dev.subscribe(filter, 1).await;
    }
    let mut admin = login_as(&mqtt, "admin", "admin", false).await;
    // Sent, but not acknowledged
    admin.publish("te/secret/k", "sent secret").await;
    dev.packets().await;
    dev.disconnect().await;
    admin.publish("te/secret/k", "queued secret").await;
    admin.publish("te/other/k", "queued other").await;
    admin.publish("te/public/b", "queued").await;
    if restarted {
        mqtt.shutdown().await;
        mqtt = broker(USERS, "", Some(&dir));
        admin = login_as(&mqtt, "admin", "admin", false).await;
    }

    let mut few = login_as(&mqtt, "dev", "few", true).await;
    // Once for `te/#`, once for `te/public/#`
    assert_eq!(few.payloads().await, ["queued", "queued"]);
    admin.publish("te/secret/k", "live secret").await;
    admin.publish("te/other/k", "live other").await;
    admin.publish("te/public/b", "live").await;
    assert_eq!(few.payloads().await, ["live"]);
    few.disconnect().await;

    // And back: `te/#` was ended, and nothing is withheld from the others
    let mut dev = login_as(&mqtt, "dev", "admin", true).await;
    dev.packets().await;
    admin.publish("te/other/k", "live other").await;
    admin.publish("te/public/b", "live").await;
    assert_eq!(dev.payloads().await, ["live"]);
}

// ---- What is kept for a session

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscriptions_saved_at_the_same_time_are_all_in_the_file() {
    for _ in 0..10 {
        let (_guard, dir) = temp();
        let mqtt = broker("", "", Some(&dir));
        let mut clients = Vec::new();
        for i in 0..24 {
            clients.push(Client::resume(&mqtt, &format!("c{i:02}")).await);
        }
        let mut tasks = Vec::new();
        for (i, mut client) in clients.into_iter().enumerate() {
            // Of different lengths, so a file written twice at once is garbled
            let filter = format!("x/{}", "y".repeat(i * 50));
            tasks.push(tokio::spawn(async move {
                client.subscribe(&filter, 1).await;
                client
            }));
        }
        for task in tasks {
            // Keeps the connection open
            std::mem::forget(task.await.unwrap());
        }
        let saved = Snapshot::load(&dir.join("mqtt.dat")).unwrap();
        let saved: Vec<(&str, usize)> = saved
            .sessions
            .iter()
            .map(|s| (&s.client_id[..], s.filters.len()))
            .collect();
        assert_eq!(saved.len(), 24);
        assert!(saved.iter().all(|(_, filters)| *filters == 1), "{saved:?}");
    }
}

#[tokio::test]
async fn a_client_can_subscribe_when_its_session_cannot_be_saved() {
    let (_guard, dir) = temp();
    let mqtt = broker("", "", Some(&dir));
    // In the way of the file
    std::fs::create_dir(dir.join("mqtt.dat")).unwrap();
    let mut client = Client::resume(&mqtt, "dev").await;
    client.subscribe("a", 1).await;
    client.publish("a", "x").await;
    assert!(mqtt.needs_saving());

    std::fs::remove_dir(dir.join("mqtt.dat")).unwrap();
    mqtt.save_unless(|_| false, false).await;
    assert!(!mqtt.needs_saving());
    let saved = Snapshot::load(&dir.join("mqtt.dat")).unwrap();
    assert_eq!(saved.sessions[0].filters.len(), 1);
}

#[test]
fn a_subscription_can_be_replaced_without_missing_a_message() {
    let mqtt = broker("", "max_queued_messages: 1000000", None);
    let mut session = mqtt.new_session("dev".into(), true);
    let filter = Bytes::from_static(b"t/#");
    let subscribe = |session: &mut Session, sub_id| {
        let request = FilterRequest { options: 1, sub_id };
        let (subjects, group) = filter_subjects(&filter).unwrap();
        let rap = &mqtt.rap_filters;
        session.subscribe(&mqtt.broker, rap, filter.clone(), &subjects, group, request);
    };
    subscribe(&mut session, 1);
    const N: usize = 100_000;
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..N {
                let msg = Message {
                    subject: Bytes::from_static(b"t.x"),
                    reply: None,
                    headers: None,
                    payload: Bytes::new(),
                };
                mqtt.broker.publish(msg, 0, false, 1);
            }
            done.store(true, Ordering::Relaxed);
        });
        let mut id = 1;
        while !done.load(Ordering::Relaxed) {
            id += 1;
            subscribe(&mut session, id);
        }
    });
    assert_eq!(session.rx.len(), N);
}

#[tokio::test]
async fn qos_0_messages_do_not_take_the_place_of_others_while_a_client_is_offline() {
    let mqtt = broker("", "max_queued_messages: 5", None);
    let mut client = Client::resume(&mqtt, "dev").await;
    client.subscribe("#", 1).await;
    client.vanish().await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    for i in 0..10 {
        publisher.send(&publish("m", &i.to_string(), 0, 0)).await;
    }
    publisher.publish("cmd", "restart").await;
    let mut client = Client::resume(&mqtt, "dev").await;
    assert_eq!(client.payloads().await, ["restart"]);
}

#[tokio::test(start_paused = true)]
async fn qos_0_messages_left_when_a_client_goes_offline_make_room() {
    let mqtt = broker("", "max_queued_messages: 5", None);
    let mut client = Client::resume(&mqtt, "dev").await;
    client.subscribe("#", 1).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    // Never acknowledged, so what follows waits in the queue
    for _ in 0..MAX_INFLIGHT {
        publisher.publish("cmd", "first").await;
    }
    publisher.publish("cmd", "a").await;
    for _ in 0..4 {
        publisher.send(&publish("m", "x", 0, 0)).await;
    }
    publisher.ping().await;
    client.vanish().await;
    for payload in ["b", "c", "d", "e", "too many"] {
        publisher.publish("cmd", payload).await;
    }
    let mut client = Client::resume(&mqtt, "dev").await;
    let mut acks = Vec::new();
    for m in client.messages().await {
        assert_eq!(m.payload, "first");
        acks.extend(ack(PUBACK, m.pid));
    }
    client.send(&acks).await;
    assert_eq!(client.payloads().await, ["a", "b", "c", "d", "e"]);
}

#[tokio::test]
async fn a_queue_keeps_its_limits_over_restarts() {
    for (limits, expected) in [
        ("max_queued_messages: 5", 5),
        // Each counts for about 1,130 bytes
        ("max_queued_bytes: 3500", 3),
    ] {
        let (_guard, dir) = temp();
        let mut mqtt = broker("", limits, Some(&dir));
        let mut client = Client::resume(&mqtt, "dev").await;
        client.subscribe("t", 1).await;
        client.disconnect().await;
        for _ in 0..3 {
            let mut publisher = Client::connect(&mqtt, "publisher").await;
            for i in 0..8 {
                publisher.publish("t", &format!("{i:01000}")).await;
            }
            mqtt.shutdown().await;
            mqtt = broker("", limits, Some(&dir));
        }
        let mut client = Client::resume(&mqtt, "dev").await;
        let got = client.messages().await;
        assert_eq!(got.len(), expected, "{limits}");
        // There is room again once they are delivered
        for m in got {
            client.send(&ack(PUBACK, m.pid)).await;
        }
        client.ping().await;
        client.disconnect().await;
        let mut publisher = Client::connect(&mqtt, "publisher").await;
        for i in 0..8 {
            publisher.publish("t", &format!("{i:01000}")).await;
        }
        let mut client = Client::resume(&mqtt, "dev").await;
        assert_eq!(client.messages().await.len(), expected, "{limits}");
    }
}

#[tokio::test]
async fn wills_are_published_when_the_broker_stops() {
    let (_guard, dir) = temp();
    let mqtt = broker("", "", Some(&dir));
    let mut mapper = Client::resume(&mqtt, "mapper").await;
    mapper.subscribe("health/#", 1).await;
    mapper.disconnect().await;
    let will = |id, topic, delay| Login {
        id,
        will: Some((topic, "down", delay)),
        v5: Some((1000, 10)),
        ..Login::default()
    };
    let _connected = Client::login(&mqtt, will("a", "health/a", 0)).await;
    let _delayed = Client::login(&mqtt, will("b", "health/b", 500)).await;
    let (gone, _) = Client::login(&mqtt, will("c", "health/c", 500)).await;
    gone.vanish().await;
    let (done, _) = Client::login(&mqtt, will("d", "health/d", 0)).await;
    done.disconnect().await;
    mqtt.shutdown().await;

    let mqtt = broker("", "", Some(&dir));
    let sorted = |got: Vec<Got>| {
        let mut topics: Vec<String> = got.into_iter().map(|m| m.topic).collect();
        topics.sort();
        topics
    };
    // Both queued for a session, and retained
    let mut mapper = Client::resume(&mqtt, "mapper").await;
    let expected = ["health/a", "health/b", "health/c"];
    assert_eq!(sorted(mapper.messages().await), expected);
    let mut other = Client::connect(&mqtt, "other").await;
    other.send(&subscribe("health/#", 0)).await;
    assert_eq!(sorted(other.messages().await), expected);
}

#[tokio::test]
async fn an_acknowledged_message_does_not_come_back_after_a_crash() {
    let (_guard, dir) = temp();
    let mqtt = broker("", "", Some(&dir));
    let mut client = Client::resume(&mqtt, "dev").await;
    client.subscribe("t", 1).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.publish("t", "x").await;
    let pid = client.messages().await[0].pid;
    client.send(&ack(PUBACK, pid)).await;
    client.ping().await;
    // As on the timer
    mqtt.sync_journal(Duration::from_secs(30)).await;
    // The process ends without dropping the stores, which would write what
    // they have in memory
    std::mem::forget(mqtt);
    let recent = dir.join("recent/mqtt-queue");
    let (_, owed) = Journal::open(&dir.join("mqtt-queue"), Some(&recent), false).unwrap();
    assert!(owed.is_empty(), "{owed:?}");
}

// ---- Exchanges

#[tokio::test]
async fn unacknowledged_messages_are_sent_again_in_order_after_the_ids_start_again() {
    let mqtt = broker("", "", None);
    let mut client = Client::resume(&mqtt, "dev").await;
    client.subscribe("t", 1).await;
    {
        // As after 65,530 messages
        client.vanish().await;
        let mut sessions = mqtt.sessions.lock().unwrap();
        let Some(Slot::Offline(session)) = sessions.get_mut("dev") else {
            panic!("not offline");
        };
        session.next_pid = 65_530;
    }
    let mut client = Client::resume(&mqtt, "dev").await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    let payloads: Vec<String> = (0..20).map(|i| i.to_string()).collect();
    for payload in &payloads {
        publisher.publish("t", payload).await;
    }
    assert_eq!(client.payloads().await, payloads);
    client.vanish().await;
    let mut client = Client::resume(&mqtt, "dev").await;
    let again = client.messages().await;
    assert!(again.iter().all(|m| m.dup));
    let again: Vec<String> = again.into_iter().map(|m| m.payload).collect();
    assert_eq!(again, payloads);
}

#[tokio::test]
async fn no_more_than_the_receive_maximum_is_sent_again_at_once() {
    let mqtt = broker("", "", None);
    let login = |receive_maximum| Login {
        id: "dev",
        persistent: true,
        v5: Some((1000, receive_maximum)),
        ..Login::default()
    };
    let (mut client, _) = Client::login(&mqtt, login(100)).await;
    client.send(&packet(0x82, &[0, 1, 0, 0, 1, b't', 1])).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    for i in 0..20 {
        publisher.publish("t", &i.to_string()).await;
    }
    // MQTT 5: an empty property block is part of the payload here
    assert_eq!(client.messages().await.len(), 20);
    client.vanish().await;
    publisher.publish("t", "20").await;

    let (mut client, _) = Client::login(&mqtt, login(5)).await;
    let mut got = Vec::new();
    loop {
        let some = client.messages().await;
        assert!(some.len() <= 5, "{} at once", some.len());
        if some.is_empty() {
            break;
        }
        for m in some {
            client.send(&ack(PUBACK, m.pid)).await;
            got.push(m.payload.trim_start_matches('\0').to_string());
        }
    }
    let expected: Vec<String> = (0..=20).map(|i| i.to_string()).collect();
    assert_eq!(got, expected);
}

#[tokio::test]
async fn a_qos_2_publish_sent_again_after_a_restart_is_not_delivered_twice() {
    let (_guard, dir) = temp();
    let mqtt = broker("", "", Some(&dir));
    let mut watcher = Client::resume(&mqtt, "watcher").await;
    watcher.subscribe("t", 1).await;
    let mut client = Client::resume(&mqtt, "dev").await;
    client.send(&publish("t", "one", 2, 7)).await;
    assert_eq!(client.read().await, Some((PUBREC, vec![0, 7])));
    assert_eq!(watcher.payloads().await, ["one"]);
    mqtt.shutdown().await;

    let mqtt = broker("", "", Some(&dir));
    let mut watcher = Client::resume(&mqtt, "watcher").await;
    watcher.messages().await;
    let mut client = Client::resume(&mqtt, "dev").await;
    client
        .send(&publish_with("t", "one", 2, 7, false, true))
        .await;
    assert_eq!(client.read().await, Some((PUBREC, vec![0, 7])));
    client.send(&ack(PUBREL, 7)).await;
    assert_eq!(client.read().await, Some((PUBCOMP, vec![0, 7])));
    assert_eq!(watcher.payloads().await, [""; 0]);
    // Released, so the id can be used again
    client.send(&publish("t", "two", 2, 7)).await;
    assert_eq!(watcher.payloads().await, ["two"]);
}

#[tokio::test]
async fn qos_2_messages_for_a_client_are_neither_lost_nor_doubled_by_a_restart() {
    let (_guard, dir) = temp();
    let mqtt = broker("", "", Some(&dir));
    let mut client = Client::resume(&mqtt, "dev").await;
    client.subscribe("t", 2).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    for (pid, payload) in [(1, "done"), (2, "received"), (3, "sent")] {
        publisher.send(&publish("t", payload, 2, pid)).await;
    }
    let got = client.messages().await;
    let pids: Vec<u16> = got.iter().map(|m| m.pid).collect();
    client.send(&ack(PUBREC, pids[0])).await;
    client.send(&ack(PUBREC, pids[1])).await;
    assert_eq!(client.packets().await.len(), 2);
    client.send(&ack(PUBCOMP, pids[0])).await;
    client.ping().await;
    mqtt.shutdown().await;

    let mqtt = broker("", "", Some(&dir));
    // The ids are only good for the start after a clean stop
    let saved = Snapshot::load(&dir.join("mqtt.dat")).unwrap();
    assert!(saved.sessions.iter().all(|s| s.exchanges.is_none()));
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.send(&publish("t", "new", 2, 1)).await;
    publisher.ping().await;
    let mut client = Client::resume(&mqtt, "dev").await;
    let packets = client.packets().await;
    assert_eq!(packets[0], (PUBREL, pids[1].to_be_bytes().to_vec()));
    let got: Vec<Got> = packets.iter().filter_map(message).collect();
    let got: Vec<(&str, u16, bool)> = got.iter().map(|m| (&m.payload[..], m.pid, m.dup)).collect();
    assert_eq!(got, [("sent", pids[2], true), ("new", pids[2] + 1, false)]);
}

#[tokio::test]
async fn after_a_crash_packet_ids_do_not_start_at_1_again() {
    let (_guard, dir) = temp();
    let crashed = broker("", "", Some(&dir));
    for i in 0..5 {
        let mut client = Client::resume(&crashed, &format!("c{i}")).await;
        client.subscribe("t", 2).await;
    }
    let mqtt = broker("", "", Some(&dir));
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.publish("t", "x").await;
    let mut pids = Vec::new();
    for i in 0..5 {
        let mut client = Client::resume(&mqtt, &format!("c{i}")).await;
        pids.push(client.messages().await[0].pid);
    }
    assert!(pids.iter().any(|pid| *pid > 1), "{pids:?}");
}

#[tokio::test]
async fn an_error_after_a_pubrec_ends_the_exchange() {
    let (_guard, dir) = temp();
    let mqtt = broker("", "", Some(&dir));
    let login = Login {
        id: "dev",
        persistent: true,
        v5: Some((1000, 10)),
        ..Login::default()
    };
    let (mut client, _) = Client::login(&mqtt, login).await;
    client.send(&packet(0x82, &[0, 1, 0, 0, 1, b't', 2])).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.send(&publish("t", "x", 2, 1)).await;
    let pid = client.messages().await[0].pid.to_be_bytes();
    client.send(&packet(PUBREC, &pid)).await;
    client.send(&packet(PUBREC, &[pid[0], pid[1], 0x80])).await;
    client.packets().await;
    mqtt.shutdown().await;
    drop(mqtt);
    let (_, owed) = Journal::open(&dir.join("mqtt-queue"), None, true).unwrap();
    assert!(owed.is_empty(), "{owed:?}");
}

/// The answers to a publish of each kind while the disk is full, and what the
/// offline subscriber gets after the space is back and the broker was killed
async fn publish_on_a_full_disk(sync_always: bool) -> (Vec<Option<u8>>, Vec<String>) {
    let (_tmp, dir) = temp();
    let start = || {
        broker_with(
            "",
            "",
            Some(Persistence {
                dir: dir.clone(),
                recent: None,
                sync_always,
            }),
        )
    };
    let mqtt = start();
    let mut subscriber = Client::resume(&mqtt, "subscriber").await;
    subscriber.subscribe("t", 2).await;
    subscriber.disconnect().await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher.publish("t", "before").await;

    let journal = mqtt.journal.clone().unwrap();
    journal.refuse_writes(true);
    let mut answers = Vec::new();
    for (payload, qos) in [("one", 1), ("two", 2)] {
        let mut publisher = Client::resume(&mqtt, payload).await;
        publisher.send(&publish("t", payload, qos, 9)).await;
        answers.push(publisher.read().await.map(|(first, _)| first));
    }
    // So much is buffered that nothing more is taken
    let large = "x".repeat(100_000);
    for _ in 0..2 {
        let mut publisher = Client::connect(&mqtt, "large").await;
        publisher.send(&publish("t", &large, 1, 9)).await;
        answers.push(publisher.read().await.map(|(first, _)| first));
    }
    journal.refuse_writes(false);

    // The clients try again, as they were not answered
    for (payload, qos) in [("one", 1), ("two", 2)] {
        let mut publisher = Client::resume(&mqtt, payload).await;
        publisher
            .send(&publish_with("t", payload, qos, 9, false, true))
            .await;
        let answer = publisher.read().await.map(|(first, _)| first);
        assert_eq!(answer, Some(if qos == 1 { PUBACK } else { 0x50 }));
    }
    drop(journal);
    drop(mqtt); // Killed: nothing is saved

    let mut subscriber = Client::resume(&start(), "subscriber").await;
    let mut got = subscriber.payloads().await;
    got.retain(|payload| payload.len() < 100);
    got.dedup();
    (answers, got)
}

#[tokio::test]
async fn with_sync_always_a_publish_that_cannot_be_stored_is_not_acknowledged() {
    let (answers, got) = publish_on_a_full_disk(true).await;
    // All were disconnected instead
    assert_eq!(answers, [None; 4]);
    for payload in ["before", "one", "two"] {
        assert!(got.iter().any(|p| p == payload), "{payload} in {got:?}");
    }
}

#[tokio::test]
async fn by_default_a_full_disk_does_not_stop_publishers() {
    let (answers, _) = publish_on_a_full_disk(false).await;
    assert_eq!(answers, [PUBACK, 0x50, PUBACK, PUBACK].map(Some));
}

#[tokio::test]
async fn a_message_that_a_stream_cannot_write_is_acknowledged_only_without_sync_always() {
    let mqtt = Mqtt::new(
        Broker::new(BrokerConfig::default()),
        None,
        Duration::from_secs(1),
        None,
        Authenticator::open(),
    );
    let answer = |payload: &'static [u8]| {
        Outbound::for_test(Message {
            subject: Bytes::from_static(b"$MQTT.ack.1.1"),
            reply: None,
            headers: None,
            payload: Bytes::from_static(payload),
        })
    };
    let mut session = mqtt.new_session("dev".into(), false);
    let mut acks = StoreAcks::new(&mqtt.broker);
    acks.prefix = Bytes::from_static(b"$MQTT.ack.1.");
    session.store_acks = Some(acks);
    session.acks.push_back(PendingAck {
        n: 1,
        pid: 1,
        reply: Reply::PubAck,
        reason: reason::SUCCESS,
        waits_for: None,
        journaled: false,
    });
    let full = br#"{"error":{"code":503,"err_code":10077},"seq":0}"#;

    for (sync_always, payload, stays, refused) in [
        (true, jetstream::NOT_STORED, false, false),
        (false, jetstream::NOT_STORED, true, true),
        // A stream that is full refuses the message for good: trying again would not help
        (true, &full[..], true, true),
        (true, b"{\"seq\":1}", true, false),
    ] {
        session.acks[0].waits_for = Some(1);
        let result = session.stored(&answer(payload), sync_always);
        assert_eq!(result.is_ok(), stays, "{result:?}");
        assert_eq!(session.refused, refused);
    }
}

#[tokio::test]
async fn only_the_publish_that_a_stream_could_not_write_is_forgotten() {
    let mqtt = broker("", "", None);
    for (level, sync_always, left) in [
        (MQTT_5, false, vec![7]),
        (MQTT_5, true, vec![7]),
        (codec::MQTT_3_1_1, true, vec![7]),
        // It is acknowledged anyway, so it stays a duplicate
        (codec::MQTT_3_1_1, false, vec![7, 8]),
    ] {
        let mut session = mqtt.new_session("dev".into(), true);
        session.level = level;
        session.incoming_qos2.extend([7, 8]);
        session.unanswered.extend([(1, 7), (2, 8)]);
        let acks = StoreAcks::new(&mqtt.broker);
        let answer = Message {
            subject: [&acks.prefix[..], b"2"].concat().into(),
            reply: None,
            headers: None,
            payload: Bytes::from_static(jetstream::NOT_STORED),
        };
        session.store_acks = Some(acks);
        // It comes when the client has reconnected: no reason to disconnect it
        let result = session.stored(&Outbound::for_test(answer), sync_always);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(session.unanswered, [(1, 7)]);
        let mut pids: Vec<u16> = session.incoming_qos2.iter().copied().collect();
        pids.sort_unstable();
        assert_eq!(pids, left);
    }
}

/// A subscriber with a full queue, most of which is kept outside of its
/// channel, as after it reconnected
async fn full_backlog(mqtt: &Arc<Mqtt>) -> (Client, Client) {
    let login = || Login {
        id: "dev",
        persistent: true,
        v5: Some((1000, 1)),
        ..Login::default()
    };
    let (mut dev, _) = Client::login(mqtt, login()).await;
    dev.send(&packet(0x82, &[0, 1, 0, 0, 1, b't', 1])).await;
    dev.ping().await;
    dev.vanish().await;
    let mut publisher = Client::connect(mqtt, "publisher").await;
    for i in 0..12 {
        publisher.publish("t", &i.to_string()).await;
    }
    Client::login(mqtt, login()).await.0.vanish().await;
    let (dev, _) = Client::login(mqtt, login()).await;
    (dev, publisher)
}

// In real time: with a paused clock, a busy loop would never let time advance
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_message_is_queued_once_there_is_room() {
    let mqtt = broker("", "max_queued_messages: 10", None);
    let (mut dev, mut publisher) = full_backlog(&mqtt).await;
    let first = dev.messages().await;
    assert_eq!(first.len(), 1);
    // Takes the place of the message that is now in flight
    publisher.send(&publish("t", "fill", 1, 1)).await;
    assert!(publisher
        .read_within(Duration::from_millis(500))
        .await
        .is_ok());
    publisher.send(&publish("t", "held", 1, 2)).await;
    assert!(publisher
        .read_within(Duration::from_millis(500))
        .await
        .is_err());
    let at = std::time::Instant::now();
    dev.send(&ack(PUBACK, first[0].pid)).await;
    assert!(publisher.read_within(Duration::from_secs(10)).await.is_ok());
    let took = at.elapsed();
    assert!(took < Duration::from_secs(2), "took {took:?}");
}

// ---- Streams that store the publishes of MQTT clients

/// Routes the messages of JetStream, whose engine waits while `held` is locked
struct Gate {
    broker: Arc<Broker>,
    held: Mutex<()>,
}

impl Router for Gate {
    fn route(&self, to: &[u8], msg: Message) -> usize {
        let _held = self.held.lock().unwrap();
        self.broker.route(to, msg)
    }

    fn has_interest(&self, subject: &[u8]) -> bool {
        Router::has_interest(&*self.broker, subject)
    }
}

/// A broker with a stream for `s.>`
async fn with_stream(dir: &Utf8Path) -> (Arc<Mqtt>, Arc<Gate>) {
    let mqtt = broker(&format!("jetstream {{ store_dir: {dir} }}"), "", None);
    let config = mqtt.broker.config.jetstream.clone().unwrap();
    let gate = Arc::new(Gate {
        broker: mqtt.broker.clone(),
        held: Mutex::new(()),
    });
    let (js, _) = jetstream::JetStream::start(config, gate.clone()).unwrap();
    mqtt.broker.set_jetstream(js);
    let config = r#"{"name":"S","subjects":["s.>"],"storage":"file"}"#;
    request(&mqtt, "STREAM.CREATE.S", config).await;
    (mqtt, gate)
}

fn api(mqtt: &Mqtt, subject: &str, reply: &str, payload: &str) {
    let msg = Message {
        subject: format!("$JS.API.{subject}").into(),
        reply: Some(reply.to_string().into()),
        headers: None,
        payload: payload.to_string().into(),
    };
    mqtt.broker.publish(msg, 999_999, false, 0);
}

async fn request(mqtt: &Arc<Mqtt>, subject: &str, payload: &str) -> serde_json::Value {
    let mut client = Client::connect(mqtt, "request").await;
    client.subscribe("answer", 0).await;
    api(mqtt, subject, "answer", payload);
    let (_, body) = client.read().await.expect("closed");
    let answer: serde_json::Value = serde_json::from_slice(&body[8..]).unwrap();
    assert!(answer.get("error").is_none(), "{answer}");
    answer
}

// The lock is for the thread of the engine
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_publish_to_a_stream_that_is_being_deleted_is_answered() {
    let (_guard, dir) = temp();
    let (mqtt, gate) = with_stream(&dir).await;
    let mut client = Client::connect(&mqtt, "dev").await;
    client.publish("s/a", "stored").await;
    {
        let _held = gate.held.lock().unwrap();
        // The engine waits with the answer to the first request
        api(&mqtt, "STREAM.NAMES", "nobody", "");
        api(&mqtt, "STREAM.DELETE.S", "nobody", "");
        client.send(&publish("s/a", "late", 1, 2)).await;
        client.send(&publish("elsewhere", "x", 1, 3)).await;
        client.ping().await;
    }
    for pid in [2, 3] {
        let answer = client.read_within(Duration::from_secs(5)).await;
        assert_eq!(answer, Ok(Some((PUBACK, vec![0, pid]))));
    }
}

/// Fills the queue of the engine, which is held up
fn fill_queue(mqtt: &Mqtt) {
    api(mqtt, "STREAM.NAMES", "nobody", "");
    let js = mqtt.broker.jetstream().unwrap();
    let ignored = Message {
        subject: Bytes::from_static(b"$JS.FC.x"),
        reply: None,
        headers: None,
        payload: Bytes::from(vec![0; 1024 * 1024]),
    };
    while js.submit(ignored.clone()) {}
    let small = Message {
        payload: Bytes::new(),
        ..ignored
    };
    while js.submit(small.clone()) {}
}

// The lock is for the thread of the engine
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_publish_that_jetstream_has_no_room_for_is_not_acknowledged_as_stored() {
    let (_guard, dir) = temp();
    let (mqtt, gate) = with_stream(&dir).await;
    let login = Login {
        id: "v5",
        v5: Some((0, 100)),
        ..Login::default()
    };
    let (mut v5, _) = Client::login(&mqtt, login).await;
    let mut v3 = Client::resume(&mqtt, "v3").await;
    {
        let _held = gate.held.lock().unwrap();
        fill_queue(&mqtt);
        let publish = packet(0x32, &[&string("s/a")[..], &[0, 1, 0], b"x"].concat());
        v5.send(&publish).await;
        v5.ping().await;
        // MQTT 3.1.1 has no way to refuse it, but the client sends it again
        // when it is back
        v3.send(&publish_with("s/a", "x", 2, 7, false, false)).await;
        assert_eq!(v3.read_within(Duration::from_secs(5)).await, Ok(None));
    }
    // Quota exceeded
    assert_eq!(v5.read().await, Some((PUBACK, vec![0, 1, 0x97])));

    let mut v3 = Client::resume(&mqtt, "v3").await;
    v3.send(&publish_with("s/a", "x", 2, 7, false, true)).await;
    assert_eq!(v3.read().await, Some((PUBREC, vec![0, 7])));
    let info = request(&mqtt, "STREAM.INFO.S", "").await;
    assert_eq!(info["state"]["messages"], 1);
}

/// A QoS 2 PUBLISH of an MQTT 5 client
fn publish5(topic: &str, payload: &str, pid: u8, dup: bool) -> Vec<u8> {
    let first = if dup { 0x3c } else { 0x34 };
    let body = [&string(topic)[..], &[0, pid, 0], payload.as_bytes()].concat();
    packet(first, &body)
}

async fn stored_in_stream(mqtt: &Arc<Mqtt>) -> u64 {
    let info = request(mqtt, "STREAM.INFO.S", "").await;
    info["state"]["messages"].as_u64().unwrap()
}

// The lock is for the thread of the engine
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_refused_qos_2_publish_is_stored_when_the_client_is_back_before_its_answer() {
    let (_guard, dir) = temp();
    let (mqtt, gate) = with_stream(&dir).await;
    let login = || Login {
        id: "v5",
        persistent: true,
        v5: Some((1000, 100)),
        ..Login::default()
    };
    let (mut v5, _) = Client::login(&mqtt, login()).await;
    {
        let _held = gate.held.lock().unwrap();
        fill_queue(&mqtt);
        v5.send(&publish5("s/a", "x", 7, false)).await;
        // The PUBREC waits until JetStream has caught up
        assert!(v5.read_within(Duration::from_millis(200)).await.is_err());
        v5.vanish().await;
    }
    let (mut v5, present) = Client::login(&mqtt, login()).await;
    assert!(present);
    v5.send(&publish5("s/a", "x", 7, true)).await;
    assert_eq!(v5.read().await, Some((PUBREC, vec![0, 7])));
    assert_eq!(stored_in_stream(&mqtt).await, 1);
}

// The lock is for the thread of the engine
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn the_answer_of_a_stream_reaches_a_client_that_reconnected_meanwhile() {
    let (_guard, dir) = temp();
    let (mqtt, gate) = with_stream(&dir).await;
    let config = r#"{"name":"S","subjects":["s.>"],"storage":"file","max_msgs":1,"discard":"new"}"#;
    request(&mqtt, "STREAM.UPDATE.S", config).await;
    let login = || Login {
        id: "v5",
        persistent: true,
        v5: Some((1000, 100)),
        ..Login::default()
    };
    // While the engine is held up, both clients come back, and send again
    // what they have no answer for
    let (mut v5, _) = Client::login(&mqtt, login()).await;
    {
        let _held = gate.held.lock().unwrap();
        api(&mqtt, "STREAM.NAMES", "nobody", "");
        v5.send(&publish5("s/a", "stored", 1, false)).await;
        v5.send(&publish5("s/a", "refused", 2, false)).await;
        v5.ping().await;
        v5.vanish().await;
        v5 = Client::login(&mqtt, login()).await.0;
        for _ in 0..2 {
            v5.send(&publish5("s/a", "stored", 1, true)).await;
            v5.send(&publish5("s/a", "refused", 2, true)).await;
        }
        v5.ping().await;
        assert!(v5.read_within(Duration::from_millis(200)).await.is_err());
    }
    // Quota exceeded for the second
    let answers = [(PUBREC, vec![0, 1]), (PUBREC, vec![0, 2, 0x97])];
    assert_eq!(v5.packets().await, answers);
    assert_eq!(stored_in_stream(&mqtt).await, 1);

    // Also when the answer comes while the client is away
    {
        let _held = gate.held.lock().unwrap();
        api(&mqtt, "STREAM.NAMES", "nobody", "");
        v5.send(&publish5("s/a", "refused", 3, false)).await;
        v5.ping().await;
        v5.vanish().await;
    }
    assert_eq!(stored_in_stream(&mqtt).await, 1);
    let (mut v5, _) = Client::login(&mqtt, login()).await;
    v5.send(&publish5("s/a", "refused", 3, true)).await;
    assert_eq!(v5.read().await, Some((PUBREC, vec![0, 3, 0x97])));
}

// The lock is for the thread of the engine
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn what_was_accepted_before_a_refused_publish_is_stored_once() {
    let (_guard, dir) = temp();
    let (mqtt, gate) = with_stream(&dir).await;
    let mut live = Client::connect(&mqtt, "live").await;
    live.subscribe("s/#", 2).await;
    let mut v3 = Client::resume(&mqtt, "v3").await;
    {
        let _held = gate.held.lock().unwrap();
        api(&mqtt, "STREAM.NAMES", "nobody", "");
        for pid in 1..=5 {
            v3.send(&publish("s/a", &format!("m{pid}"), 2, pid)).await;
        }
        v3.ping().await;
        fill_queue(&mqtt);
        v3.send(&publish("s/a", "m6", 2, 6)).await;
        assert_eq!(v3.read_within(Duration::from_secs(5)).await, Ok(None));
    }
    let mut v3 = Client::resume(&mqtt, "v3").await;
    for pid in 1..=6 {
        let again = publish_with("s/a", &format!("m{pid}"), 2, pid, false, true);
        v3.send(&again).await;
        assert_eq!(v3.read().await, Some((PUBREC, vec![0, pid as u8])));
    }
    assert_eq!(stored_in_stream(&mqtt).await, 6);
    let mut got = live.payloads().await;
    // Only the refused one was sent to subscribers before
    got.sort();
    assert_eq!(got, ["m1", "m2", "m3", "m4", "m5", "m6", "m6"]);
}

// The lock is for the thread of the engine
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_clean_stop_waits_for_the_answers_of_streams() {
    for answered in [true, false] {
        let (_guard, dir) = temp();
        let (mqtt, gate) = with_stream(&dir).await;
        let mut v3 = Client::resume(&mqtt, "v3").await;
        let held = gate.held.lock().unwrap();
        api(&mqtt, "STREAM.NAMES", "nobody", "");
        v3.send(&publish("s/a", "x", 2, 7)).await;
        v3.ping().await;
        let stop = mqtt.shutdown();
        match answered {
            true => {
                tokio::pin!(stop);
                let early = timeout(Duration::from_millis(200), &mut stop).await;
                assert!(early.is_err());
                drop(held);
                stop.await;
            }
            false => {
                stop.await;
                drop(held);
            }
        }
        // Without an answer, the client has to send the message again
        let expected = if answered { vec![7] } else { Vec::new() };
        let saved = mqtt.snapshot(true).sessions.remove(0).exchanges;
        assert_eq!(saved.map_or(Vec::new(), |e| e.incoming), expected);
    }
}

#[tokio::test]
async fn a_retained_message_that_cannot_be_stored_is_not_acknowledged() {
    let (_guard, dir) = temp();
    let start = || {
        let persistence = Persistence {
            dir: dir.clone(),
            recent: None,
            sync_always: true,
        };
        broker_with("", "", Some(persistence))
    };
    let mqtt = start();
    let mut publisher = Client::connect(&mqtt, "p").await;
    publisher
        .send(&publish_with("before", "x", 1, 1, true, false))
        .await;
    assert_eq!(publisher.read().await.unwrap().0, PUBACK);
    let log = mqtt.retained.lock().unwrap().log().unwrap().clone();
    log.refuse_writes(true);
    // So much is buffered after the first that nothing more is taken
    let large = "x".repeat(100_000);
    for topic in ["a", "b", "c"] {
        let mut p = Client::connect(&mqtt, topic).await;
        p.send(&publish_with(topic, &large, 1, 1, true, false))
            .await;
        assert_eq!(p.read().await, None, "{topic}");
    }
    log.refuse_writes(false);
    let mut p = Client::connect(&mqtt, "b").await;
    p.send(&publish_with("b", &large, 1, 1, true, false)).await;
    assert_eq!(p.read().await.unwrap().0, PUBACK);
    drop(log);
    drop(mqtt); // Killed
    let mqtt = start();
    let retained = mqtt.retained.lock().unwrap();
    assert!(retained.iter().any(|(subject, _)| subject == "b"));
}

#[tokio::test]
async fn the_retry_of_a_retained_message_waits_for_the_disk_too() {
    for payload in ["new", ""] {
        let (_guard, dir) = temp();
        let start = || {
            let persistence = Persistence {
                dir: dir.clone(),
                recent: None,
                sync_always: true,
            };
            broker_with("", "", Some(persistence))
        };
        let mqtt = start();
        let mut p = Client::connect(&mqtt, "p").await;
        retain(&mut p, "cfg", "old").await;
        let log = mqtt.retained.lock().unwrap().log().unwrap().clone();
        log.refuse_writes(true);
        let message = publish_with("cfg", payload, 1, 1, true, false);
        for _ in 0..3 {
            let mut p = Client::connect(&mqtt, "p").await;
            p.send(&message).await;
            assert_eq!(p.read().await, None);
        }
        log.refuse_writes(false);
        let mut p = Client::connect(&mqtt, "p").await;
        p.send(&message).await;
        assert_eq!(p.read().await.unwrap().0, PUBACK);
        drop(log);
        drop(mqtt); // Killed
        let mqtt = start();
        let retained = mqtt.retained.lock().unwrap();
        let values: Vec<_> = retained.iter().map(|(_, r)| r.payload.clone()).collect();
        let expected = if payload.is_empty() {
            vec![]
        } else {
            vec!["new"]
        };
        assert_eq!(values, expected);
    }
}

#[tokio::test]
async fn the_retry_of_a_refused_qos_2_publish_is_stored_before_it_is_acknowledged() {
    let (_guard, dir) = temp();
    let start = || {
        let persistence = Persistence {
            dir: dir.clone(),
            recent: None,
            sync_always: true,
        };
        broker_with("", "", Some(persistence))
    };
    let mqtt = start();
    let mut subscriber = Client::resume(&mqtt, "subscriber").await;
    subscriber.subscribe("t", 2).await;
    subscriber.disconnect().await;
    let mut p = Client::connect(&mqtt, "p").await;
    p.publish("t", "before").await;
    let journal = mqtt.journal.clone().unwrap();
    journal.refuse_writes(true);
    let mut large = Client::connect(&mqtt, "large").await;
    large.send(&publish("t", &"x".repeat(100_000), 1, 9)).await;
    assert_eq!(large.read().await, None);
    // Refused by the journal, as its buffer is full
    let mut two = Client::resume(&mqtt, "two").await;
    two.send(&publish("t", "two", 2, 9)).await;
    assert_eq!(two.read().await, None);
    journal.refuse_writes(false);
    let mut two = Client::resume(&mqtt, "two").await;
    two.send(&publish_with("t", "two", 2, 9, false, true)).await;
    assert_eq!(two.read().await.map(|(first, _)| first), Some(PUBREC));
    drop(journal);
    drop(mqtt); // Killed
    let mut subscriber = Client::resume(&start(), "subscriber").await;
    let mut got = subscriber.payloads().await;
    got.retain(|p| p.len() < 100);
    assert!(got.iter().any(|p| p == "two"), "{got:?}");
}

// ---- Retained messages, which are read as the client takes them

/// Retains `x` on `r/000`, `r/001`, ...
async fn retain_many(mqtt: &Arc<Mqtt>, count: usize, payload: &str) -> Client {
    let mut publisher = Client::connect(mqtt, "publisher").await;
    for i in 0..count {
        retain(&mut publisher, &format!("r/{i:03}"), payload).await;
    }
    publisher
}

async fn retain(publisher: &mut Client, topic: &str, payload: &str) {
    let message = publish_with(topic, payload, 1, 1, true, false);
    publisher.send(&message).await;
    while publisher.read().await.expect("closed").0 != PUBACK {}
}

/// Everything that arrives while each message is acknowledged
async fn take_all(client: &mut Client) -> Vec<Got> {
    let mut got = Vec::new();
    while let Ok(Some(packet)) = client.read_within(Duration::from_millis(300)).await {
        if let Some(m) = message(&packet) {
            if m.qos > 0 {
                client.send(&ack(PUBACK, m.pid)).await;
            }
            got.push(m);
        }
    }
    got
}

fn topics(got: &[Got]) -> Vec<&str> {
    got.iter().map(|m| &m.topic[..]).collect()
}

fn payloads_on<'a>(got: &'a [Got], topic: &str) -> Vec<&'a str> {
    let on_topic = got.iter().filter(|m| m.topic == topic);
    on_topic.map(|m| &m.payload[..]).collect()
}

#[tokio::test(start_paused = true)]
async fn a_client_gets_all_retained_messages_however_few_may_be_queued() {
    let mqtt = broker("", "max_queued_messages: 10\nmax_queued_bytes: 1000", None);
    let _publisher = retain_many(&mqtt, 300, &"x".repeat(1000)).await;
    let expected: Vec<String> = (0..300).map(|i| format!("r/{i:03}")).collect();
    for qos in [0, 1] {
        let mut client = Client::connect(&mqtt, "client").await;
        client.subscribe("r/#", qos).await;
        assert_eq!(topics(&take_all(&mut client).await), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn a_filter_repeated_in_a_packet_gets_the_retained_messages_once() {
    let mqtt = broker("", "", None);
    let _publisher = retain_many(&mqtt, 100, "x").await;
    let mut client = Client::connect(&mqtt, "client").await;
    let filters = [&string("#")[..], &[0]].concat().repeat(100);
    client
        .send(&packet(0x82, &[&[0, 1], &filters[..]].concat()))
        .await;
    assert_eq!(client.messages().await.len(), 100);
}

#[tokio::test(start_paused = true)]
async fn a_client_that_subscribes_again_and_again_without_reading_takes_no_memory() {
    let mqtt = broker("", "max_queued_messages: 10\nmax_queued_bytes: 1000", None);
    let _publisher = retain_many(&mqtt, 100, &"x".repeat(1000)).await;
    let mut client = Client::connect(&mqtt, "client").await;
    for _ in 0..200 {
        client.send(&subscribe("#", 0)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let got = client.messages().await.len();
    // The last time all of them, and before that what the connection holds
    assert!((100..=300).contains(&got), "got {got} messages");
}

#[tokio::test]
async fn retained_messages_do_not_pile_up_with_each_reconnect() {
    let mqtt = broker("", "max_queued_messages: 10", None);
    let mut publisher = retain_many(&mqtt, 200, "x").await;
    for _ in 0..50 {
        let mut dev = Client::resume(&mqtt, "dev").await;
        dev.send(&subscribe("r/#", 1)).await;
        dev.ping().await;
        dev.vanish().await;
    }
    publisher.publish("r/cmd", "restart").await;
    {
        let sessions = mqtt.sessions.lock().unwrap();
        let Some(Slot::Offline(session)) = sessions.get("dev") else {
            panic!("no session");
        };
        assert_eq!((session.queued.len(), session.rx.len()), (0, 1));
    }
    let mut dev = Client::resume(&mqtt, "dev").await;
    let got = take_all(&mut dev).await;
    assert_eq!(payloads_on(&got, "r/cmd"), ["restart"]);
}

#[tokio::test(start_paused = true)]
async fn a_resumed_session_gets_the_retained_messages_it_did_not_get_yet() {
    let mqtt = broker("", "", None);
    let mut publisher = retain_many(&mqtt, 250, "x").await;
    let mut dev = Client::resume(&mqtt, "dev").await;
    dev.send(&subscribe("r/#", 1)).await;
    assert_eq!(dev.messages().await.len(), MAX_INFLIGHT);
    dev.vanish().await;
    // Not kept for a client that is offline, and yet the current value
    let message = publish_with("r/240", "new", 0, 0, true, false);
    publisher.send(&message).await;
    publisher.ping().await;

    // It does not subscribe again, as its session is there
    let mut dev = Client::resume(&mqtt, "dev").await;
    let got = take_all(&mut dev).await;
    let expected: Vec<String> = (0..250).map(|i| format!("r/{i:03}")).collect();
    assert_eq!(topics(&got), expected);
    assert_eq!(payloads_on(&got, "r/240"), ["new"]);
}

#[tokio::test(start_paused = true)]
async fn no_retained_message_overtakes_a_newer_one() {
    let mqtt = broker("", "", None);
    let mut publisher = retain_many(&mqtt, 250, "old").await;
    let mut client = Client::connect(&mqtt, "client").await;
    client.send(&subscribe("r/#", 1)).await;
    let sent = client.messages().await;
    // While the client is still to get most of the retained messages
    publisher.publish("r/239", "live").await;
    retain(&mut publisher, "r/240", "new1").await;
    retain(&mut publisher, "r/240", "new2").await;
    retain(&mut publisher, "r/241", "").await;
    retain(&mut publisher, "r/250", "new").await;
    for m in sent {
        client.send(&ack(PUBACK, m.pid)).await;
    }
    let got = take_all(&mut client).await;
    assert_eq!(payloads_on(&got, "r/238"), ["old"]);
    assert_eq!(payloads_on(&got, "r/239"), ["old", "live"]);
    // Not the old value any more: the new ones are on their way
    assert_eq!(payloads_on(&got, "r/240"), ["new1", "new2"]);
    assert_eq!(payloads_on(&got, "r/241"), [""]);
    assert_eq!(payloads_on(&got, "r/249"), ["old"]);
    assert_eq!(payloads_on(&got, "r/250"), ["new"]);
}

#[tokio::test(start_paused = true)]
async fn a_retained_message_that_changes_while_the_queue_is_full_is_not_missed() {
    // Without waiting, the publisher is held up, and nothing is dropped
    for wait in [true, false] {
        let mqtt = broker("", "max_queued_messages: 5", None);
        let mut publisher = retain_many(&mqtt, 250, "old").await;
        let mut client = Client::connect(&mqtt, "client").await;
        client.send(&subscribe("r/#", 1)).await;
        let sent = client.messages().await;
        // More than its queue takes
        for i in 230..250 {
            let message = publish_with(&format!("r/{i:03}"), "new", 1, 1, true, false);
            publisher.send(&message).await;
        }
        if wait {
            publisher.ping().await;
        }
        for m in sent {
            client.send(&ack(PUBACK, m.pid)).await;
        }
        let got = take_all(&mut client).await;
        for i in 230..250 {
            let topic = format!("r/{i:03}");
            assert_eq!(payloads_on(&got, &topic).last(), Some(&"new"), "{topic}");
        }
        assert_eq!(payloads_on(&got, "r/229"), ["old"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_retained_message_with_qos_0_does_not_wait_for_acknowledgements() {
    let mqtt = broker("", "", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    retain(&mut publisher, "state", "on").await;
    let login = Login {
        id: "dev",
        v5: Some((0, 1)),
        ..Login::default()
    };
    let (mut dev, _) = Client::login(&mqtt, login).await;
    let subscribe5 =
        |topic: &str, qos: u8| packet(0x82, &[&[0, 1, 0], &string(topic)[..], &[qos]].concat());
    dev.send(&subscribe5("cmd", 1)).await;
    dev.ping().await;
    publisher.publish("cmd", "do").await;
    assert_eq!(dev.packets().await.len(), 1);
    // Reads the state before it acknowledges the command
    dev.send(&subscribe5("state", 0)).await;
    let got: Vec<u8> = dev
        .packets()
        .await
        .iter()
        .map(|(first, _)| *first)
        .collect();
    assert_eq!(got, [0x90, 0x31]);
    // With QoS 1 there is no room for it
    dev.send(&subscribe5("state", 1)).await;
    let got: Vec<u8> = dev
        .packets()
        .await
        .iter()
        .map(|(first, _)| *first)
        .collect();
    assert_eq!(got, [0x90]);
}

#[tokio::test(start_paused = true)]
async fn what_was_queued_before_a_subscribe_comes_before_the_retained_messages() {
    let mqtt = broker("", "", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    let mut dev = Client::resume(&mqtt, "dev").await;
    dev.subscribe("status", 1).await;
    dev.disconnect().await;
    for value in ["1", "2", "3"] {
        retain(&mut publisher, "status", value).await;
    }
    let login = Login {
        id: "dev",
        persistent: true,
        ..Login::default()
    };
    let mut dev = Client::open(&mqtt);
    // Subscribes before it is sent anything
    dev.send(&[login.packet(), subscribe("status", 1)].concat())
        .await;
    let got = take_all(&mut dev).await;
    assert_eq!(payloads_on(&got, "status"), ["1", "2", "3", "3"]);
}

#[tokio::test(start_paused = true)]
async fn no_more_retained_messages_come_after_an_unsubscribe() {
    let mqtt = broker("", "", None);
    let _publisher = retain_many(&mqtt, 250, "x").await;
    let mut client = Client::connect(&mqtt, "client").await;
    client.send(&subscribe("r/#", 1)).await;
    client.send(&subscribe("r/249", 1)).await;
    let sent = client.messages().await;
    assert_eq!(sent.len(), MAX_INFLIGHT);
    let filter = [&[0, 2], &string("r/#")[..]].concat();
    client.send(&packet(0xa2, &filter)).await;
    client.ping().await;
    for m in sent {
        client.send(&ack(PUBACK, m.pid)).await;
    }
    assert_eq!(topics(&take_all(&mut client).await), ["r/249"]);
}

#[tokio::test]
async fn reconnecting_leaves_no_timers_behind() {
    let mqtt = broker("", "", None);
    let login = || Login {
        id: "dev",
        persistent: true,
        v5: Some((365 * 86400, 10)),
        ..Login::default()
    };
    let alive = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    Client::login(&mqtt, login()).await.0.vanish().await;
    let before = alive();
    for _ in 0..20 {
        Client::login(&mqtt, login()).await.0.vanish().await;
    }
    assert!(alive() <= before, "{before} tasks before, {} now", alive());
}

#[tokio::test(start_paused = true)]
async fn messages_from_before_a_reconnect_are_not_overtaken() {
    for clean in [true, false] {
        let mqtt = broker("", "max_queued_messages: 3", None);
        let mut other = Client::connect(&mqtt, "other").await;
        let mut slow = stuck_subscriber(&mqtt, &mut other, "t", 3).await;
        let login = || Login {
            id: "p",
            persistent: !clean,
            ..Login::default()
        };
        let mut p = Client::login(&mqtt, login()).await.0;
        let old: Vec<u8> = (1..=5)
            .flat_map(|i| publish("t", &format!("old{i}"), 0, 0))
            .collect();
        p.send(&old).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Twice, the last time without waiting for the CONNACK
        let _p = Client::login(&mqtt, login()).await;
        let mut p = Client::open(&mqtt);
        p.send(&[login().packet(), publish("t", "new", 0, 0)].concat())
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut got = Vec::new();
        for m in take_all(&mut slow).await {
            if m.payload != "x" {
                got.push(m.payload);
            }
        }
        assert_eq!(got, ["old1", "old2", "old3", "old4", "old5", "new"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_gets_state_at_qos_0_while_commands_wait_for_it() {
    let mqtt = broker("", "", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher
        .send(&publish_with("state", "on", 1, 1, true, false))
        .await;
    assert_eq!(publisher.read().await.unwrap().0, PUBACK);
    let login = Login {
        id: "dev",
        v5: Some((0, 1)),
        ..Login::default()
    };
    let (mut dev, _) = Client::login(&mqtt, login).await;
    let subscribe5 =
        |topic: &str, qos: u8| packet(0x82, &[&[0, 1, 0], &string(topic)[..], &[qos]].concat());
    dev.send(&subscribe5("cmd", 1)).await;
    dev.ping().await;
    publisher.publish("cmd", "do 1").await;
    publisher.publish("cmd", "do 2").await;
    assert_eq!(dev.packets().await.len(), 1);
    dev.send(&subscribe5("state", 0)).await;
    let mut got = Vec::new();
    while let Ok(Some((first, _))) = dev.read_within(Duration::from_secs(30)).await {
        got.push(first);
    }
    assert_eq!(got, [0x90, 0x31]);
}

#[tokio::test(start_paused = true)]
async fn a_client_gets_state_at_qos_0_with_more_commands_than_the_window() {
    let mqtt = broker("", "", None);
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    publisher
        .send(&publish_with("state", "on", 1, 1, true, false))
        .await;
    assert_eq!(publisher.read().await.unwrap().0, PUBACK);
    let mut dev = Client::connect(&mqtt, "dev").await;
    dev.subscribe("cmd", 1).await;
    for _ in 0..MAX_INFLIGHT + 1 {
        publisher.publish("cmd", "do").await;
    }
    assert_eq!(dev.packets().await.len(), MAX_INFLIGHT);
    dev.send(&subscribe("state", 0)).await;
    let got: Vec<u8> = dev
        .packets()
        .await
        .iter()
        .map(|(first, _)| *first)
        .collect();
    assert_eq!(got, [0x90, 0x31]);
}

#[tokio::test]
#[cfg(unix)]
async fn retained_messages_survive_a_start_that_cannot_read_those_in_ram() {
    let (_guard, dir) = temp();
    let (disk, ram) = (dir.join("disk"), dir.join("ram"));
    let open = || RetainedStore::open(&disk, Some(&ram), false).unwrap();
    let value = |s: &RetainedStore, k: &str| {
        s.iter()
            .find(|(t, _)| *t == k.as_bytes())
            .map(|(_, r)| String::from_utf8_lossy(&r.payload).into_owned())
    };
    // Run 1: ids 1, 2, 3 in RAM; the broker crashes
    let mut store = open();
    for (k, v) in [("a", "a1"), ("b", "b1"), ("cfg", "old")] {
        store.set(k.into(), v.into(), 1, None);
    }
    assert!(store.log().unwrap().clone().commit().await);
    drop(store);
    // Run 2: too many open files, for the store in RAM
    let file = ram.join("00000000000000000001.log");
    let content = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&file, &file).unwrap();
    let mut store = open();
    store.set("cfg".into(), "new".into(), 1, None);
    let log = store.log().unwrap().clone();
    assert!(log.clone().sync(Duration::ZERO).await);
    assert_eq!(value(&store, "cfg").as_deref(), Some("new"));
    drop((store, log));
    // Run 3
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, content).unwrap();
    let store = open();
    let got = ["a", "b", "cfg"].map(|k| value(&store, k));
    assert_eq!(
        got,
        [Some("a1".into()), Some("b1".into()), Some("new".into())]
    );
}

#[tokio::test]
#[cfg(unix)]
async fn queued_messages_survive_a_start_that_cannot_read_those_in_ram() {
    let (_guard, dir) = temp();
    let (disk, ram) = (dir.join("disk"), dir.join("ram"));
    let open = || Journal::open(&disk, Some(&ram), false).unwrap();
    let (journal, _) = open();
    let journal = Arc::new(journal);
    journal.append(b"dev", b"t", b"first", 1, false).unwrap();
    assert!(journal.clone().commit().await);
    drop(journal);
    let file = ram.join("00000000000000000001.log");
    let content = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&file, &file).unwrap();
    let (journal, _) = open();
    let journal = Arc::new(journal);
    journal.append(b"dev", b"t", b"second", 1, false).unwrap();
    assert!(journal.clone().sync(Duration::ZERO).await);
    drop(journal);
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, content).unwrap();
    let (_journal, owed) = open();
    let got: Vec<_> = owed["dev"]
        .iter()
        .map(|m| String::from_utf8_lossy(&m.payload).into_owned())
        .collect();
    assert_eq!(got, ["first", "second"]);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_stop_keeps_what_was_answered_though_another_session_is_busy() {
    let (_guard, dir) = temp();
    let (mqtt, gate) = with_stream(&dir).await;
    let ids: Vec<String> = (0..10).map(|i| format!("b{i}")).collect();
    {
        let _held = gate.held.lock().unwrap();
        api(&mqtt, "STREAM.NAMES", "nobody", "");
        for id in &ids {
            let mut c = Client::resume(&mqtt, id).await;
            c.send(&publish("s/a", id, 2, 7)).await;
            c.ping().await;
            c.vanish().await;
        }
    }
    // The answers may come after that to a later request, as they wait for the disk
    assert_eq!(stored_in_stream(&mqtt).await, 10);
    let answered = || {
        let sessions = mqtt.sessions.lock().unwrap();
        let answered = |slot: &Slot| match slot {
            Slot::Offline(s) => s.store_acks.as_ref().is_some_and(|a| a.rx.len() == 1),
            _ => false,
        };
        sessions.values().filter(|slot| answered(slot)).count()
    };
    while answered() < 10 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut a = Client::resume(&mqtt, "a").await;
    let held = gate.held.lock().unwrap();
    api(&mqtt, "STREAM.NAMES", "nobody", "");
    a.send(&publish("s/a", "a", 2, 7)).await;
    a.ping().await;
    a.vanish().await;
    mqtt.shutdown().await;
    drop(held);
    let known: Vec<_> = mqtt
        .snapshot(true)
        .sessions
        .into_iter()
        .filter(|s| s.exchanges.as_ref().is_some_and(|e| e.incoming == [7]))
        .map(|s| s.client_id)
        .collect();
    assert_eq!(known, ids);
}

#[tokio::test]
async fn only_clients_that_publish_to_streams_have_a_queue_for_store_acks() {
    let (_guard, dir) = temp();
    let (mqtt, _gate) = with_stream(&dir).await;
    for (id, topic, expected) in [("a", "elsewhere", false), ("b", "s/b", true)] {
        let mut c = Client::resume(&mqtt, id).await;
        c.send(&publish(topic, "x", 1, 7)).await;
        c.ping().await;
        c.vanish().await;
        let session = loop {
            let slot = mqtt.sessions.lock().unwrap().remove(id).unwrap();
            if let Slot::Offline(session) = slot {
                break session;
            }
            mqtt.sessions.lock().unwrap().insert(id.to_string(), slot);
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(session.store_acks.is_some(), expected, "{topic}");
        if let Some(acks) = &session.store_acks {
            let subject = [&acks.prefix[..], b"1"].concat();
            assert!(mqtt.has_interest(&subject));
            session.discard(&mqtt.broker);
            assert!(!mqtt.has_interest(&subject));
        }
    }
}

#[tokio::test]
async fn the_queues_of_all_sessions_have_a_limit_together() {
    let limits = "max_total_queued_bytes: 8000";
    let (_guard, dir) = temp();
    let mut mqtt = broker("", limits, Some(&dir));
    for id in ["a", "b"] {
        let mut client = Client::resume(&mqtt, id).await;
        client.subscribe("t", 1).await;
        client.disconnect().await;
    }
    let mut online = Client::connect(&mqtt, "online").await;
    online.subscribe("t", 1).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    for i in 0..10 {
        publisher.publish("t", &format!("{i:01000}")).await;
        // A client that is connected misses nothing
        let got = online.messages().await;
        assert_eq!(got.len(), 1);
        online.send(&ack(PUBACK, got[0].pid)).await;
    }
    online.ping().await;
    // Each counts for about 1,130 bytes, and the others can have 2,000
    let used = mqtt.budget.used();
    assert!((4_500..=6_000).contains(&used), "{used}");

    // As much after a restart
    mqtt.shutdown().await;
    mqtt = broker("", limits, Some(&dir));
    assert_eq!(mqtt.budget.used(), used);

    let mut count = 0;
    for id in ["a", "b"] {
        let mut client = Client::resume(&mqtt, id).await;
        let got = client.messages().await;
        // Sent, but the client may still go away without having them
        assert_eq!(mqtt.budget.used(), used - count * used / 5);
        count += got.len();
        for m in got {
            client.send(&ack(PUBACK, m.pid)).await;
        }
        client.ping().await;
    }
    assert_eq!(count, 5);
    assert_eq!(mqtt.budget.used(), 0);
}

#[tokio::test]
async fn a_session_that_ends_leaves_its_room_to_the_others() {
    let mqtt = broker("", "max_total_queued_bytes: 100000", None);
    for ack_one in [false, true] {
        let mut client = Client::resume(&mqtt, "dev").await;
        client.subscribe("t", 1).await;
        let mut publisher = Client::connect(&mqtt, "publisher").await;
        for i in 0..3 {
            publisher.publish("t", &format!("{i:01000}")).await;
        }
        let got = client.messages().await;
        assert_eq!(got.len(), 3);
        if ack_one {
            client.send(&ack(PUBACK, got[0].pid)).await;
            client.ping().await;
        }
        client.disconnect().await;
        publisher.publish("t", "offline").await;
        assert!(mqtt.budget.used() > 0);
        // A clean start ends the session
        let mut client = Client::connect(&mqtt, "dev").await;
        client.ping().await;
        assert_eq!(mqtt.budget.used(), 0);
    }
}

#[tokio::test]
async fn a_client_is_sent_no_more_bytes_than_it_may_have_queued_before_it_acknowledges() {
    let mqtt = broker("", "max_queued_bytes: 5000", None);
    let mut client = Client::connect(&mqtt, "client").await;
    client.subscribe("t", 1).await;
    let mut publisher = Client::connect(&mqtt, "publisher").await;
    for i in 0..8 {
        publisher.publish("t", &format!("{i:01000}")).await;
    }
    let mut total = 0;
    loop {
        let got = client.messages().await;
        if got.is_empty() {
            break;
        }
        assert!(got.len() <= 5, "{}", got.len());
        for m in got {
            assert_eq!(m.payload, format!("{total:01000}"));
            total += 1;
            client.send(&ack(PUBACK, m.pid)).await;
        }
        client.ping().await;
    }
    assert_eq!(total, 8);
    assert_eq!(mqtt.budget.used(), 0);
    // One larger than that is sent all the same
    publisher.publish("t", &"x".repeat(20_000)).await;
    assert_eq!(client.messages().await.len(), 1);
}
