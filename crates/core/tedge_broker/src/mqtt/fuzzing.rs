//! Fuzzing entry points into the MQTT codec, topic mapping, saved state and
//! connection handling; see [crate::fuzzing]

use super::codec;
use super::codec::Packet;
use super::snapshot::Snapshot;
use super::topic;
use super::Mqtt;
use super::Persistence;
use crate::connections::Io;
use crate::protocol::is_valid_publish_subject;
use crate::protocol::is_valid_subscribe_subject;
use crate::security::Authenticator;
use crate::server::Broker;
use bytes::BytesMut;
use camino::Utf8Path;
use std::sync::Arc;
use std::time::Duration;

/// Decodes packets from `data`, delivered in reads of a size taken from its
/// first byte, whose top bit selects MQTT 5 rather than MQTT 3.1.1
pub fn packets(data: &[u8]) {
    let Some((&first, data)) = data.split_first() else {
        return;
    };
    let max_size =
        [64, 4096, 1 << 20, crate::config::MQTT_MAX_PAYLOAD + 65_552][usize::from(first & 3)];
    let read_size = usize::from((first >> 2) & 0x1f) + 1;
    let level = if first & 0x80 == 0 { 4 } else { 5 };
    let mut buf = BytesMut::new();
    for read in data.chunks(read_size) {
        buf.extend_from_slice(read);
        loop {
            let before = buf.len();
            match codec::decode(&mut buf, max_size, level) {
                Ok(Some(packet)) => {
                    assert!(buf.len() < before, "a packet was decoded from nothing");
                    check_packet(packet, level);
                }
                Ok(None) => {
                    assert_eq!(buf.len(), before, "an incomplete packet was consumed");
                    break;
                }
                // The connection is closed.
                Err(_) => return,
            }
        }
    }
}

fn check_packet(packet: Packet, level: u8) {
    match packet {
        Packet::Publish(publish) => {
            // What the broker sends on is what it got. MQTT 5 has a
            // property length, also when there are no properties.
            let no_props = codec::Properties::default();
            let props = match (&publish.props, level) {
                (Some(props), _) => Some(&**props),
                (None, 5) => Some(&no_props),
                (None, _) => None,
            };
            let mut out = BytesMut::new();
            codec::encode_publish(
                &mut out,
                &publish.topic,
                &publish.payload,
                publish.qos,
                publish.retain,
                publish.dup,
                publish.pid,
                props,
            );
            let again = codec::decode(&mut out, usize::MAX, level);
            assert_eq!(again, Ok(Some(Packet::Publish(publish.clone()))));
            assert!(out.is_empty());
            // Empty when the client sent a topic alias instead
            if !publish.topic.is_empty() {
                topic_name(&publish.topic);
            }
        }
        Packet::Subscribe(subscribe) => {
            for filter in subscribe.filters {
                topic_filter(&filter.filter);
            }
        }
        Packet::Unsubscribe { filters, .. } => {
            for filter in filters {
                topic_filter(&filter);
            }
        }
        Packet::Connect(connect) => {
            if let Some(will) = connect.will {
                topic_name(&will.topic);
            }
        }
        _ => {}
    }
}

/// Maps `data` as a topic name and as a topic filter
pub fn topics(data: &[u8]) {
    topic_name(data);
    topic_filter(data);
}

fn topic_name(data: &[u8]) {
    if let Ok(subject) = topic::topic_to_subject(data) {
        assert!(
            is_valid_publish_subject(&subject),
            "{data:?} maps to the invalid subject {subject:?}"
        );
        assert!(
            !subject
                .split(|b| *b == b'.')
                .any(|t| t == b"*" || t == b">"),
            "{data:?} maps to a subject with wildcards {subject:?}"
        );
        assert_eq!(
            topic::subject_to_topic(&subject),
            data,
            "the topic does not survive the round trip through {subject:?}"
        );
    }
}

fn topic_filter(data: &[u8]) {
    if let Ok(subjects) = topic::filter_to_subjects(data) {
        assert!(!subjects.is_empty() && subjects.len() <= 2);
        for subject in subjects {
            assert!(
                is_valid_subscribe_subject(&subject),
                "{data:?} maps to the invalid filter {subject:?}"
            );
        }
    }
}

/// Decodes `data` as the saved MQTT state, both as it is and with a valid checksum
pub fn state_file(data: &[u8]) {
    let _ = Snapshot::decode(data);
    let mut sealed = data.to_vec();
    sealed.extend_from_slice(&crc32fast::hash(data).to_be_bytes());
    if let Ok(snapshot) = Snapshot::decode(&sealed) {
        let again = Snapshot::decode(&snapshot.encode()).expect("an encoded snapshot decodes");
        assert_eq!(again, snapshot);
    }
}

/// MQTT for a broker, with its state in `dir` if given
pub(crate) fn start(broker: Arc<Broker>, dir: Option<&Utf8Path>, auth: Authenticator) -> Arc<Mqtt> {
    let persistence = dir.map(|dir| Persistence {
        dir: dir.to_owned(),
        recent: Some(dir.join("recent")),
        sync_always: false,
    });
    Mqtt::new(broker, persistence, Duration::from_secs(1), None, auth)
}

/// Serves one MQTT client over `stream`
pub(crate) async fn serve(mqtt: Arc<Mqtt>, mut stream: impl Io) {
    let security = mqtt.security.clone();
    let _ = mqtt
        .serve_connection(
            &mut stream,
            None,
            vec!["CN=fuzz".to_string()],
            &security.auth,
        )
        .await;
}
