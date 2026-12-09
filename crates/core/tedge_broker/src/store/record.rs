//! On-disk record format of a stream segment
//!
//! ```text
//! record   = varint(body length + 4) body crc32(body, little endian)
//! body     = KIND_MESSAGE         zigzag(ts delta) varint(subject len) subject payload
//!          | KIND_MESSAGE_HEADERS zigzag(ts delta) varint(subject len) varint(headers len) subject headers payload
//!          | KIND_DELETE          varint(sequence)
//! ```
//!
//! Message records carry no sequence number: a segment file is named after the
//! sequence of its first message and each message record takes the next one.
//! Timestamps (nanoseconds since the Unix epoch) are stored as the difference
//! to the previous message in the same segment, which is usually a few bytes.
//! The CRC lets recovery find where a write was cut short by a crash.

pub(crate) const KIND_MESSAGE: u8 = 1;
pub(crate) const KIND_MESSAGE_HEADERS: u8 = 2;
pub(crate) const KIND_DELETE: u8 = 3;

/// Longest encoded varint (u64)
const MAX_VARINT: usize = 10;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Record<'a> {
    Message {
        ts_delta: i64,
        subject: &'a [u8],
        headers: Option<&'a [u8]>,
        payload: &'a [u8],
    },
    Delete {
        seq: u64,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decoded<'a> {
    /// A valid record and its encoded length
    Record(Record<'a>, usize),
    /// The buffer ends inside a record
    Incomplete,
    /// The bytes are not a valid record
    Corrupt,
}

pub(crate) fn encode(out: &mut Vec<u8>, record: &Record<'_>) {
    let mut body = Vec::with_capacity(64);
    match record {
        Record::Message {
            ts_delta,
            subject,
            headers,
            payload,
        } => {
            body.push(if headers.is_some() {
                KIND_MESSAGE_HEADERS
            } else {
                KIND_MESSAGE
            });
            put_varint(&mut body, zigzag(*ts_delta));
            put_varint(&mut body, subject.len() as u64);
            if let Some(headers) = headers {
                put_varint(&mut body, headers.len() as u64);
            }
            body.extend_from_slice(subject);
            if let Some(headers) = headers {
                body.extend_from_slice(headers);
            }
            body.extend_from_slice(payload);
        }
        Record::Delete { seq } => {
            body.push(KIND_DELETE);
            put_varint(&mut body, *seq);
        }
    }
    put_varint(out, body.len() as u64 + 4);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(&body).to_le_bytes());
}

pub(crate) fn decode(buf: &[u8]) -> Decoded<'_> {
    let Some((len, prefix)) = get_varint(buf) else {
        return if buf.len() < MAX_VARINT {
            Decoded::Incomplete
        } else {
            Decoded::Corrupt
        };
    };
    let Ok(len) = usize::try_from(len) else {
        return Decoded::Corrupt;
    };
    if len < 5 {
        return Decoded::Corrupt;
    }
    let total = prefix + len;
    let Some(record) = buf.get(prefix..total) else {
        return Decoded::Incomplete;
    };
    let (body, crc) = record.split_at(len - 4);
    if crc != crc32(body).to_le_bytes() {
        return Decoded::Corrupt;
    }
    match parse_body(body) {
        Some(record) => Decoded::Record(record, total),
        None => Decoded::Corrupt,
    }
}

fn parse_body(body: &[u8]) -> Option<Record<'_>> {
    let (&kind, rest) = body.split_first()?;
    match kind {
        KIND_MESSAGE | KIND_MESSAGE_HEADERS => {
            let (ts, n) = get_varint(rest)?;
            let rest = rest.get(n..)?;
            let (subject_len, n) = get_varint(rest)?;
            let mut rest = rest.get(n..)?;
            let headers_len = if kind == KIND_MESSAGE_HEADERS {
                let (len, n) = get_varint(rest)?;
                rest = rest.get(n..)?;
                Some(usize::try_from(len).ok()?)
            } else {
                None
            };
            let subject_len = usize::try_from(subject_len).ok()?;
            let subject = rest.get(..subject_len)?;
            let rest = rest.get(subject_len..)?;
            let (headers, payload) = match headers_len {
                Some(len) => (Some(rest.get(..len)?), rest.get(len..)?),
                None => (None, rest),
            };
            Some(Record::Message {
                ts_delta: unzigzag(ts),
                subject,
                headers,
                payload,
            })
        }
        KIND_DELETE => {
            let (seq, n) = get_varint(rest)?;
            (n == rest.len()).then_some(Record::Delete { seq })
        }
        _ => None,
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    for (i, b) in buf.iter().take(MAX_VARINT).enumerate() {
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// CRC-32 (IEEE 802.3), as used by zip and Ethernet
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn round_trips_messages_and_deletes() {
        let records = [
            Record::Message {
                ts_delta: 1_765_000_000_000_000_000,
                subject: b"te.device.main.m",
                headers: None,
                payload: b"{\"temp\":21.5}",
            },
            Record::Message {
                ts_delta: -42,
                subject: b"a",
                headers: Some(b"NATS/1.0\r\nX: y\r\n\r\n"),
                payload: b"",
            },
            Record::Delete { seq: 300 },
        ];
        let mut buf = Vec::new();
        for r in &records {
            encode(&mut buf, r);
        }
        let mut offset = 0;
        for want in &records {
            let Decoded::Record(got, len) = decode(&buf[offset..]) else {
                panic!("expected a record at {offset}");
            };
            assert_eq!(&got, want);
            offset += len;
        }
        assert_eq!(offset, buf.len());
    }

    #[test]
    fn reports_a_record_cut_short_as_incomplete() {
        let mut buf = Vec::new();
        encode(&mut buf, &message(b"payload"));
        for cut in 0..buf.len() {
            assert_eq!(decode(&buf[..cut]), Decoded::Incomplete, "cut at {cut}");
        }
    }

    #[test]
    fn detects_a_flipped_bit() {
        let mut buf = Vec::new();
        encode(&mut buf, &message(b"payload"));
        let last = buf.len() - 6;
        buf[last] ^= 0x01;
        assert_eq!(decode(&buf), Decoded::Corrupt);
    }

    #[test]
    fn small_telemetry_messages_have_little_overhead() {
        let mut buf = Vec::new();
        let subject = b"fill.dev12.temp";
        let payload = [0u8; 128];
        encode(
            &mut buf,
            &Record::Message {
                ts_delta: 3_000,
                subject,
                headers: None,
                payload: &payload,
            },
        );
        let overhead = buf.len() - subject.len() - payload.len();
        assert!(overhead <= 10, "overhead {overhead} bytes");
    }

    #[test]
    fn computes_the_standard_crc32() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    fn message(payload: &[u8]) -> Record<'_> {
        Record::Message {
            ts_delta: 1,
            subject: b"s",
            headers: None,
            payload,
        }
    }
}
