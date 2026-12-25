use super::*;
use crate::config::JetStreamConfig;
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct RecordingRouter {
    pub sent: Mutex<Vec<(String, Message)>>,
    pub interest: Mutex<HashSet<String>>,
}

impl Router for RecordingRouter {
    fn route(&self, to: &[u8], msg: Message) -> usize {
        self.sent
            .lock()
            .unwrap()
            .push((String::from_utf8_lossy(to).into_owned(), msg));
        1
    }

    fn has_interest(&self, subject: &[u8]) -> bool {
        self.interest
            .lock()
            .unwrap()
            .contains(String::from_utf8_lossy(subject).as_ref())
    }
}

pub(super) struct TestEngine {
    pub _dir: tempfile::TempDir,
    pub config: JetStreamConfig,
    pub router: Arc<RecordingRouter>,
    pub engine: Engine,
}

impl TestEngine {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = JetStreamConfig {
            runtime_dir: None,
            store_dir: Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap(),
            sync_interval: None,
        };
        let router = Arc::new(RecordingRouter::default());
        let engine = Engine::open(config.clone(), router.clone(), Arc::default()).unwrap();
        TestEngine {
            _dir: dir,
            config,
            router,
            engine,
        }
    }

    /// Stops the engine as a clean shutdown would and opens the store again
    pub fn restart(&mut self) {
        for stream in self.engine.streams.values_mut() {
            stream.flush().unwrap();
        }
        self.engine =
            Engine::open(self.config.clone(), self.router.clone(), Arc::default()).unwrap();
    }

    pub fn send(
        &mut self,
        subject: &str,
        reply: Option<&str>,
        headers: Option<&str>,
        payload: &str,
    ) {
        self.engine.handle(Message {
            subject: Bytes::from(subject.to_string()),
            reply: reply.map(|r| Bytes::from(r.to_string())),
            headers: headers.map(|h| Bytes::from(h.to_string())),
            payload: Bytes::from(payload.to_string()),
        });
        self.engine.commit();
    }

    pub fn take(&self) -> Vec<(String, Message)> {
        std::mem::take(&mut *self.router.sent.lock().unwrap())
    }

    /// Sends an API request and returns the JSON reply
    pub fn request(&mut self, api: &str, payload: Value) -> Value {
        self.take();
        let body = if payload.is_null() {
            String::new()
        } else {
            payload.to_string()
        };
        self.send(&format!("$JS.API.{api}"), Some("reply"), None, &body);
        let sent = self.take();
        let (_, msg) = sent.iter().find(|(to, _)| to == "reply").expect("a reply");
        serde_json::from_slice(&msg.payload).unwrap()
    }

    pub fn publish(&mut self, subject: &str, headers: Option<&str>, payload: &str) -> Value {
        self.take();
        self.send(subject, Some("ack"), headers, payload);
        let sent = self.take();
        let (_, msg) = sent.iter().find(|(to, _)| to == "ack").expect("a pub ack");
        serde_json::from_slice(&msg.payload).unwrap()
    }

    /// Pulls a batch and returns the delivered payloads and ack subjects
    pub fn fetch(&mut self, stream: &str, consumer: &str, batch: u64) -> Vec<(String, String)> {
        self.take();
        self.send(
            &format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.{consumer}"),
            Some("inbox"),
            None,
            &json!({"batch": batch, "no_wait": true}).to_string(),
        );
        self.take()
            .into_iter()
            .filter(|(to, m)| to == "inbox" && m.reply.is_some())
            .map(|(_, m)| {
                (
                    String::from_utf8_lossy(&m.payload).into_owned(),
                    String::from_utf8_lossy(&m.reply.unwrap_or_default()).into_owned(),
                )
            })
            .collect()
    }
}

pub(super) fn create_stream(t: &mut TestEngine, config: Value) -> Value {
    let name = config["name"].as_str().unwrap().to_string();
    let reply = t.request(&format!("STREAM.CREATE.{name}"), config);
    assert!(reply.get("error").is_none(), "{reply}");
    reply
}

pub(super) fn create_consumer(t: &mut TestEngine, stream: &str, config: Value) -> Value {
    let name = config["durable_name"].as_str().unwrap().to_string();
    t.request(
        &format!("CONSUMER.CREATE.{stream}.{name}"),
        json!({"stream_name": stream, "config": config}),
    )
}

#[test]
fn publishes_are_acknowledged_with_their_sequence_and_deduplicated() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.>"]}));
    let id = Some("NATS/1.0\r\nNats-Msg-Id: m-1\r\n\r\n");
    assert_eq!(t.publish("s.a", id, "x"), json!({"stream": "S", "seq": 1}));
    assert_eq!(
        t.publish("s.a", id, "x"),
        json!({"stream": "S", "seq": 1, "duplicate": true})
    );
    assert_eq!(
        t.publish("s.b", None, "y"),
        json!({"stream": "S", "seq": 2})
    );
    let info = t.request("STREAM.INFO.S", Value::Null);
    assert_eq!(info["state"]["messages"], 2);
    assert_eq!(
        info["type"],
        "io.nats.jetstream.api.v1.stream_info_response"
    );
}

#[test]
fn message_ids_are_deduplicated_after_a_restart() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.>"]}));
    let id = Some("NATS/1.0\r\nNats-Msg-Id: m-1\r\n\r\n");
    assert_eq!(t.publish("s.a", id, "x"), json!({"stream": "S", "seq": 1}));
    t.restart();

    assert_eq!(
        t.publish("s.a", id, "x"),
        json!({"stream": "S", "seq": 1, "duplicate": true})
    );
    let other = Some("NATS/1.0\r\nNats-Msg-Id: m-2\r\n\r\n");
    assert_eq!(
        t.publish("s.a", other, "y"),
        json!({"stream": "S", "seq": 2})
    );
}

#[test]
fn message_ids_outside_the_duplicate_window_are_forgotten_on_restart() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "S", "subjects": ["s.>"], "duplicate_window": 100_000_000}),
    );
    let id = Some("NATS/1.0\r\nNats-Msg-Id: m-1\r\n\r\n");
    assert_eq!(t.publish("s.a", id, "x"), json!({"stream": "S", "seq": 1}));
    std::thread::sleep(Duration::from_millis(110));
    t.restart();

    assert_eq!(t.publish("s.a", id, "x"), json!({"stream": "S", "seq": 2}));
}

#[test]
fn memory_storage_is_refused() {
    let mut t = TestEngine::new();
    let reply = t.request(
        "STREAM.CREATE.M",
        json!({"name": "M", "subjects": ["m"], "storage": "memory"}),
    );
    assert_eq!(reply["error"]["err_code"], 10028, "{reply}");
    assert_eq!(
        t.request("STREAM.INFO.M", Value::Null)["error"]["err_code"],
        10059
    );

    create_stream(&mut t, json!({"name": "F", "subjects": ["f"]}));
    let reply = t.request(
        "STREAM.UPDATE.F",
        json!({"name": "F", "subjects": ["f"], "storage": "memory"}),
    );
    assert_eq!(reply["error"]["err_code"], 10028, "{reply}");
    assert_eq!(
        t.request("STREAM.INFO.F", Value::Null)["config"]["storage"],
        "file"
    );
}

#[test]
fn stream_names_can_be_filtered_by_subject() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "DEVICES", "subjects": ["te.device.>"]}),
    );
    create_stream(&mut t, json!({"name": "EVENTS", "subjects": ["events.*"]}));
    let names = |t: &mut TestEngine, subject: &str| {
        t.request("STREAM.NAMES", json!({"subject": subject}))["streams"].clone()
    };
    assert_eq!(names(&mut t, "te.device.child1.>"), json!(["DEVICES"]));
    assert_eq!(names(&mut t, "events.boot"), json!(["EVENTS"]));
    assert_eq!(names(&mut t, ">"), json!(["DEVICES", "EVENTS"]));
    assert_eq!(names(&mut t, "other"), json!([]));
    assert_eq!(t.request("STREAM.NAMES", Value::Null)["total"], 2);
}

#[test]
fn unknown_streams_and_overlapping_subjects_are_errors() {
    let mut t = TestEngine::new();
    assert_eq!(
        t.request("STREAM.INFO.NOPE", Value::Null)["error"]["err_code"],
        10059
    );
    create_stream(&mut t, json!({"name": "A", "subjects": ["dev.>"]}));
    let reply = t.request(
        "STREAM.CREATE.B",
        json!({"name": "B", "subjects": ["dev.1"]}),
    );
    assert_eq!(reply["error"]["err_code"], 10065);
}

#[test]
fn pull_consumer_delivers_with_ack_subjects_and_redelivers_unacked() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    for p in ["a", "b", "c"] {
        t.publish("s", None, p);
    }
    let info = create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "ack_policy": "explicit", "ack_wait": 1}),
    );
    assert_eq!(info["num_pending"], 3);

    let got = t.fetch("S", "w", 2);
    assert_eq!(
        got.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(
        got[0].1,
        "$JS.ACK.S.w.1.1.1.".to_string() + got[0].1.split('.').nth(7).unwrap() + ".2"
    );
    t.send(&got[0].1, None, None, "+ACK");

    // "b" was not acked and its 1ns ack wait has passed.
    let again = t.fetch("S", "w", 2);
    assert_eq!(again[0].0, "b");
    assert!(again[0].1.starts_with("$JS.ACK.S.w.2.2."), "{}", again[0].1);
    assert_eq!(again[1].0, "c");

    let info = t.request("CONSUMER.INFO.S.w", Value::Null);
    assert_eq!(info["ack_floor"]["stream_seq"], 1);
    assert_eq!(info["num_ack_pending"], 2);
}

#[test]
fn every_delivery_takes_a_consumer_sequence() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    t.publish("S", None, "a");
    t.publish("S", None, "b");
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "ack_policy": "explicit"}),
    );
    let first = t.fetch("S", "w", 1);
    t.send(&first[0].1, None, None, "-NAK");
    let again = t.fetch("S", "w", 1);
    assert!(again[0].1.starts_with("$JS.ACK.S.w.2.1.2."), "{again:?}");
    let next = t.fetch("S", "w", 1);
    assert!(next[0].1.starts_with("$JS.ACK.S.w.1.2.3."), "{next:?}");

    // The floor counts from the first delivery of what is pending.
    let before = t.request("CONSUMER.INFO.S.w", Value::Null);
    assert_eq!(before["delivered"]["consumer_seq"], 3);
    assert_eq!(before["ack_floor"]["consumer_seq"], 0);
    assert!(before["delivered"]["last_active"].is_string(), "{before}");
    assert_eq!(before["ack_floor"].get("last_active"), None);
    t.send(&again[0].1, None, None, "+ACK");
    let after = t.request("CONSUMER.INFO.S.w", Value::Null);
    assert!(after["ack_floor"]["last_active"].is_string(), "{after}");
}

#[test]
fn a_nak_can_delay_the_next_delivery() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    t.publish("S", None, "a");
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "ack_policy": "explicit"}),
    );
    let got = t.fetch("S", "w", 1);
    t.send(&got[0].1, None, None, "-NAK {\"delay\": 3600000000000}");
    assert!(t.fetch("S", "w", 1).is_empty());
    t.send(&got[0].1, None, None, "-NAK {\"delay\": 1}");
    assert_eq!(t.fetch("S", "w", 1).len(), 1);
}

#[test]
fn backoff_sets_how_long_each_delivery_waits_for_its_ack() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    t.publish("S", None, "a");
    let hour = 3_600_000_000_000i64;
    let config = json!({"durable_name": "w", "ack_policy": "explicit",
                        "backoff": [1, hour], "max_deliver": 5});
    let info = create_consumer(&mut t, "S", config);
    assert_eq!(info["config"]["ack_wait"], 1);
    assert_eq!(info["config"]["backoff"], json!([1, hour]));
    // Due again at once after the first delivery, in an hour after the second.
    assert_eq!(t.fetch("S", "w", 1).len(), 1);
    assert_eq!(t.fetch("S", "w", 1).len(), 1);
    assert!(t.fetch("S", "w", 1).is_empty());

    let reply = t.request(
        "CONSUMER.CREATE.S.x",
        json!({"stream_name": "S", "config": {"durable_name": "x", "ack_policy": "explicit",
               "backoff": [1, 2, 3], "max_deliver": 2}}),
    );
    assert_eq!(error_code(&reply), 10116, "{reply}");
}

#[test]
fn unsupported_consumer_settings_are_refused() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    for setting in [
        json!({"rate_limit_bps": 1000}),
        json!({"replay_policy": "original"}),
        json!({"priority_policy": "overflow", "priority_groups": ["g"]}),
        json!({"priority_policy": "pinned_client"}),
        json!({"ack_policy": "flow_control"}),
    ] {
        let mut config = json!({"durable_name": "w"});
        config
            .as_object_mut()
            .unwrap()
            .extend(setting.as_object().unwrap().clone());
        let reply = t.request(
            "CONSUMER.CREATE.S.w",
            json!({"stream_name": "S", "config": config}),
        );
        assert_eq!(error_code(&reply), 10012, "{reply}");
    }
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "ack_policy": "none", "rate_limit_bps": 0,
               "replay_policy": "instant", "priority_policy": "none", "sample_freq": "100%"}),
    );
}

#[test]
fn a_mirror_has_no_lag_once_it_has_all_messages_the_origin_holds() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "O"}));
    for i in 1..=4 {
        t.publish("O", None, &i.to_string());
    }
    // The origin's last messages are gone, so the mirror never gets there.
    for seq in [3, 4] {
        t.request("STREAM.MSG.DELETE.O", json!({"seq": seq}));
    }
    let info = create_stream(&mut t, json!({"name": "M", "mirror": {"name": "O"}}));
    assert_eq!(info["state"]["messages"], 2, "{info}");
    assert_eq!(info["mirror"]["lag"], 0, "{info}");
}

#[test]
fn waiting_pull_requests_take_turns() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "ack_policy": "explicit"}),
    );
    // Two readers wait on the same consumer before any message arrives.
    for inbox in ["inbox.a", "inbox.b"] {
        t.send(
            "$JS.API.CONSUMER.MSG.NEXT.S.w",
            Some(inbox),
            None,
            &json!({"batch": 10}).to_string(),
        );
    }
    t.take();
    for p in ["1", "2", "3", "4"] {
        t.send("s", Some("ack"), None, p);
    }
    let got: Vec<(String, String)> = t
        .take()
        .into_iter()
        .filter(|(to, _)| to.starts_with("inbox."))
        .map(|(to, m)| (to, String::from_utf8_lossy(&m.payload).into_owned()))
        .collect();
    let to = |inbox: &str| -> Vec<&str> {
        got.iter()
            .filter(|(to, _)| to == inbox)
            .map(|(_, p)| p.as_str())
            .collect()
    };
    assert_eq!(to("inbox.a"), vec!["1", "3"]);
    assert_eq!(to("inbox.b"), vec!["2", "4"]);
}

#[test]
fn an_empty_no_wait_pull_gets_404() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "ack_policy": "explicit"}),
    );
    t.send(
        "$JS.API.CONSUMER.MSG.NEXT.S.w",
        Some("inbox"),
        None,
        r#"{"batch":1,"no_wait":true}"#,
    );
    let sent = t.take();
    let headers = sent[0].1.headers.clone().unwrap();
    assert!(headers.starts_with(b"NATS/1.0 404 No Messages\r\n"));
}

#[test]
fn work_queue_removes_acknowledged_messages() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "WQ", "retention": "workqueue"}));
    t.publish("WQ", None, "job");
    create_consumer(
        &mut t,
        "WQ",
        json!({"durable_name": "w", "ack_policy": "explicit"}),
    );
    let got = t.fetch("WQ", "w", 1);
    t.send(&got[0].1, None, None, "");
    assert_eq!(
        t.request("STREAM.INFO.WQ", Value::Null)["state"]["messages"],
        0
    );
}

#[test]
fn per_subject_history_and_expected_sequence_support_key_value_buckets() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "KV_cfg", "subjects": ["$KV.cfg.>"], "max_msgs_per_subject": 2, "allow_direct": true}),
    );
    for v in ["1", "2", "3"] {
        t.publish("$KV.cfg.interval", None, v);
    }
    assert_eq!(
        t.request("STREAM.INFO.KV_cfg", Value::Null)["state"]["messages"],
        2
    );

    let stale = Some("NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: 2\r\n\r\n");
    assert_eq!(
        t.publish("$KV.cfg.interval", stale, "4")["error"]["err_code"],
        10071
    );
    let current = Some("NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: 3\r\n\r\n");
    assert_eq!(t.publish("$KV.cfg.interval", current, "4")["seq"], 4);

    t.send(
        "$JS.API.DIRECT.GET.KV_cfg.$KV.cfg.interval",
        Some("r"),
        None,
        "",
    );
    let (_, msg) = t.take().pop().unwrap();
    assert_eq!(msg.payload, Bytes::from("4"));
    let headers = msg.headers.unwrap();
    assert_eq!(api::header(&headers, "Nats-Sequence"), Some("4"));
    assert_eq!(
        api::header(&headers, "Nats-Expected-Last-Subject-Sequence"),
        Some("3")
    );

    t.send(
        "$JS.API.DIRECT.GET.KV_cfg.$KV.cfg.missing",
        Some("r"),
        None,
        "",
    );
    let (_, msg) = t.take().pop().unwrap();
    assert!(msg.headers.unwrap().starts_with(b"NATS/1.0 404"));
}

#[test]
fn last_per_subject_delivers_the_newest_message_of_each_subject() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.*"]}));
    for (subject, p) in [("s.a", "a1"), ("s.b", "b1"), ("s.a", "a2")] {
        t.publish(subject, None, p);
    }
    let info = create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "deliver_policy": "last_per_subject",
            "filter_subject": ">", "ack_policy": "none"}),
    );
    assert_eq!(info["num_pending"], 2);
    let got: Vec<String> = t.fetch("S", "w", 5).into_iter().map(|(p, _)| p).collect();
    assert_eq!(got, vec!["b1", "a2"]);
}

#[test]
fn last_per_subject_consumer_keeps_its_undelivered_messages_over_a_restart() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.*"]}));
    for (subject, p) in [("s.a", "a1"), ("s.b", "b1"), ("s.c", "c1"), ("s.a", "a2")] {
        t.publish(subject, None, p);
    }
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "w", "deliver_policy": "last_per_subject",
            "filter_subject": ">", "ack_policy": "none"}),
    );
    let got: Vec<String> = t.fetch("S", "w", 1).into_iter().map(|(p, _)| p).collect();
    assert_eq!(got, vec!["b1"]);
    t.restart();

    assert_eq!(
        t.request("CONSUMER.INFO.S.w", Value::Null)["num_pending"],
        2
    );
    t.publish("s.d", None, "d1");
    let got: Vec<String> = t.fetch("S", "w", 5).into_iter().map(|(p, _)| p).collect();
    assert_eq!(got, vec!["c1", "a2", "d1"]);
}

#[test]
fn consumer_filters_are_checked_as_nats_server_does() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["te.>"]}));
    for (config, code) in [
        (json!({"filter_subject": "a..b"}), 10052),
        (json!({"filter_subject": "a.>.b"}), 10052),
        (json!({"filter_subjects": ["te.a", ""]}), 10139),
        (json!({"filter_subjects": ["te.>", "te.a"]}), 10138),
        (json!({"filter_subjects": ["te.*", "te.a"]}), 10138),
        (
            json!({"filter_subject": "te.a", "filter_subjects": ["te.b"]}),
            10136,
        ),
    ] {
        let mut config = config;
        config["durable_name"] = json!("c");
        let reply = create_consumer(&mut t, "S", config.clone());
        assert_eq!(reply["error"]["err_code"], code, "{config}: {reply}");
    }
    // Filters outside the stream's subjects are accepted, as by nats-server:
    // a mirror or a stream with sources lists no subjects at all.
    for filter in ["te/device/main/#", "other.>", "te", "te.device.>", ">"] {
        let reply = create_consumer(
            &mut t,
            "S",
            json!({"durable_name": "c", "filter_subject": filter}),
        );
        assert!(reply.get("error").is_none(), "{filter}: {reply}");
    }
    let reply = create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "d", "filter_subjects": ["te.a.>", "te.b", "x.*"]}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
}

#[test]
fn filtered_consumers_read_mirrors_and_sourced_streams() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "O", "subjects": ["o.*"]}));
    for (subject, p) in [("o.a", "a1"), ("o.b", "b1"), ("o.a", "a2")] {
        t.publish(subject, None, p);
    }
    create_stream(&mut t, json!({"name": "M", "mirror": {"name": "O"}}));
    create_stream(&mut t, json!({"name": "S", "sources": [{"name": "O"}]}));
    t.engine.commit();
    for stream in ["M", "S"] {
        let reply = create_consumer(
            &mut t,
            stream,
            json!({"durable_name": "c", "filter_subject": "o.a", "ack_policy": "none"}),
        );
        assert!(reply.get("error").is_none(), "{stream}: {reply}");
        let got: Vec<String> = t
            .fetch(stream, "c", 5)
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(got, vec!["a1", "a2"], "{stream}");
    }
}

#[test]
fn consumer_updates_keep_the_start_and_ack_settings() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.*"]}));
    for (subject, p) in [("s.a", "a1"), ("s.b", "b1"), ("s.a", "a2"), ("s.b", "b2")] {
        t.publish(subject, None, p);
    }
    let config = json!({"durable_name": "c", "ack_policy": "none", "filter_subject": "s.a"});
    create_consumer(&mut t, "S", config.clone());
    let got: Vec<String> = t.fetch("S", "c", 2).into_iter().map(|(p, _)| p).collect();
    assert_eq!(got, vec!["a1", "a2"]);

    for change in [
        json!({"deliver_policy": "new"}),
        json!({"deliver_policy": "by_start_sequence", "opt_start_seq": 1}),
        json!({"ack_policy": "explicit"}),
        json!({"deliver_subject": "out"}),
    ] {
        let mut changed = config.clone();
        changed
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        let reply = create_consumer(&mut t, "S", changed);
        assert_eq!(reply["error"]["err_code"], 10012, "{change}: {reply}");
    }

    // A new filter is allowed, keeps the position and counts what it now matches.
    let reply = create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "c", "ack_policy": "none", "filter_subject": "s.b"}),
    );
    assert_eq!(reply["num_pending"], 1, "{reply}");
    let got: Vec<String> = t.fetch("S", "c", 5).into_iter().map(|(p, _)| p).collect();
    assert_eq!(got, vec!["b2"]);
}

#[test]
fn push_consumer_delivers_while_someone_listens() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    t.publish("S", None, "1");
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "p", "deliver_subject": "out", "ack_policy": "none"}),
    );
    t.engine.tick();
    assert_eq!(deliveries(&t.take(), "out"), Vec::<String>::new());

    t.router.interest.lock().unwrap().insert("out".into());
    t.engine.tick();
    t.send("S", None, None, "2");
    assert_eq!(deliveries(&t.take(), "out"), vec!["1", "2"]);
}

fn deliveries(sent: &[(String, Message)], to: &str) -> Vec<String> {
    sent.iter()
        .filter(|(t, m)| t == to && m.reply.is_some())
        .map(|(_, m)| String::from_utf8_lossy(&m.payload).into_owned())
        .collect()
}

#[test]
fn streams_and_durable_consumer_positions_survive_a_restart() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "max_msgs": 100}));
    for i in 0..5 {
        t.publish("S", None, &i.to_string());
    }
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "d", "ack_policy": "explicit"}),
    );
    for (_, ack) in t.fetch("S", "d", 2) {
        t.send(&ack, None, None, "+ACK");
    }
    t.restart();

    let info = t.request("STREAM.INFO.S", Value::Null);
    assert_eq!(info["state"]["messages"], 5);
    assert_eq!(info["config"]["max_msgs"], 100);
    let consumer = t.request("CONSUMER.INFO.S.d", Value::Null);
    assert_eq!(consumer["ack_floor"]["stream_seq"], 2);
    let next: Vec<String> = t.fetch("S", "d", 1).into_iter().map(|(p, _)| p).collect();
    assert_eq!(next, vec!["2"]);
}

#[test]
fn purging_one_subject_keeps_the_others() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.*"]}));
    t.publish("s.a", None, "");
    t.publish("s.b", None, "");
    let reply = t.request("STREAM.PURGE.S", json!({"filter": "s.a"}));
    assert_eq!(reply["purged"], 1);
    assert_eq!(
        t.request("STREAM.INFO.S", Value::Null)["state"]["messages"],
        1
    );
}

#[test]
fn a_pull_request_that_never_expires_is_accepted() {
    // The longest expiry a client can ask for
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    create_consumer(&mut t, "S", json!({"durable_name": "w"}));
    t.send(
        "$JS.API.CONSUMER.MSG.NEXT.S.w",
        Some("inbox"),
        None,
        &format!(r#"{{"batch":1,"expires":{}}}"#, i64::MAX),
    );
    t.engine.tick();
    t.take();
    t.send("S", None, None, "late");
    assert_eq!(deliveries(&t.take(), "inbox"), vec!["late"]);
}

pub(super) fn info(t: &mut TestEngine, stream: &str) -> Value {
    t.request(&format!("STREAM.INFO.{stream}"), Value::Null)
}

pub(super) fn error_code(reply: &Value) -> u64 {
    reply["error"]["err_code"].as_u64().unwrap_or(0)
}

#[test]
fn rollup_headers_replace_the_subject_or_the_whole_stream() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "R", "subjects": ["r.>"]}));
    let refused = t.publish("r.a", Some("NATS/1.0\r\nNats-Rollup: sub\r\n\r\n"), "x");
    assert_eq!(
        refused,
        json!({"error": {"code": 500, "err_code": 10111, "description": "rollup not permitted"}, "stream": "R", "seq": 0})
    );

    create_stream(
        &mut t,
        json!({"name": "R2", "subjects": ["r2.>"], "allow_rollup_hdrs": true}),
    );
    t.publish("r2.a", None, "1");
    t.publish("r2.a", None, "2");
    t.publish("r2.b", None, "3");
    let ack = t.publish("r2.a", Some("NATS/1.0\r\nNats-Rollup: sub\r\n\r\n"), "4");
    assert_eq!(ack["seq"], 4);
    let state = &info(&mut t, "R2")["state"];
    assert_eq!(
        (state["messages"].as_u64(), state["first_seq"].as_u64()),
        (Some(2), Some(3))
    );

    t.publish("r2.c", Some("NATS/1.0\r\nNats-Rollup: ALL\r\n\r\n"), "5");
    let state = &info(&mut t, "R2")["state"];
    assert_eq!(
        (state["messages"].as_u64(), state["first_seq"].as_u64()),
        (Some(1), Some(5))
    );

    let bogus = t.publish("r2.c", Some("NATS/1.0\r\nNats-Rollup: bogus\r\n\r\n"), "6");
    assert_eq!(
        bogus["error"]["description"],
        "rollup value invalid: \"bogus\""
    );
}

#[test]
fn deny_delete_deny_purge_and_sealed_protect_messages() {
    let mut t = TestEngine::new();
    let reply = t.request(
        "STREAM.CREATE.X",
        json!({"name": "X", "allow_rollup_hdrs": true, "deny_purge": true}),
    );
    assert_eq!(
        reply["error"]["description"],
        "roll-ups require the purge permission"
    );

    create_stream(
        &mut t,
        json!({"name": "D", "subjects": ["d"], "deny_delete": true, "deny_purge": true}),
    );
    t.publish("d", None, "1");
    let reply = t.request("STREAM.MSG.DELETE.D", json!({"seq": 1}));
    assert_eq!(error_code(&reply), 10057);
    let reply = t.request("STREAM.PURGE.D", Value::Null);
    assert_eq!(error_code(&reply), 10110);
    let reply = t.request(
        "STREAM.UPDATE.D",
        json!({"name": "D", "subjects": ["d"], "deny_purge": true}),
    );
    assert_eq!(
        reply["error"]["description"],
        "stream configuration update can not cancel deny message deletes"
    );

    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    t.publish("s", None, "1");
    let reply = t.request(
        "STREAM.UPDATE.S",
        json!({"name": "S", "subjects": ["s"], "sealed": true}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(error_code(&t.publish("s", None, "2")), 10109);
    assert_eq!(error_code(&t.request("STREAM.PURGE.S", Value::Null)), 10109);
    let reply = t.request("STREAM.UPDATE.S", json!({"name": "S", "subjects": ["s"]}));
    assert_eq!(error_code(&reply), 10052);
}

#[test]
fn a_sealed_stream_no_longer_expires_messages() {
    let mut t = TestEngine::new();
    let day = 86_400_000_000_000i64;
    create_stream(
        &mut t,
        json!({"name": "S", "max_age": day, "allow_rollup_hdrs": true}),
    );
    let reply = t.request(
        "STREAM.UPDATE.S",
        json!({"name": "S", "max_age": day, "allow_rollup_hdrs": true, "sealed": true}),
    );
    let config = &reply["config"];
    assert_eq!(config["max_age"], 0, "{reply}");
    assert_eq!(config["discard"], "new");
    assert_eq!(config["deny_delete"], true);
    assert_eq!(config["deny_purge"], true);
    assert_eq!(config["allow_rollup_hdrs"], false);
}

#[test]
fn a_stream_starts_at_its_first_sequence_also_after_a_restart() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "first_seq": 1000}));
    t.restart();
    assert_eq!(t.publish("S", None, "a")["seq"], 1000);
    t.restart();
    assert_eq!(info(&mut t, "S")["state"]["first_seq"], 1000);
    assert_eq!(t.publish("S", None, "b")["seq"], 1001);
}

#[test]
fn stream_subjects_have_to_be_valid() {
    let mut t = TestEngine::new();
    for subject in ["", "a..b", "a.>.b", "a b"] {
        let reply = t.request(
            "STREAM.CREATE.S",
            json!({"name": "S", "subjects": [subject]}),
        );
        assert_eq!(error_code(&reply), 10052, "{subject:?}: {reply}");
    }
}

#[test]
fn stream_info_lists_deleted_messages_when_asked() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S"}));
    for i in 1..=6 {
        t.publish("S", None, &i.to_string());
    }
    for seq in [1, 3, 5] {
        t.request("STREAM.MSG.DELETE.S", json!({"seq": seq}));
    }
    assert_eq!(info(&mut t, "S")["state"].get("deleted"), None);
    let details = t.request("STREAM.INFO.S", json!({"deleted_details": true}));
    // The first message is not a gap: the stream now starts at 2.
    assert_eq!(details["state"]["deleted"], json!([3, 5]));
}

#[test]
fn discard_new_refuses_with_the_limit_that_was_hit() {
    let mut t = TestEngine::new();
    let reply = t.request(
        "STREAM.CREATE.P",
        json!({"name": "P", "discard": "new", "discard_new_per_subject": true}),
    );
    assert_eq!(
        reply["error"]["description"],
        "discard new per subject requires max msgs per subject > 0"
    );
    create_stream(
        &mut t,
        json!({"name": "P", "subjects": ["p.>"], "discard": "new",
               "discard_new_per_subject": true, "max_msgs_per_subject": 2}),
    );
    t.publish("p.a", None, "1");
    t.publish("p.a", None, "2");
    let refused = t.publish("p.a", None, "3");
    assert_eq!(
        refused["error"]["description"],
        "maximum messages per subject exceeded"
    );
    assert_eq!(refused["error"]["code"], 503);
    assert_eq!(t.publish("p.b", None, "1")["seq"], 3);

    create_stream(
        &mut t,
        json!({"name": "B", "subjects": ["b"], "discard": "new", "max_bytes": 100}),
    );
    t.publish("b", None, &"x".repeat(60));
    let refused = t.publish("b", None, &"x".repeat(60));
    assert_eq!(refused["error"]["description"], "maximum bytes exceeded");
}

#[test]
fn purge_can_keep_the_newest_or_stop_at_a_sequence() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.>"]}));
    for i in 1..=10 {
        t.publish(
            if i % 2 == 0 { "s.even" } else { "s.odd" },
            None,
            &i.to_string(),
        );
    }
    let reply = t.request("STREAM.PURGE.S", json!({"filter": "s.even", "keep": 2}));
    assert_eq!(reply["purged"], 3);
    let reply = t.request("STREAM.PURGE.S", json!({"filter": "s.odd", "seq": 5}));
    assert_eq!(reply["purged"], 2);
    assert_eq!(info(&mut t, "S")["state"]["messages"], 5);
    let reply = t.request("STREAM.PURGE.S", json!({"keep": 1}));
    assert_eq!(reply["purged"], 4);
    let state = &info(&mut t, "S")["state"];
    assert_eq!(
        (state["messages"].as_u64(), state["first_seq"].as_u64()),
        (Some(1), Some(10))
    );
    let reply = t.request("STREAM.PURGE.S", json!({"keep": 1, "seq": 3}));
    assert_eq!(error_code(&reply), 10003);
}

#[test]
fn lowering_max_msgs_per_subject_trims_what_is_stored() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s.>"]}));
    for _ in 0..5 {
        t.publish("s.a", None, "x");
        t.publish("s.b", None, "y");
    }
    let reply = t.request(
        "STREAM.UPDATE.S",
        json!({"name": "S", "subjects": ["s.>"], "max_msgs_per_subject": 2}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(info(&mut t, "S")["state"]["messages"], 4);
    t.publish("s.a", None, "z");
    assert_eq!(info(&mut t, "S")["state"]["messages"], 4);
}

#[test]
fn expected_last_msg_id_is_checked() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    t.publish("s", Some("NATS/1.0\r\nNats-Msg-Id: a\r\n\r\n"), "1");
    let ok = t.publish(
        "s",
        Some("NATS/1.0\r\nNats-Expected-Last-Msg-Id: a\r\nNats-Msg-Id: b\r\n\r\n"),
        "2",
    );
    assert_eq!(ok["seq"], 2);
    let refused = t.publish(
        "s",
        Some("NATS/1.0\r\nNats-Expected-Last-Msg-Id: a\r\n\r\n"),
        "3",
    );
    assert_eq!(refused["error"]["description"], "wrong last msg ID: b");
}

#[test]
fn unsupported_stream_settings_are_refused() {
    let mut t = TestEngine::new();
    for setting in [
        json!({"allow_msg_ttl": true}),
        json!({"republish": {"src": ">", "dest": "x.>"}}),
    ] {
        let mut config = json!({"name": "S"});
        config
            .as_object_mut()
            .unwrap()
            .extend(setting.as_object().unwrap().clone());
        let reply = t.request("STREAM.CREATE.S", config);
        assert_eq!(error_code(&reply), 10052, "{reply}");
    }
    // Atomic batches are only turned off: clients that set it for any server
    // version still get their stream, and see that it is off.
    let info = create_stream(&mut t, json!({"name": "B", "allow_atomic": true}));
    assert_eq!(info["config"].get("allow_atomic"), None);
    let reply = t.publish("B", Some("NATS/1.0\r\nNats-Batch-Id: 1\r\n\r\n"), "x");
    assert_eq!(error_code(&reply), 10174, "{reply}");
    // Settings turned off are fine.
    create_stream(
        &mut t,
        json!({"name": "S", "allow_msg_ttl": false, "republish": null}),
    );
}

#[test]
fn interest_streams_keep_messages_until_every_interested_consumer_acks() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "I", "subjects": ["i.>"], "retention": "interest"}),
    );
    // Nobody is interested yet: the sequence is used, the message dropped.
    assert_eq!(t.publish("i.a", None, "0")["seq"], 1);
    let state = &info(&mut t, "I")["state"];
    assert_eq!(
        (state["messages"].as_u64(), state["last_seq"].as_u64()),
        (Some(0), Some(1))
    );

    create_consumer(
        &mut t,
        "I",
        json!({"durable_name": "a", "ack_policy": "explicit", "filter_subject": "i.a"}),
    );
    create_consumer(
        &mut t,
        "I",
        json!({"durable_name": "all", "ack_policy": "explicit"}),
    );
    t.publish("i.a", None, "1");
    t.publish("i.b", None, "2");
    assert_eq!(info(&mut t, "I")["state"]["messages"], 2);

    let got = t.fetch("I", "all", 2);
    for (_, ack) in &got {
        t.send(ack, None, None, "+ACK");
    }
    // i.b had only "all" interested; i.a still waits for "a".
    assert_eq!(info(&mut t, "I")["state"]["messages"], 1);
    let got = t.fetch("I", "a", 1);
    t.send(&got[0].1, None, None, "+ACK");
    assert_eq!(info(&mut t, "I")["state"]["messages"], 0);

    // Deleting a consumer gives up its interest.
    t.publish("i.a", None, "3");
    let reply = t.request("CONSUMER.DELETE.I.all", Value::Null);
    assert_eq!(reply["success"], true);
    assert_eq!(info(&mut t, "I")["state"]["messages"], 1);
    let reply = t.request("CONSUMER.DELETE.I.a", Value::Null);
    assert_eq!(reply["success"], true);
    assert_eq!(info(&mut t, "I")["state"]["messages"], 0);
}

#[test]
fn work_queue_consumers_must_ack_explicitly_and_not_overlap() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "W", "subjects": ["w.>"], "retention": "workqueue"}),
    );
    let codes: Vec<u64> = [
        json!({"durable_name": "c", "ack_policy": "none"}),
        json!({"durable_name": "c", "ack_policy": "all"}),
        json!({"durable_name": "c", "ack_policy": "explicit", "deliver_policy": "new"}),
    ]
    .into_iter()
    .map(|config| error_code(&create_consumer(&mut t, "W", config)))
    .collect();
    assert_eq!(codes, vec![10084, 10098, 10101]);

    let ok = create_consumer(
        &mut t,
        "W",
        json!({"durable_name": "a", "ack_policy": "explicit", "filter_subject": "w.a"}),
    );
    assert!(ok.get("error").is_none(), "{ok}");
    let overlap = create_consumer(
        &mut t,
        "W",
        json!({"durable_name": "b", "ack_policy": "explicit", "filter_subject": "w.*"}),
    );
    assert_eq!(error_code(&overlap), 10100);
    let unfiltered = create_consumer(
        &mut t,
        "W",
        json!({"durable_name": "b", "ack_policy": "explicit"}),
    );
    assert_eq!(error_code(&unfiltered), 10099);
    // Updating a consumer does not conflict with itself.
    let again = create_consumer(
        &mut t,
        "W",
        json!({"durable_name": "a", "ack_policy": "explicit", "filter_subject": "w.a"}),
    );
    assert!(again.get("error").is_none(), "{again}");

    let reply = t.request(
        "STREAM.UPDATE.W",
        json!({"name": "W", "subjects": ["w.>"], "retention": "limits"}),
    );
    assert_eq!(error_code(&reply), 10052);
}

/// Sends a pull request and returns the status lines and payloads it got
pub(super) fn pull(
    t: &mut TestEngine,
    stream: &str,
    consumer: &str,
    request: Value,
) -> Vec<String> {
    t.take();
    t.send(
        &format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.{consumer}"),
        Some("inbox"),
        None,
        &request.to_string(),
    );
    replies_to(&t.take(), "inbox")
}

pub(super) fn replies_to(sent: &[(String, Message)], to: &str) -> Vec<String> {
    sent.iter()
        .filter(|(subject, _)| subject == to)
        .map(|(_, m)| match &m.headers {
            Some(h) if m.payload.is_empty() => {
                let h = String::from_utf8_lossy(h);
                h.lines().next().unwrap_or_default().to_string()
            }
            _ => String::from_utf8_lossy(&m.payload).into_owned(),
        })
        .collect()
}

#[test]
fn pull_requests_beyond_the_consumer_limits_get_409() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    for i in 1..=3 {
        t.publish("s", None, &i.to_string());
    }
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "c", "ack_policy": "explicit", "max_batch": 2,
               "max_expires": 5_000_000_000_i64, "max_bytes": 1000, "max_waiting": 1}),
    );
    assert_eq!(
        pull(&mut t, "S", "c", json!({"batch": 3})),
        vec!["NATS/1.0 409 Exceeded MaxRequestBatch of 2"]
    );
    assert_eq!(
        pull(
            &mut t,
            "S",
            "c",
            json!({"batch": 1, "expires": 9_000_000_000_i64})
        ),
        vec!["NATS/1.0 409 Exceeded MaxRequestExpires of 5s"]
    );
    assert_eq!(
        pull(&mut t, "S", "c", json!({"batch": 1, "max_bytes": 5000})),
        vec!["NATS/1.0 409 Exceeded MaxRequestMaxBytes of 1000"]
    );

    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "d", "ack_policy": "explicit"}),
    );
    // A message larger than what is left of max_bytes ends the request.
    let got = pull(&mut t, "S", "d", json!({"batch": 5, "max_bytes": 100}));
    assert_eq!(
        got,
        vec!["1", "2", "NATS/1.0 409 Message Size Exceeds MaxBytes"]
    );

    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "p", "ack_policy": "explicit", "deliver_subject": "out"}),
    );
    assert_eq!(
        pull(&mut t, "S", "p", json!({"batch": 1})),
        vec!["NATS/1.0 409 Consumer is push based"]
    );
}

#[test]
fn pull_consumer_limits_and_push_settings_are_validated() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    let codes: Vec<u64> = [
        json!({"durable_name": "a", "idle_heartbeat": 1_000_000_000}),
        json!({"durable_name": "a", "deliver_subject": "x", "flow_control": true}),
        json!({"durable_name": "a", "deliver_subject": "x", "max_waiting": 10}),
    ]
    .into_iter()
    .map(|config| error_code(&create_consumer(&mut t, "S", config)))
    .collect();
    assert_eq!(codes, vec![10088, 10108, 10080]);
    let created = create_consumer(&mut t, "S", json!({"durable_name": "a"}));
    assert_eq!(created["config"]["max_waiting"], 512);
}

#[test]
fn waiting_requests_beyond_max_waiting_are_refused_and_end_when_the_consumer_goes() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "c", "ack_policy": "explicit", "max_waiting": 1}),
    );
    assert!(pull(
        &mut t,
        "S",
        "c",
        json!({"batch": 1, "expires": 60_000_000_000_i64})
    )
    .is_empty());
    assert_eq!(
        pull(
            &mut t,
            "S",
            "c",
            json!({"batch": 1, "expires": 60_000_000_000_i64})
        ),
        vec!["NATS/1.0 409 Exceeded MaxWaiting"]
    );
    t.take();
    t.send("$JS.API.CONSUMER.DELETE.S.c", Some("reply"), None, "");
    // The request queued by the first pull ends.
    assert_eq!(
        replies_to(&t.take(), "inbox"),
        vec!["NATS/1.0 409 Consumer Deleted"]
    );
}

#[test]
fn a_paused_consumer_delivers_nothing_until_resumed() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    t.publish("s", None, "1");
    let created = create_consumer(
        &mut t,
        "S",
        json!({"durable_name": "c", "ack_policy": "explicit", "pause_until": "2099-01-01T00:00:00Z"}),
    );
    assert_eq!(created["paused"], true);
    assert!(created["pause_remaining"].as_i64().unwrap() > 0);
    assert!(pull(
        &mut t,
        "S",
        "c",
        json!({"batch": 1, "expires": 60_000_000_000_i64})
    )
    .is_empty());

    t.send("$JS.API.CONSUMER.PAUSE.S.c", Some("reply"), None, "{}");
    let sent = t.take();
    let (_, reply) = sent.iter().find(|(to, _)| to == "reply").unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&reply.payload).unwrap(),
        json!({"type": "io.nats.jetstream.api.v1.consumer_pause_response",
               "paused": false, "pause_until": "0001-01-01T00:00:00Z"})
    );
    // Resuming delivers to the request that was waiting.
    assert!(
        sent.iter()
            .any(|(to, m)| to == "inbox" && &m.payload[..] == b"1"),
        "{sent:?}"
    );

    let reply = t.request(
        "CONSUMER.PAUSE.S.c",
        json!({"pause_until": "2099-01-01T00:00:00Z"}),
    );
    assert_eq!(reply["paused"], true);
    let info = t.request("CONSUMER.INFO.S.c", Value::Null);
    assert_eq!(info["paused"], true);
    assert_eq!(info["config"]["pause_until"], "2099-01-01T00:00:00Z");
    // Pausing survives a restart.
    t.restart();
    let info = t.request("CONSUMER.INFO.S.c", Value::Null);
    assert_eq!(info["paused"], true);
    let missing = t.request("CONSUMER.PAUSE.S.nope", json!({}));
    assert_eq!(error_code(&missing), 10014);
}

#[test]
fn flow_control_stalls_a_push_consumer_until_the_subscriber_answers() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "subjects": ["s"]}));
    let big = "x".repeat(100_000);
    for _ in 0..30 {
        t.publish("s", None, &big);
    }
    t.router.interest.lock().unwrap().insert("out".into());
    t.take();
    t.send(
        "$JS.API.CONSUMER.CREATE.S.c",
        Some("reply"),
        None,
        &json!({"stream_name": "S", "config": {"durable_name": "c", "deliver_subject": "out",
                "flow_control": true, "idle_heartbeat": 1_000_000_000}})
        .to_string(),
    );
    let sent = t.take();
    let to_out: Vec<&Message> = sent
        .iter()
        .filter(|(to, _)| to == "out")
        .map(|(_, m)| m)
        .collect();
    let data = to_out.iter().filter(|m| !m.payload.is_empty()).count();
    let fc: Vec<&&Message> = to_out
        .iter()
        .filter(|m| {
            m.headers
                .as_deref()
                .is_some_and(|h| h.starts_with(b"NATS/1.0 100 FlowControl Request"))
        })
        .collect();
    assert_eq!(fc.len(), 1);
    assert!((15..30).contains(&data), "{data} messages before stalling");
    let reply = String::from_utf8(fc[0].reply.clone().unwrap().to_vec()).unwrap();
    assert!(reply.starts_with("$JS.FC.S.c."), "{reply}");

    // The answer lets the rest through.
    t.send(&reply, None, None, "");
    let rest = t
        .take()
        .into_iter()
        .filter(|(to, m)| to == "out" && !m.payload.is_empty())
        .count();
    assert_eq!(data + rest, 30);
}

fn get_msg(t: &mut TestEngine, stream: &str, seq: u64) -> Value {
    t.request(&format!("STREAM.MSG.GET.{stream}"), json!({"seq": seq}))
}

fn source_header_of(msg: &Value) -> String {
    let hdrs = BASE64_STANDARD
        .decode(msg["message"]["hdrs"].as_str().unwrap_or_default())
        .unwrap();
    let hdrs = String::from_utf8(hdrs).unwrap();
    hdrs.lines()
        .find_map(|l| l.strip_prefix("Nats-Stream-Source: "))
        .unwrap_or_default()
        .to_string()
}

#[test]
fn a_mirror_keeps_the_sequences_and_times_of_its_origin() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "O", "subjects": ["o.*"]}));
    for s in ["a", "b", "a", "b"] {
        t.publish(&format!("o.{s}"), None, s);
    }
    let created = create_stream(
        &mut t,
        json!({"name": "M", "mirror": {"name": "O", "filter_subject": "o.b"}}),
    );
    assert_eq!(created["config"].get("subjects"), None);
    assert_eq!(created["mirror"]["name"], "O");
    t.publish("o.b", None, "b");

    let state = info(&mut t, "M")["state"].clone();
    assert_eq!(
        (
            state["messages"].clone(),
            state["first_seq"].clone(),
            state["last_seq"].clone()
        ),
        (json!(3), json!(2), json!(5))
    );
    assert_eq!(state["num_deleted"], 1);
    let origin = get_msg(&mut t, "O", 4);
    let mirrored = get_msg(&mut t, "M", 4);
    assert_eq!(mirrored["message"]["time"], origin["message"]["time"]);
    assert_eq!(mirrored["message"].get("hdrs"), None);
    assert_eq!(info(&mut t, "M")["mirror"]["lag"], 0);

    // Publishing to a mirror's subjects is not possible: it has none, and
    // its mirror settings can not change.
    let update = t.request(
        "STREAM.UPDATE.M",
        json!({"name": "M", "mirror": {"name": "O"}}),
    );
    assert_eq!(error_code(&update), 10055);
    // After a restart the mirror goes on where it was.
    t.restart();
    t.publish("o.b", None, "b");
    assert_eq!(info(&mut t, "M")["state"]["messages"], 4);
}

#[test]
fn sources_add_messages_with_the_source_header_and_transforms() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "O", "subjects": ["o.*"]}));
    create_stream(&mut t, json!({"name": "P", "subjects": ["p"]}));
    t.publish("o.a", None, "1");
    t.publish("p", Some("NATS/1.0\r\nNats-Msg-Id: x\r\n\r\n"), "2");
    let created = create_stream(
        &mut t,
        json!({"name": "S", "sources": [
            {"name": "O", "subject_transforms": [{"src": "o.*", "dest": "t.{{wildcard(1)}}"}]},
            {"name": "P"},
        ]}),
    );
    assert_eq!(created["config"].get("subjects"), None);
    let first = get_msg(&mut t, "S", 1);
    assert_eq!(first["message"]["subject"], "t.a");
    let header = source_header_of(&first);
    assert!(
        header.starts_with("O 1 o.* t.{{wildcard(1)}} o.a "),
        "{header}"
    );
    let second = get_msg(&mut t, "S", 2);
    assert!(source_header_of(&second).starts_with("P 1 > > p "));

    // A message id seen before is not stored twice.
    t.publish("p", Some("NATS/1.0\r\nNats-Msg-Id: x\r\n\r\n"), "2");
    t.publish("o.b", None, "3");
    let sources = info(&mut t, "S")["sources"].clone();
    assert_eq!(sources[0]["seq"], 2);
    assert_eq!(sources[1]["seq"], 1);
    assert_eq!(info(&mut t, "S")["state"]["messages"], 3);

    // Restarting does not take anything twice, even after a purge.
    t.request("STREAM.PURGE.S", Value::Null);
    t.restart();
    t.publish("o.c", None, "4");
    assert_eq!(info(&mut t, "S")["state"]["messages"], 1);
}

#[test]
fn a_missing_origin_is_reported_and_picked_up_once_created() {
    let mut t = TestEngine::new();
    create_stream(&mut t, json!({"name": "S", "sources": [{"name": "O"}]}));
    let error = info(&mut t, "S")["sources"][0]["error"].clone();
    assert_eq!(error["err_code"], 10059);
    create_stream(&mut t, json!({"name": "O", "subjects": ["o"]}));
    t.publish("o", None, "1");
    let source = info(&mut t, "S")["sources"][0].clone();
    assert_eq!(source.get("error"), None);
    assert_eq!(info(&mut t, "S")["state"]["messages"], 1);
}

#[test]
fn cycles_and_mirrors_with_sources_are_refused() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "A", "subjects": ["a"], "sources": [{"name": "B"}]}),
    );
    let codes: Vec<u64> = [
        json!({"name": "B", "subjects": ["b"], "sources": [{"name": "A"}]}),
        json!({"name": "C", "subjects": ["c"], "sources": [{"name": "C"}]}),
        json!({"name": "D", "mirror": {"name": "A"}, "sources": [{"name": "A"}]}),
        json!({"name": "E", "subjects": ["e"], "mirror": {"name": "A"}}),
        json!({"name": "F", "sources": [{"name": "A"}, {"name": "A"}]}),
    ]
    .into_iter()
    .map(|config| {
        let name = config["name"].as_str().unwrap().to_string();
        error_code(&t.request(&format!("STREAM.CREATE.{name}"), config))
    })
    .collect();
    assert_eq!(codes, vec![10052, 10052, 10031, 10034, 10140]);
}

/// Sends a direct get and sums up the replies: `<seq> <subject>` per
/// message, with `p=<pending>` in a batch, and the status line at the end
fn direct(t: &mut TestEngine, stream: &str, body: &str) -> Vec<String> {
    t.take();
    t.send(
        &format!("$JS.API.DIRECT.GET.{stream}"),
        Some("r"),
        None,
        body,
    );
    t.take()
        .into_iter()
        .filter(|(to, _)| to == "r")
        .map(|(_, m)| {
            let h = m.headers.unwrap_or_default();
            let text = String::from_utf8_lossy(&h);
            if let Some(status) = text
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("NATS/1.0 "))
            {
                let mut line = status.to_string();
                for key in [
                    "Nats-Num-Pending",
                    "Nats-Last-Sequence",
                    "Nats-UpTo-Sequence",
                ] {
                    if let Some(v) = api::header(&h, key) {
                        line.push_str(&format!(" {key}={v}"));
                    }
                }
                return line;
            }
            let mut line = format!(
                "{} {}",
                api::header(&h, "Nats-Sequence").unwrap_or("-"),
                api::header(&h, "Nats-Subject").unwrap_or("-"),
            );
            if let Some(p) = api::header(&h, "Nats-Num-Pending") {
                line.push_str(&format!(" p={p}"));
            }
            line
        })
        .collect()
}

#[test]
fn direct_get_by_start_time_answers_one_message_unless_batched() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "D", "subjects": ["d.*"], "allow_direct": true}),
    );
    for s in ["a", "b", "c"] {
        t.publish(&format!("d.{s}"), None, s);
    }
    let epoch = r#""start_time":"1970-01-01T00:00:00Z""#;
    assert_eq!(direct(&mut t, "D", &format!("{{{epoch}}}")), vec!["1 d.a"]);
    assert_eq!(
        direct(&mut t, "D", &format!("{{{epoch},\"batch\":2}}")),
        vec![
            "1 d.a p=2",
            "2 d.b p=1",
            "204 EOB Nats-Num-Pending=1 Nats-Last-Sequence=2"
        ]
    );
    assert_eq!(
        direct(&mut t, "D", &format!("{{{epoch},\"seq\":3}}")),
        vec!["408 Bad Request"]
    );
    assert_eq!(
        direct(&mut t, "D", r#"{"start_time":"2200-01-01T00:00:00Z"}"#),
        vec!["404 Message Not Found"]
    );
    assert_eq!(
        direct(&mut t, "D", r#"{"start_time":"yesterday"}"#),
        vec!["408 Malformed Request"]
    );
    // STREAM.MSG.GET takes a start time too, and no batch.
    let reply = t.request(
        "STREAM.MSG.GET.D",
        json!({"start_time": "1970-01-01T00:00:00Z"}),
    );
    assert_eq!(reply["message"]["seq"], 1, "{reply}");
    let reply = t.request("STREAM.MSG.GET.D", json!({"seq": 1, "batch": 2}));
    assert_eq!(reply["error"]["err_code"], 10003, "{reply}");
}

#[test]
fn direct_get_batches_stop_at_max_bytes() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "D", "subjects": ["d.*"], "allow_direct": true}),
    );
    for s in ["a", "b", "c", "d", "e"] {
        t.publish(&format!("d.{s}"), None, "0123456789");
    }
    assert_eq!(
        direct(&mut t, "D", r#"{"seq":1,"batch":5,"max_bytes":1}"#),
        vec![
            "1 d.a p=4",
            "204 EOB Nats-Num-Pending=4 Nats-Last-Sequence=1"
        ]
    );
    // 13 bytes a message: the third reaches 39.
    assert_eq!(
        direct(&mut t, "D", r#"{"seq":1,"batch":5,"max_bytes":30}"#).len(),
        4
    );
    assert_eq!(
        direct(&mut t, "D", r#"{"multi_last":["d.*"],"max_bytes":1}"#),
        vec![
            "1 d.a p=4",
            "204 EOB Nats-Num-Pending=4 Nats-Last-Sequence=1 Nats-UpTo-Sequence=5"
        ]
    );
}

#[test]
fn direct_get_multi_last_is_limited_to_1024_subjects() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "D", "subjects": ["d.>"], "allow_direct": true}),
    );
    for i in 0..1025 {
        // No reply subject: no ack to sync for
        t.send(&format!("d.k{i}"), None, None, "v");
    }
    assert_eq!(
        direct(&mut t, "D", r#"{"multi_last":["d.>"]}"#),
        vec!["413 Too Many Results"]
    );
    let got = direct(&mut t, "D", r#"{"multi_last":["d.k1", "d.k1000"]}"#);
    assert_eq!(
        got,
        vec![
            "2 d.k1 p=1",
            "1001 d.k1000 p=0",
            "204 EOB Nats-Num-Pending=0 Nats-Last-Sequence=1001 Nats-UpTo-Sequence=1025"
        ]
    );
    assert_eq!(
        direct(&mut t, "D", r#"{"multi_last":["e.>"]}"#),
        vec!["404 No Results"]
    );
    assert_eq!(
        direct(
            &mut t,
            "D",
            r#"{"multi_last":["d.k1"],"up_to_time":"1970-01-01T00:00:00Z"}"#
        ),
        vec!["404 No Results"]
    );
    assert_eq!(
        direct(
            &mut t,
            "D",
            r#"{"multi_last":["d.k1"],"next_by_subj":"d.k1"}"#
        ),
        vec!["408 Bad Request"]
    );
}

#[test]
fn direct_get_without_headers_sends_the_payload_alone() {
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "D", "subjects": ["d.*"], "allow_direct": true}),
    );
    t.publish("d.a", Some("NATS/1.0\r\nX: 1\r\n\r\n"), "v");
    t.take();
    t.send(
        "$JS.API.DIRECT.GET.D",
        Some("r"),
        None,
        r#"{"seq":1,"no_hdr":true}"#,
    );
    let (_, msg) = t.take().pop().unwrap();
    assert_eq!((msg.headers, msg.payload), (None, Bytes::from("v")));
}

#[test]
fn source_positions_are_saved_only_once_their_messages_are_synced() {
    let dir = tempfile::tempdir().unwrap();
    let config = JetStreamConfig {
        runtime_dir: None,
        store_dir: Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap(),
        sync_interval: Some(Duration::from_secs(3600)),
    };
    let router = Arc::new(RecordingRouter::default());
    let mut engine = Engine::open(config.clone(), router, Arc::default()).unwrap();
    let request = |engine: &mut Engine, subject: &str, body: Value| {
        engine.handle(Message {
            subject: Bytes::from(subject.to_string()),
            reply: Some(Bytes::from_static(b"r")),
            headers: None,
            payload: Bytes::from(body.to_string()),
        });
        engine.commit();
    };
    request(
        &mut engine,
        "$JS.API.STREAM.CREATE.O",
        json!({"name": "O", "subjects": ["o"]}),
    );
    request(
        &mut engine,
        "$JS.API.STREAM.CREATE.S",
        json!({"name": "S", "sources": [{"name": "O"}]}),
    );
    request(&mut engine, "o", json!(1));
    request(&mut engine, "o", json!(2));
    let saved = dir.path().join("jetstream/S/sources.json");
    let position = || -> u64 {
        let Ok(data) = std::fs::read(&saved) else {
            return 0;
        };
        let json: Value = serde_json::from_slice(&data).unwrap();
        json.as_object()
            .and_then(|o| o.values().next())
            .map_or(0, |s| s["seq"].as_u64().unwrap())
    };
    assert_eq!(engine.streams["S"].store.state().msgs, 2);

    // Not synced yet: the saved position stays behind the sourced messages.
    engine.tick();
    assert_eq!(position(), 0);

    engine.sync_in_background();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while position() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        engine.tick();
    }
    assert_eq!(position(), 2);
}

#[test]
fn subjects_of_messages_removed_by_limits_are_forgotten() {
    // Every message on a subject of its own (a command id in the topic), in a
    // stream that keeps only the last 10
    let mut t = TestEngine::new();
    create_stream(
        &mut t,
        json!({"name": "S", "subjects": ["cmd.>"], "max_msgs": 10}),
    );
    for i in 0..1_500 {
        t.publish(&format!("cmd.{i}"), None, "x");
    }
    assert_eq!(info(&mut t, "S")["state"]["num_subjects"], 10);
    let tracked = t.engine.streams["S"].tracked_subjects();
    assert!(tracked < 1_100, "{tracked} subjects kept in memory");
}
