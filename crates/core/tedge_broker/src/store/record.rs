//! On-disk record format of a stream segment
//!
//! ```text
//! record   = varint(body length + 4) body crc32(body, little endian)
//! body     = KIND_MESSAGE         zigzag(ts delta) varint(subject len) subject payload
//!          | KIND_MESSAGE_HEADERS zigzag(ts delta) varint(subject len) varint(headers len) subject headers payload
//!          | KIND_DELETE          varint(sequence)
//!          | KIND_SKIP            varint(number of sequences)
//! ```
//!
//! Message records carry no sequence number: a segment file is named after the
//! sequence of its first message and each message record takes the next one.
//! Timestamps (nanoseconds since the Unix epoch) are stored as the difference
//! to the previous message in the same segment, which is usually a few bytes.
//! The CRC lets recovery find where a write was cut short by a crash.
//!
//! A segment rewritten without its deleted messages has a skip record in their
//! place, which takes their sequences.

pub(crate) const KIND_MESSAGE: u8 = 1;
pub(crate) const KIND_MESSAGE_HEADERS: u8 = 2;
pub(crate) const KIND_DELETE: u8 = 3;
pub(crate) const KIND_SKIP: u8 = 4;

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
    Skip {
        count: u64,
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
    /// An intact record of a kind that a later version introduced
    Newer,
}

pub(crate) fn encode(out: &mut Vec<u8>, record: &Record<'_>) {
    // The length is known before the body: most often, in one byte or two
    let len = body_len(record) + 4;
    put_varint(out, len as u64);
    let start = out.len();
    out.reserve(len);
    let body = &mut *out;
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
            put_varint(body, zigzag(*ts_delta));
            put_varint(body, subject.len() as u64);
            if let Some(headers) = headers {
                put_varint(body, headers.len() as u64);
            }
            body.extend_from_slice(subject);
            if let Some(headers) = headers {
                body.extend_from_slice(headers);
            }
            body.extend_from_slice(payload);
        }
        Record::Delete { seq } => {
            body.push(KIND_DELETE);
            put_varint(body, *seq);
        }
        Record::Skip { count } => {
            body.push(KIND_SKIP);
            put_varint(body, *count);
        }
    }
    debug_assert_eq!(out.len() - start + 4, len);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
}

fn body_len(record: &Record<'_>) -> usize {
    1 + match record {
        Record::Message {
            ts_delta,
            subject,
            headers,
            payload,
        } => {
            let headers = headers.map_or(0, |h| varint_len(h.len() as u64) + h.len());
            varint_len(zigzag(*ts_delta))
                + varint_len(subject.len() as u64)
                + subject.len()
                + headers
                + payload.len()
        }
        Record::Delete { seq: n } | Record::Skip { count: n } => varint_len(*n),
    }
}

fn varint_len(v: u64) -> usize {
    (64 - (v | 1).leading_zeros() as usize).div_ceil(7)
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
    // A damaged length can claim more than any buffer holds
    let Some(total) = prefix.checked_add(len) else {
        return Decoded::Corrupt;
    };
    let Some(record) = buf.get(prefix..total) else {
        return Decoded::Incomplete;
    };
    let (body, crc) = record.split_at(len - 4);
    if crc != crc32(body).to_le_bytes() {
        return Decoded::Corrupt;
    }
    match parse_body(body) {
        Some(record) => Decoded::Record(record, total),
        None if body[0] > KIND_SKIP => Decoded::Newer,
        None => Decoded::Corrupt,
    }
}

/// The message in a record whose checksum is wrong, as far as it can be read,
/// and the length of the record; for the place it takes in its segment
pub(crate) fn damaged_message(buf: &[u8]) -> Option<(Option<i64>, usize)> {
    let (_, prefix) = get_varint(buf)?;
    let total = damaged_len(buf)?;
    let body = buf.get(prefix..total - 4)?;
    match body[0] {
        KIND_MESSAGE | KIND_MESSAGE_HEADERS => {
            let ts_delta = match parse_body(body) {
                Some(Record::Message { ts_delta, .. }) => Some(ts_delta),
                _ => None,
            };
            Some((ts_delta, total))
        }
        _ => None,
    }
}

/// The length of a damaged record at the start of `buf`, if all of it is there
/// and the length itself is not what is damaged
pub(crate) fn damaged_len(buf: &[u8]) -> Option<usize> {
    let (len, prefix) = get_varint(buf)?;
    let len = usize::try_from(len).ok().filter(|len| *len >= 5)?;
    let total = prefix.checked_add(len)?;
    (total <= buf.len()).then_some(total)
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
        KIND_SKIP => {
            let (count, n) = get_varint(rest)?;
            (n == rest.len()).then_some(Record::Skip { count })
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

/// CRC-32 (IEEE 802.3), as used by zip and Ethernet; hardware accelerated where available
pub(crate) fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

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
            Record::Skip { count: 70_000 },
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
    fn a_length_beyond_any_buffer_is_corrupt() {
        let mut buf = Vec::new();
        put_varint(&mut buf, u64::MAX);
        buf.extend_from_slice(b"rest");
        assert!(matches!(decode(&buf), Decoded::Corrupt));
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
    fn tells_a_record_of_a_later_version_from_a_damaged_one() {
        let body = [KIND_SKIP + 1, 1, 2, 3];
        let mut buf = vec![body.len() as u8 + 4];
        buf.extend_from_slice(&body);
        buf.extend_from_slice(&crc32(&body).to_le_bytes());
        assert_eq!(decode(&buf), Decoded::Newer);
        buf[2] ^= 1;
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
