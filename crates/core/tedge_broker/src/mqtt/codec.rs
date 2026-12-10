//! MQTT 3.1.1 packets (and the 3.1 CONNECT variant), parsed from and
//! written to byte buffers

use crate::security::Secret;
use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

pub(crate) const CONNACK_ACCEPTED: u8 = 0;
pub(crate) const CONNACK_BAD_PROTOCOL: u8 = 1;
pub(crate) const CONNACK_BAD_CLIENT_ID: u8 = 2;
pub(crate) const CONNACK_NOT_AUTHORIZED: u8 = 5;
pub(crate) const SUBACK_FAILURE: u8 = 0x80;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Packet {
    Connect(Connect),
    Publish(Publish),
    PubAck(u16),
    PubRec(u16),
    PubRel(u16),
    PubComp(u16),
    Subscribe { pid: u16, filters: Vec<(Bytes, u8)> },
    Unsubscribe { pid: u16, filters: Vec<Bytes> },
    PingReq,
    Disconnect,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Connect {
    /// 3 for MQTT 3.1, 4 for 3.1.1; anything else is refused
    pub level: u8,
    pub client_id: String,
    pub clean_session: bool,
    pub keep_alive: u16,
    pub will: Option<Publish>,
    pub username: Option<String>,
    pub password: Option<Secret>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Publish {
    pub topic: Bytes,
    pub payload: Bytes,
    pub qos: u8,
    pub retain: bool,
    pub dup: bool,
    /// Packet identifier; 0 for QoS 0
    pub pid: u16,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum CodecError {
    #[error("Malformed {0} packet")]
    Malformed(&'static str),

    #[error("Packet of {0} bytes exceeds the maximum size")]
    TooLarge(usize),

    #[error("Unsupported packet type {0}")]
    UnknownType(u8),

    #[error("Invalid UTF-8 in {0}")]
    Utf8(&'static str),
}

/// Takes one complete packet off the front of `buf`, if there is one
pub(crate) fn decode(buf: &mut BytesMut, max_size: usize) -> Result<Option<Packet>, CodecError> {
    let Some((len, header_len)) = remaining_length(buf)? else {
        return Ok(None);
    };
    if len > max_size {
        return Err(CodecError::TooLarge(len));
    }
    if buf.len() < header_len + len {
        // The length is the client's claim: room for more grows with the bytes that do arrive.
        buf.reserve((header_len + len - buf.len()).min(crate::protocol::MAX_PREALLOCATE));
        return Ok(None);
    }
    let first = buf[0];
    buf.advance(header_len);
    let mut body = buf.split_to(len).freeze();
    let flags = first & 0x0f;
    let packet = match first >> 4 {
        1 => Packet::Connect(connect(&mut body)?),
        3 => {
            let qos = (flags >> 1) & 3;
            if qos == 3 {
                return Err(CodecError::Malformed("PUBLISH"));
            }
            let topic = string_bytes(&mut body, "PUBLISH")?;
            let pid = if qos > 0 {
                u16_of(&mut body, "PUBLISH")?
            } else {
                0
            };
            Packet::Publish(Publish {
                topic,
                payload: body,
                qos,
                retain: flags & 1 == 1,
                dup: flags & 8 == 8,
                pid,
            })
        }
        4 => Packet::PubAck(u16_of(&mut body, "PUBACK")?),
        5 => Packet::PubRec(u16_of(&mut body, "PUBREC")?),
        6 => Packet::PubRel(u16_of(&mut body, "PUBREL")?),
        7 => Packet::PubComp(u16_of(&mut body, "PUBCOMP")?),
        8 => {
            let pid = u16_of(&mut body, "SUBSCRIBE")?;
            let mut filters = Vec::new();
            while body.has_remaining() {
                let filter = string_bytes(&mut body, "SUBSCRIBE")?;
                if !body.has_remaining() {
                    return Err(CodecError::Malformed("SUBSCRIBE"));
                }
                filters.push((filter, body.get_u8() & 3));
            }
            if filters.is_empty() {
                return Err(CodecError::Malformed("SUBSCRIBE"));
            }
            Packet::Subscribe { pid, filters }
        }
        10 => {
            let pid = u16_of(&mut body, "UNSUBSCRIBE")?;
            let mut filters = Vec::new();
            while body.has_remaining() {
                filters.push(string_bytes(&mut body, "UNSUBSCRIBE")?);
            }
            Packet::Unsubscribe { pid, filters }
        }
        12 => Packet::PingReq,
        14 => Packet::Disconnect,
        other => return Err(CodecError::UnknownType(other)),
    };
    Ok(Some(packet))
}

/// The remaining length and the size of the fixed header, once complete
fn remaining_length(buf: &[u8]) -> Result<Option<(usize, usize)>, CodecError> {
    let mut len = 0usize;
    for i in 0..4 {
        let Some(byte) = buf.get(1 + i) else {
            return Ok(None);
        };
        len |= usize::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(Some((len, 2 + i)));
        }
    }
    Err(CodecError::Malformed("fixed header"))
}

fn connect(body: &mut Bytes) -> Result<Connect, CodecError> {
    const P: &str = "CONNECT";
    let protocol = string_bytes(body, P)?;
    if body.remaining() < 4 {
        return Err(CodecError::Malformed(P));
    }
    let level = body.get_u8();
    let flags = body.get_u8();
    let keep_alive = body.get_u16();
    let mut connect = Connect {
        level,
        clean_session: flags & 2 == 2,
        keep_alive,
        ..Connect::default()
    };
    if !matches!((&protocol[..], level), (b"MQTT", 4) | (b"MQIsdp", 3)) {
        // Answered with "unacceptable protocol version"; the rest may differ.
        connect.level = 0;
        return Ok(connect);
    }
    connect.client_id = string(body, P)?;
    if flags & 4 == 4 {
        connect.will = Some(Publish {
            topic: string_bytes(body, P)?,
            payload: string_bytes(body, P)?,
            qos: (flags >> 3) & 3,
            retain: flags & 0x20 == 0x20,
            dup: false,
            pid: 0,
        });
    }
    if flags & 0x80 == 0x80 {
        connect.username = Some(string(body, P)?);
    }
    if flags & 0x40 == 0x40 {
        let password = string_bytes(body, P)?;
        connect.password = Some(Secret(String::from_utf8_lossy(&password).into_owned()));
    }
    Ok(connect)
}

fn u16_of(body: &mut Bytes, packet: &'static str) -> Result<u16, CodecError> {
    if body.remaining() < 2 {
        return Err(CodecError::Malformed(packet));
    }
    Ok(body.get_u16())
}

fn string_bytes(body: &mut Bytes, packet: &'static str) -> Result<Bytes, CodecError> {
    let len = usize::from(u16_of(body, packet)?);
    if body.remaining() < len {
        return Err(CodecError::Malformed(packet));
    }
    Ok(body.split_to(len))
}

fn string(body: &mut Bytes, packet: &'static str) -> Result<String, CodecError> {
    let bytes = string_bytes(body, packet)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| CodecError::Utf8(packet))
}

fn put_remaining_length(out: &mut BytesMut, mut len: usize) {
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.put_u8(byte);
        if len == 0 {
            break;
        }
    }
}

pub(crate) fn encode_connack(out: &mut BytesMut, session_present: bool, code: u8) {
    out.put_slice(&[0x20, 2, u8::from(session_present), code]);
}

pub(crate) fn encode_publish(
    out: &mut BytesMut,
    topic: &[u8],
    payload: &[u8],
    qos: u8,
    retain: bool,
    dup: bool,
    pid: u16,
) {
    let flags = (u8::from(dup) << 3) | (qos << 1) | u8::from(retain);
    out.put_u8(0x30 | flags);
    let len = 2 + topic.len() + if qos > 0 { 2 } else { 0 } + payload.len();
    put_remaining_length(out, len);
    out.put_u16(topic.len() as u16);
    out.put_slice(topic);
    if qos > 0 {
        out.put_u16(pid);
    }
    out.put_slice(payload);
}

/// PUBACK, PUBREC, PUBREL, PUBCOMP and UNSUBACK: a packet id and nothing else
pub(crate) fn encode_ack(out: &mut BytesMut, kind: Reply, pid: u16) {
    let first = match kind {
        Reply::PubAck => 0x40,
        Reply::PubRec => 0x50,
        Reply::PubRel => 0x62,
        Reply::PubComp => 0x70,
        Reply::UnsubAck => 0xb0,
    };
    out.put_slice(&[first, 2]);
    out.put_u16(pid);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    PubAck,
    PubRec,
    PubRel,
    PubComp,
    UnsubAck,
}

pub(crate) fn encode_suback(out: &mut BytesMut, pid: u16, codes: &[u8]) {
    out.put_u8(0x90);
    put_remaining_length(out, 2 + codes.len());
    out.put_u16(pid);
    out.put_slice(codes);
}

pub(crate) fn encode_pingresp(out: &mut BytesMut) {
    out.put_slice(&[0xd0, 0]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn decode_all(bytes: &[u8]) -> Vec<Packet> {
        let mut buf = BytesMut::from(bytes);
        std::iter::from_fn(|| decode(&mut buf, 1 << 20).unwrap()).collect()
    }

    #[test]
    fn decodes_a_connect_with_will_and_username() {
        let mut p = vec![0x10, 0];
        let mut body = vec![
            0,
            4,
            b'M',
            b'Q',
            b'T',
            b'T',
            4,
            0x80 | 0x20 | 0x08 | 0x04 | 0x02,
            0,
            60,
        ];
        for s in [&b"dev1"[..], b"will/t", b"bye", b"user"] {
            body.extend_from_slice(&(s.len() as u16).to_be_bytes());
            body.extend_from_slice(s);
        }
        p[1] = body.len() as u8;
        p.extend(body);
        let packets = decode_all(&p);
        assert_eq!(
            packets,
            vec![Packet::Connect(Connect {
                level: 4,
                client_id: "dev1".into(),
                clean_session: true,
                keep_alive: 60,
                will: Some(Publish {
                    topic: Bytes::from_static(b"will/t"),
                    payload: Bytes::from_static(b"bye"),
                    qos: 1,
                    retain: true,
                    dup: false,
                    pid: 0,
                }),
                username: Some("user".into()),
                password: None,
            })]
        );
    }

    #[test]
    fn round_trips_a_publish_split_across_reads() {
        let mut out = BytesMut::new();
        let payload = vec![7u8; 300];
        encode_publish(&mut out, b"a/b", &payload, 1, true, false, 42);
        let mut buf = BytesMut::new();
        let (first, rest) = out.split_at(3);
        buf.extend_from_slice(first);
        assert_eq!(decode(&mut buf, 1 << 20).unwrap(), None);
        buf.extend_from_slice(rest);
        assert_eq!(
            decode(&mut buf, 1 << 20).unwrap(),
            Some(Packet::Publish(Publish {
                topic: Bytes::from_static(b"a/b"),
                payload: Bytes::from(payload),
                qos: 1,
                retain: true,
                dup: false,
                pid: 42,
            }))
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn decodes_subscribe_unsubscribe_acks_and_pings() {
        let packets = decode_all(&[
            0x82, 8, 0, 5, 0, 3, b'a', b'/', b'#', 1, //
            0xa2, 5, 0, 6, 0, 1, b'x', //
            0x40, 2, 0, 9, //
            0x62, 2, 0, 10, //
            0xc0, 0, //
            0xe0, 0,
        ]);
        assert_eq!(
            packets,
            vec![
                Packet::Subscribe {
                    pid: 5,
                    filters: vec![(Bytes::from_static(b"a/#"), 1)]
                },
                Packet::Unsubscribe {
                    pid: 6,
                    filters: vec![Bytes::from_static(b"x")]
                },
                Packet::PubAck(9),
                Packet::PubRel(10),
                Packet::PingReq,
                Packet::Disconnect,
            ]
        );
    }

    #[test]
    fn refuses_other_protocol_versions_and_oversized_packets() {
        let connect5 = [0x10, 10, 0, 4, b'M', b'Q', b'T', b'T', 5, 2, 0, 60];
        assert_eq!(
            decode_all(&connect5),
            vec![Packet::Connect(Connect {
                level: 0,
                clean_session: true,
                keep_alive: 60,
                ..Connect::default()
            })]
        );
        let mut buf = BytesMut::from(&[0x30u8, 0xff, 0xff, 0x7f][..]);
        assert_eq!(decode(&mut buf, 1024), Err(CodecError::TooLarge(2_097_151)));
    }

    #[test]
    fn a_claimed_size_does_not_allocate_before_the_bytes_arrive() {
        // Found by fuzzing: five bytes made the broker reserve 256 MiB,
        // before the client had even authenticated.
        let mut buf = BytesMut::from(&[0x30u8, 0xff, 0xff, 0xff, 0x7f][..]);
        assert_eq!(decode(&mut buf, 268_435_455 + 65_552), Ok(None));
        assert!(buf.capacity() <= 128 * 1024, "{} bytes", buf.capacity());
    }
}
