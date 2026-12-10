//! A record of the MQTT messages the broker receives, for tests and debugging
//!
//! Each PUBLISH a client sends is written as one JSON line to
//! `<dir>/mqtt-messages-YYYYMMDD.log`, in the format of mosquitto's message
//! logger plugin (<https://github.com/thin-edge/mosquitto-log>), so that its
//! `mqtt-log` command, and tests built on it, work with tedge-broker as they do
//! with mosquitto. Only `publish_in` records are written.
//!
//! Records are written by a thread of their own, so a slow disk does not hold
//! up the publishers; a record is flushed once no other is waiting.

use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use bytes::Bytes;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use std::fmt::Write as _;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufWriter;
use std::io::Write;
use std::sync::mpsc;
use time::macros::format_description;
use time::OffsetDateTime;
use tracing::warn;

/// A message received from a client
#[derive(Debug, Clone)]
pub(crate) struct Record {
    pub at: OffsetDateTime,
    pub client_id: String,
    pub topic: Bytes,
    pub qos: u8,
    pub retain: bool,
    pub payload: Bytes,
}

/// Writes [Record]s to the log files of a directory
pub(crate) struct MessageLog {
    tx: mpsc::Sender<Record>,
}

impl MessageLog {
    /// Starts writing to `dir`, which is created if needed
    pub fn start(dir: Utf8PathBuf) -> std::io::Result<MessageLog> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("tedge-broker-message-log".into())
            .spawn(move || Writer::new(dir).run(rx))?;
        Ok(MessageLog { tx })
    }

    /// Records a message; never blocks
    pub fn record(&self, record: Record) {
        let _ = self.tx.send(record);
    }
}

struct Writer {
    dir: Utf8PathBuf,
    /// The file of the day being written, and its date
    file: Option<(String, BufWriter<File>)>,
    /// Whether a write failed, so the next failure is not reported again
    failing: bool,
}

impl Writer {
    fn new(dir: Utf8PathBuf) -> Writer {
        Writer {
            dir,
            file: None,
            failing: false,
        }
    }

    fn run(mut self, rx: mpsc::Receiver<Record>) {
        while let Ok(record) = rx.recv() {
            self.write(&record);
            while let Ok(record) = rx.try_recv() {
                self.write(&record);
            }
            self.flush();
        }
        self.flush();
    }

    fn write(&mut self, record: &Record) {
        let line = format_record(record);
        let date = file_date(record.at);
        let result = self
            .file_for(&date)
            .and_then(|file| file.write_all(line.as_bytes()));
        self.report(result);
    }

    fn flush(&mut self) {
        if let Some((_, file)) = self.file.as_mut() {
            let result = file.flush();
            self.report(result);
        }
    }

    fn report(&mut self, result: std::io::Result<()>) {
        match result {
            Ok(()) => self.failing = false,
            Err(err) if !self.failing => {
                warn!("Cannot write the MQTT message log in {}: {err}", self.dir);
                self.failing = true;
                // Opened again for the next record
                self.file = None;
            }
            Err(_) => self.file = None,
        }
    }

    fn file_for(&mut self, date: &str) -> std::io::Result<&mut BufWriter<File>> {
        if self.file.as_ref().is_none_or(|(open, _)| open != date) {
            self.flush();
            self.file = None;
            let file = open_log(&self.dir, date)?;
            self.file = Some((date.to_string(), BufWriter::new(file)));
        }
        Ok(&mut self.file.as_mut().expect("opened above").1)
    }
}

fn open_log(dir: &Utf8Path, date: &str) -> std::io::Result<File> {
    std::fs::create_dir_all(dir)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("mqtt-messages-{date}.log")))
}

/// The date in the name of the file a record goes to
fn file_date(at: OffsetDateTime) -> String {
    at.format(format_description!("[year][month][day]"))
        .expect("a date can be formatted")
}

/// One line of the log, as mosquitto's message logger plugin writes it
pub(crate) fn format_record(record: &Record) -> String {
    let mut line = String::with_capacity(256 + record.payload.len() * 2);
    let at = record.at;
    let iso = at
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]"
        ))
        .expect("a date can be formatted");
    let _ = write!(
        line,
        "{{\"timestamp\":\"{iso}{}\",\"timestamp_unix\":{}.{:09},\"type\":\"publish_in\"",
        utc_offset(at),
        at.unix_timestamp(),
        at.nanosecond()
    );
    let _ = write!(line, ",\"client_id\":{}", json_string(&record.client_id));
    let topic = String::from_utf8_lossy(&record.topic);
    let _ = write!(line, ",\"topic\":{}", json_string(&topic));
    let _ = write!(
        line,
        ",\"qos\":{},\"retain\":{}",
        record.qos,
        u8::from(record.retain)
    );
    write_payload(&mut line, &record.payload);
    line.push_str("}\n");
    line
}

/// The UTC offset as the plugin writes it, such as `+0000`
fn utc_offset(at: OffsetDateTime) -> String {
    let (hours, minutes, _) = at.offset().as_hms();
    let sign = if hours < 0 || minutes < 0 { '-' } else { '+' };
    format!("{sign}{:02}{:02}", hours.abs(), minutes.abs())
}

/// The payload fields: always its length, encoding and base64; its text when
/// it is text; and the payload itself when it is a JSON object or array
fn write_payload(line: &mut String, payload: &[u8]) {
    let text = if looks_binary(payload) {
        None
    } else {
        std::str::from_utf8(payload).ok()
    };
    let json = text.and_then(|text| {
        serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .filter(|value| value.is_object() || value.is_array())
    });
    let encoding = match (text, &json) {
        (_, Some(_)) => "json",
        (Some(_), None) => "text",
        (None, None) => "binary",
    };
    let _ = write!(
        line,
        ",\"payload_len\":{},\"payload_encoding\":\"{encoding}\"",
        payload.len()
    );
    if let Some(text) = text {
        let _ = write!(line, ",\"payload\":{}", json_string(text));
    }
    if let Some(json) = json {
        let _ = write!(line, ",\"payload_json\":{json}");
    }
    let _ = write!(
        line,
        ",\"payload_base64\":\"{}\"",
        BASE64_STANDARD.encode(payload)
    );
}

/// As the plugin decides: more than a tenth of the first 1024 bytes are NUL,
/// or more than a tenth are other control characters than tab and line breaks
fn looks_binary(payload: &[u8]) -> bool {
    let head = &payload[..payload.len().min(1024)];
    let nul = head.iter().filter(|&&b| b == 0).count();
    let control = head
        .iter()
        .filter(|&&b| b != 0 && b < 32 && !matches!(b, b'\t' | b'\n' | b'\r'))
        .count();
    nul > head.len() / 10 || control > head.len() / 10
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("a string can be serialized")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(topic: &'static str, payload: &'static [u8]) -> Record {
        Record {
            at: OffsetDateTime::from_unix_timestamp_nanos(1_770_964_807_822_347_123).unwrap(),
            client_id: "sensor01".into(),
            topic: Bytes::from_static(topic.as_bytes()),
            qos: 1,
            retain: true,
            payload: Bytes::from_static(payload),
        }
    }

    #[test]
    fn writes_a_text_payload_as_the_plugin_does() {
        assert_eq!(
            format_record(&record("home/status", b"online")),
            "{\"timestamp\":\"2026-02-13T06:40:07.822347+0000\",\"timestamp_unix\":1770964807.822347123,\
\"type\":\"publish_in\",\"client_id\":\"sensor01\",\"topic\":\"home/status\",\"qos\":1,\"retain\":1,\
\"payload_len\":6,\"payload_encoding\":\"text\",\"payload\":\"online\",\"payload_base64\":\"b25saW5l\"}\n"
        );
    }

    #[test]
    fn adds_a_json_object_payload_as_json() {
        let line = format_record(&record("home/temperature", b"{\"temp\": 22.5}"));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["payload_encoding"], "json");
        assert_eq!(value["payload"], "{\"temp\": 22.5}");
        assert_eq!(value["payload_json"], serde_json::json!({"temp": 22.5}));
    }

    #[test]
    fn a_json_scalar_is_text() {
        let line = format_record(&record("home/temperature", b"22.5"));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["payload_encoding"], "text");
        assert!(value.get("payload_json").is_none());
    }

    #[test]
    fn writes_a_binary_payload_as_base64_only() {
        let line = format_record(&record("binary/data", b"\x00\x01\x02hi\x00"));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["payload_encoding"], "binary");
        assert_eq!(value["payload_base64"], "AAECaGkA");
        assert!(value.get("payload").is_none());
    }

    #[test]
    fn invalid_utf8_is_binary() {
        let line = format_record(&record("t", b"caf\xe9 au lait"));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["payload_encoding"], "binary");
    }

    #[test]
    fn an_empty_payload_is_text() {
        let line = format_record(&record("t", b""));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["payload_encoding"], "text");
        assert_eq!(value["payload"], "");
        assert_eq!(value["payload_len"], 0);
    }

    #[test]
    fn escapes_topics_and_payloads() {
        let line = format_record(&record("a\"b", b"line\n\"quoted\""));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["topic"], "a\"b");
        assert_eq!(value["payload"], "line\n\"quoted\"");
    }

    #[test]
    fn writes_records_to_the_file_of_their_day() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8PathBuf::try_from(dir.path().join("log")).unwrap();
        let log = MessageLog::start(dir.clone()).unwrap();
        log.record(record("a", b"1"));
        log.record(record("b", b"2"));
        drop(log);

        let file = dir.join("mqtt-messages-20260213.log");
        let mut lines = Vec::new();
        for _ in 0..100 {
            lines = std::fs::read_to_string(&file)
                .map(|s| s.lines().map(str::to_string).collect())
                .unwrap_or_default();
            if lines.len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("\"topic\":\"a\""));
        assert!(lines[1].contains("\"topic\":\"b\""));
    }
}
