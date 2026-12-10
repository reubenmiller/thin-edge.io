//! MQTT 5 message properties, carried as NATS headers
//!
//! A message travels through the broker (to NATS subscribers, JetStream
//! streams, retained messages and session queues) as a NATS message, so its
//! MQTT 5 properties become headers:
//!
//! | MQTT 5 | NATS |
//! |---|---|
//! | user property `name: value` | header `name: value`, in order, repeated names kept |
//! | content type | header `Content-Type` |
//! | response topic | the reply subject |
//! | correlation data | header `Nmqtt-Correlation`, base64 |
//! | payload format indicator 1 (UTF-8) | header `Nmqtt-Format: 1` |
//! | message expiry interval, if not 0 | header `Nmqtt-Expires`: when it expires, in milliseconds since the Unix epoch |
//! | the retain flag of the publish | header `Nmqtt-Retain: 1`, only while a subscription asks for Retain As Published |
//!
//! Headers of NATS messages become user properties the same way, so a NATS
//! request reaches an MQTT 5 client with a response topic it can answer to.
//! A user property whose name cannot be a NATS header name (not printable
//! ASCII, a `:`, or a name taken above) is sent as `Nmqtt-User: <name>:<value>`,
//! both base64; a value with a line break or surrounding spaces is written
//! as `=?b64?` and its base64. Other `Nmqtt-` headers are not passed on.

use super::codec::Properties;
use base64::prelude::BASE64_STANDARD;
use base64::Engine as _;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

const CONTENT_TYPE: &str = "Content-Type";
const CORRELATION: &str = "Nmqtt-Correlation";
const FORMAT: &str = "Nmqtt-Format";
const EXPIRES: &str = "Nmqtt-Expires";
const RETAIN: &str = "Nmqtt-Retain";
const USER: &str = "Nmqtt-User";
const RESERVED_PREFIX: &str = "Nmqtt-";
const ENCODED: &str = "=?b64?";

/// Milliseconds since the Unix epoch
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The headers for a published message with these properties, if it needs any
pub(crate) fn headers(props: &Properties, retain: bool, now_ms: u64) -> Option<Bytes> {
    let mut out = BytesMut::new();
    let mut line = |name: &str, value: &[u8]| {
        if out.is_empty() {
            out.put_slice(b"NATS/1.0\r\n");
        }
        out.put_slice(name.as_bytes());
        out.put_slice(b": ");
        put_value(&mut out, value);
        out.put_slice(b"\r\n");
    };
    for (name, value) in &props.user {
        match std::str::from_utf8(name) {
            Ok(name) if plain_name(name) => line(name, value),
            _ => {
                let both = format!(
                    "{}:{}",
                    BASE64_STANDARD.encode(name),
                    BASE64_STANDARD.encode(value)
                );
                line(USER, both.as_bytes())
            }
        }
    }
    if let Some(content_type) = &props.content_type {
        line(CONTENT_TYPE, content_type);
    }
    if let Some(data) = &props.correlation_data {
        line(CORRELATION, BASE64_STANDARD.encode(data).as_bytes());
    }
    if props.payload_format == Some(1) {
        line(FORMAT, b"1");
    }
    // An interval of 0 is no expiry, as for mosquitto
    if let Some(expiry) = props.message_expiry.filter(|e| *e > 0) {
        let at = now_ms.saturating_add(u64::from(expiry) * 1000);
        line(EXPIRES, at.to_string().as_bytes());
    }
    if retain {
        line(RETAIN, b"1");
    }
    if out.is_empty() {
        return None;
    }
    out.put_slice(b"\r\n");
    Some(out.freeze())
}

/// A name that can be a header of its own
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| (33..=126).contains(&b) && b != b':')
        && !name.eq_ignore_ascii_case(CONTENT_TYPE)
        && !starts_with_ignore_case(name, RESERVED_PREFIX)
}

fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn put_value(out: &mut BytesMut, value: &[u8]) {
    let plain = !value.contains(&b'\r')
        && !value.contains(&b'\n')
        && !value.first().is_some_and(u8::is_ascii_whitespace)
        && !value.last().is_some_and(u8::is_ascii_whitespace)
        && !value.starts_with(ENCODED.as_bytes());
    if plain {
        out.put_slice(value);
    } else {
        out.put_slice(ENCODED.as_bytes());
        out.put_slice(BASE64_STANDARD.encode(value).as_bytes());
    }
}

fn get_value(value: &[u8]) -> Option<Bytes> {
    match value.strip_prefix(ENCODED.as_bytes()) {
        Some(encoded) => BASE64_STANDARD.decode(encoded).ok().map(Bytes::from),
        None => Some(Bytes::copy_from_slice(value)),
    }
}

/// The MQTT side of a message's headers
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Meta {
    pub user: Vec<(Bytes, Bytes)>,
    pub content_type: Option<Bytes>,
    pub correlation_data: Option<Bytes>,
    pub payload_format: Option<u8>,
    /// Milliseconds since the Unix epoch
    pub expires_at: Option<u64>,
    pub retain: bool,
}

impl Meta {
    /// Reads the headers of a NATS message (`NATS/1.0` and `Name: value` lines)
    pub fn parse(headers: &[u8]) -> Meta {
        let mut meta = Meta::default();
        for line in headers.split(|b| *b == b'\n').skip(1) {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let Some(colon) = line.iter().position(|b| *b == b':') else {
                continue;
            };
            let Ok(name) = std::str::from_utf8(&line[..colon]) else {
                continue;
            };
            let name = name.trim();
            let value = line[colon + 1..].trim_ascii();
            if name.eq_ignore_ascii_case(CONTENT_TYPE) {
                meta.content_type = get_value(value).filter(|v| mqtt_string(v));
            } else if name.eq_ignore_ascii_case(CORRELATION) {
                meta.correlation_data = BASE64_STANDARD
                    .decode(value)
                    .ok()
                    .filter(|d| d.len() <= usize::from(u16::MAX))
                    .map(Bytes::from);
            } else if name.eq_ignore_ascii_case(FORMAT) {
                meta.payload_format = (value == b"1").then_some(1);
            } else if name.eq_ignore_ascii_case(EXPIRES) {
                meta.expires_at = std::str::from_utf8(value).ok().and_then(|v| v.parse().ok());
            } else if name.eq_ignore_ascii_case(RETAIN) {
                meta.retain = value == b"1";
            } else if name.eq_ignore_ascii_case(USER) {
                let mut parts = value.splitn(2, |b| *b == b':');
                let (Some(n), Some(v)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if let (Ok(n), Ok(v)) = (BASE64_STANDARD.decode(n), BASE64_STANDARD.decode(v)) {
                    meta.push_user(Bytes::from(n), Bytes::from(v));
                }
            } else if !starts_with_ignore_case(name, RESERVED_PREFIX) && !name.is_empty() {
                if let Some(value) = get_value(value) {
                    meta.push_user(Bytes::copy_from_slice(name.as_bytes()), value);
                }
            }
        }
        meta
    }

    fn push_user(&mut self, name: Bytes, value: Bytes) {
        if mqtt_string(&name) && mqtt_string(&value) {
            self.user.push((name, value));
        }
    }

    /// Whether the message expired by `now_ms`
    pub fn expired(&self, now_ms: u64) -> bool {
        self.expires_at.is_some_and(|at| at <= now_ms)
    }

    /// The properties of a PUBLISH to an MQTT 5 client; the message expiry
    /// interval is what is left of it, rounded up
    pub fn properties(self, now_ms: u64) -> Properties {
        Properties {
            payload_format: self.payload_format,
            message_expiry: self.expires_at.map(|at| {
                at.saturating_sub(now_ms)
                    .div_ceil(1000)
                    .min(u64::from(u32::MAX)) as u32
            }),
            content_type: self.content_type,
            correlation_data: self.correlation_data,
            user: self.user,
            ..Properties::default()
        }
    }
}

/// Valid as an MQTT UTF-8 string: UTF-8, no NUL, at most 65,535 bytes
fn mqtt_string(s: &[u8]) -> bool {
    s.len() <= usize::from(u16::MAX) && std::str::from_utf8(s).is_ok_and(|s| !s.contains('\0'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn user(pairs: &[(&str, &str)]) -> Vec<(Bytes, Bytes)> {
        pairs
            .iter()
            .map(|(n, v)| (Bytes::from(n.to_string()), Bytes::from(v.to_string())))
            .collect()
    }

    #[test]
    fn user_properties_are_headers_in_order() {
        let props = Properties {
            user: user(&[("a", "1"), ("b", "x: y"), ("a", "2")]),
            content_type: Some("application/json".into()),
            ..Properties::default()
        };
        let headers = headers(&props, false, 0).unwrap();
        assert_eq!(
            std::str::from_utf8(&headers).unwrap(),
            "NATS/1.0\r\na: 1\r\nb: x: y\r\na: 2\r\nContent-Type: application/json\r\n\r\n"
        );
        let meta = Meta::parse(&headers);
        assert_eq!(meta.user, props.user);
        assert_eq!(meta.content_type, props.content_type);
    }

    #[test]
    fn properties_that_are_not_valid_headers_round_trip() {
        let props = Properties {
            user: user(&[
                ("ünï", " padded "),
                ("Content-Type", "not the content type"),
                ("nmqtt-retain", "1"),
                ("line", "one\r\ntwo"),
                ("", ""),
                ("tricky", "=?b64?abc"),
            ]),
            content_type: Some("a\nb".into()),
            correlation_data: Some(Bytes::from_static(&[0, 0xff, b'\r', b'\n'])),
            payload_format: Some(1),
            message_expiry: Some(10),
            ..Properties::default()
        };
        let headers = headers(&props, true, 5_000).unwrap();
        let meta = Meta::parse(&headers);
        assert_eq!(
            meta,
            Meta {
                user: props.user.clone(),
                content_type: props.content_type.clone(),
                correlation_data: props.correlation_data.clone(),
                payload_format: Some(1),
                expires_at: Some(15_000),
                retain: true,
            }
        );
        assert!(!meta.expired(14_999));
        assert!(meta.expired(15_000));
        assert_eq!(meta.properties(5_001).message_expiry, Some(10));
    }

    #[test]
    fn a_message_without_properties_needs_no_headers() {
        assert_eq!(headers(&Properties::default(), false, 0), None);
        assert_eq!(
            headers(&Properties::default(), true, 0).as_deref(),
            Some(&b"NATS/1.0\r\nNmqtt-Retain: 1\r\n\r\n"[..])
        );
    }

    #[test]
    fn a_message_expiry_interval_of_0_never_expires() {
        let props = Properties {
            message_expiry: Some(0),
            ..Properties::default()
        };
        assert_eq!(headers(&props, false, 5_000), None);
        let props = Properties {
            message_expiry: Some(0),
            content_type: Some("text/plain".into()),
            ..Properties::default()
        };
        let meta = Meta::parse(&headers(&props, false, 5_000).unwrap());
        assert_eq!(meta.expires_at, None);
        assert!(!meta.expired(u64::MAX));
        assert_eq!(meta.properties(5_000).message_expiry, None);
    }

    #[test]
    fn nats_headers_become_user_properties() {
        let meta = Meta::parse(
            b"NATS/1.0\r\nNats-Msg-Id: 7\r\nX-Trace:abc \r\nNmqtt-Pub: 1\r\nbad\r\n\r\n",
        );
        assert_eq!(meta.user, user(&[("Nats-Msg-Id", "7"), ("X-Trace", "abc")]));
        // A status line (no responders) carries no properties.
        assert_eq!(Meta::parse(b"NATS/1.0 503\r\n\r\n"), Meta::default());
    }
}
