//! NATS client protocol: parsing client operations and encoding server messages.
//!
//! See <https://docs.nats.io/reference/reference-protocols/nats-protocol>.

use crate::security::Secret;
use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use serde::Deserialize;

/// Longest control line (everything before a payload) a client may send
pub(crate) const MAX_CONTROL_LINE: usize = 4096;

/// Most room made up front for a message that is still arriving: the size
/// is the client's claim, so the buffer grows with the bytes that do arrive
pub(crate) const MAX_PREALLOCATE: usize = 64 * 1024;

/// Header block the server sends when a request has no responders
pub(crate) const NO_RESPONDERS_HEADER: &[u8] = b"NATS/1.0 503\r\n\r\n";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClientOp {
    Connect(ConnectOptions),
    Pub(Message),
    Sub {
        subject: Bytes,
        queue: Option<Bytes>,
        sid: Bytes,
    },
    Unsub {
        sid: Bytes,
        max: Option<u64>,
    },
    Ping,
    Pong,
    /// An operation the client is told is invalid, without ending the connection
    Invalid(ProtocolError),
}

/// A message as published by a client, shared by every subscriber it is delivered to
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub subject: Bytes,
    pub reply: Option<Bytes>,
    pub headers: Option<Bytes>,
    pub payload: Bytes,
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ConnectOptions {
    pub verbose: bool,
    /// Wants an error for a message published to an invalid subject; `None`
    /// means yes, as for nats-server
    pub pedantic: Option<bool>,
    pub headers: bool,
    pub no_responders: bool,
    #[serde(default = "default_echo")]
    pub echo: bool,
    pub name: Option<String>,
    pub user: Option<String>,
    pub pass: Option<Secret>,
    pub auth_token: Option<Secret>,
    /// The public key of an NKEY user, and its signature of the nonce
    pub nkey: Option<String>,
    pub sig: Option<String>,
    /// The user JWT, in operator mode
    pub jwt: Option<String>,
}

fn default_echo() -> bool {
    true
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ProtocolError {
    #[error("Unknown Protocol Operation")]
    UnknownOperation,

    #[error("Maximum Control Line Exceeded")]
    ControlLineTooLong,

    #[error("Maximum Payload Violation")]
    PayloadTooLarge,

    #[error("Invalid Subject")]
    InvalidSubject,

    #[error("Invalid Publish Subject")]
    InvalidPublishSubject,

    #[error("Invalid {0} Arguments")]
    InvalidArguments(&'static str),

    #[error("Invalid CONNECT Options: {0}")]
    InvalidConnect(String),
}

/// Whether what a client sent first is a `CONNECT`, or could become one
pub(crate) fn starts_with_connect(buf: &[u8]) -> bool {
    let connect = b"CONNECT ";
    let len = buf.len().min(connect.len());
    buf[..len].eq_ignore_ascii_case(&connect[..len]) || buf.starts_with(b"CONNECT\t")
}

pub(crate) struct Parser {
    pub max_payload: usize,
}

impl Parser {
    /// Parses the first complete operation in `buf` and removes it from `buf`
    ///
    /// Returns `Ok(None)` and leaves `buf` untouched when more bytes are needed.
    pub fn parse(&self, buf: &mut BytesMut) -> Result<Option<ClientOp>, ProtocolError> {
        let Some(newline) = buf.iter().position(|b| *b == b'\n') else {
            if buf.len() > MAX_CONTROL_LINE {
                return Err(ProtocolError::ControlLineTooLong);
            }
            return Ok(None);
        };
        if newline > MAX_CONTROL_LINE {
            return Err(ProtocolError::ControlLineTooLong);
        }
        let line_len = newline + 1;
        let op = split_op(trim_cr(&buf[..newline])).0;
        let is = |name: &[u8]| op.eq_ignore_ascii_case(name);

        if is(b"PUB") {
            self.parse_pub(buf, line_len, false)
        } else if is(b"HPUB") {
            self.parse_pub(buf, line_len, true)
        } else if [&b"SUB"[..], b"UNSUB", b"CONNECT", b"PING", b"PONG"]
            .iter()
            .any(|name| is(name))
        {
            let op_len = op.len();
            // Copied: subscriptions keep their subject and sid for as long
            // as they last, which must not pin the read buffer
            let frame = Bytes::copy_from_slice(&buf[..line_len]);
            buf.advance(line_len);
            parse_control(&frame, op_len).map(Some)
        } else {
            Err(ProtocolError::UnknownOperation)
        }
    }

    fn parse_pub(
        &self,
        buf: &mut BytesMut,
        line_len: usize,
        with_headers: bool,
    ) -> Result<Option<ClientOp>, ProtocolError> {
        let name = if with_headers { "HPUB" } else { "PUB" };
        let line = trim_cr(&buf[..line_len - 1]);
        // At most 4 arguments; a fifth means the line is invalid
        let mut args: [&[u8]; 5] = [&[]; 5];
        let mut count = 0;
        for token in tokens(&line[name.len()..]) {
            if count == args.len() {
                return Err(ProtocolError::InvalidArguments(name));
            }
            args[count] = token;
            count += 1;
        }
        let tokens = &args[..count];

        // PUB <subject> [reply] <size>, HPUB <subject> [reply] <header size> <total size>
        let fixed = if with_headers { 3 } else { 2 };
        let has_reply = match tokens.len() {
            n if n == fixed => false,
            n if n == fixed + 1 => true,
            _ => return Err(ProtocolError::InvalidArguments(name)),
        };
        let sizes = &tokens[tokens.len() - (fixed - 1)..];
        let total =
            parse_size(sizes[sizes.len() - 1]).ok_or(ProtocolError::InvalidArguments(name))?;
        let header_len = if with_headers {
            let len = parse_size(sizes[0]).ok_or(ProtocolError::InvalidArguments(name))?;
            if len > total {
                return Err(ProtocolError::InvalidArguments(name));
            }
            Some(len)
        } else {
            None
        };
        if total > self.max_payload {
            return Err(ProtocolError::PayloadTooLarge);
        }
        // Token positions are needed as offsets into the frozen frame,
        // so payload and subjects share one allocation without copying.
        let subject_range = range_of(buf, tokens[0]);
        let reply_range = has_reply.then(|| range_of(buf, tokens[1]));

        let frame_len = line_len + total + 2;
        if buf.len() < frame_len {
            buf.reserve((frame_len - buf.len()).min(MAX_PREALLOCATE));
            return Ok(None);
        }
        if &buf[line_len + total..frame_len] != b"\r\n" {
            return Err(ProtocolError::InvalidArguments(name));
        }

        // A message that is small next to the read buffer is copied out of
        // it, so that the queued message does not keep the whole buffer
        // alive and the buffer can be reused for the next read. A large one
        // fills most of the buffer anyway and is taken without copying.
        let frame = if frame_len * 2 < buf.capacity() {
            let frame = Bytes::copy_from_slice(&buf[..frame_len]);
            buf.advance(frame_len);
            frame
        } else {
            buf.split_to(frame_len).freeze()
        };
        let body = frame.slice(line_len..line_len + total);

        let subject = frame.slice(subject_range);
        let reply = reply_range.map(|r| frame.slice(r));
        if !is_valid_publish_subject(&subject)
            || reply.as_ref().is_some_and(|r| !is_valid_publish_subject(r))
        {
            let error = ProtocolError::InvalidPublishSubject;
            return Ok(Some(ClientOp::Invalid(error)));
        }
        let (headers, payload) = match header_len {
            Some(len) => (Some(body.slice(..len)), body.slice(len..)),
            None => (None, body),
        };
        Ok(Some(ClientOp::Pub(Message {
            subject,
            reply,
            headers,
            payload,
        })))
    }
}

fn parse_control(frame: &Bytes, op_len: usize) -> Result<ClientOp, ProtocolError> {
    let line = trim_cr(frame.strip_suffix(b"\n").unwrap_or(frame));
    let op = line[..op_len].to_ascii_uppercase();
    let rest = &line[op_len..];
    let slice = |token: &[u8]| frame.slice(range_of(frame, token));
    let tokens: Vec<&[u8]> = tokens(rest).collect();

    match op.as_slice() {
        b"PING" => Ok(ClientOp::Ping),
        b"PONG" => Ok(ClientOp::Pong),
        b"CONNECT" => serde_json::from_slice(rest.trim_ascii())
            .map(ClientOp::Connect)
            .map_err(|e| ProtocolError::InvalidConnect(e.to_string())),
        b"SUB" => {
            let (subject, queue, sid) = match tokens.as_slice() {
                [subject, sid] => (slice(subject), None, slice(sid)),
                [subject, queue, sid] => (slice(subject), Some(slice(queue)), slice(sid)),
                _ => return Err(ProtocolError::InvalidArguments("SUB")),
            };
            if !is_valid_subscribe_subject(&subject) {
                return Ok(ClientOp::Invalid(ProtocolError::InvalidSubject));
            }
            Ok(ClientOp::Sub {
                subject,
                queue,
                sid,
            })
        }
        b"UNSUB" => match tokens.as_slice() {
            [sid] => Ok(ClientOp::Unsub {
                sid: slice(sid),
                max: None,
            }),
            [sid, max] => {
                let max = parse_size(max).ok_or(ProtocolError::InvalidArguments("UNSUB"))?;
                Ok(ClientOp::Unsub {
                    sid: slice(sid),
                    max: Some(max as u64),
                })
            }
            _ => Err(ProtocolError::InvalidArguments("UNSUB")),
        },
        _ => Err(ProtocolError::UnknownOperation),
    }
}

/// Appends a `MSG` or `HMSG` for one subscriber to `out`. A client that did
/// not ask for `headers` gets the message without them, as from nats-server.
pub(crate) fn encode_msg(out: &mut BytesMut, msg: &Message, sid: &[u8], headers: bool) {
    let payload_len = msg.payload.len();
    let headers = msg.headers.as_ref().filter(|_| headers);
    match headers {
        Some(_) => out.put_slice(b"HMSG "),
        None => out.put_slice(b"MSG "),
    }
    out.put_slice(&msg.subject);
    out.put_u8(b' ');
    out.put_slice(sid);
    if let Some(reply) = &msg.reply {
        out.put_u8(b' ');
        out.put_slice(reply);
    }
    match headers {
        Some(headers) => {
            put_decimal(out, headers.len());
            put_decimal(out, headers.len() + payload_len);
            out.put_slice(b"\r\n");
            out.put_slice(headers);
        }
        None => {
            put_decimal(out, payload_len);
            out.put_slice(b"\r\n");
        }
    }
    out.put_slice(&msg.payload);
    out.put_slice(b"\r\n");
}

fn put_decimal(out: &mut BytesMut, n: usize) {
    out.put_u8(b' ');
    let mut digits = [0u8; 20];
    let mut start = digits.len();
    let mut n = n;
    loop {
        start -= 1;
        digits[start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.put_slice(&digits[start..]);
}

/// Tokens a subject can have. nats-server has no limit but the length of a
/// line. MQTT topics have fewer levels ([crate::mqtt]), which leaves room for
/// the prefix of a JetStream API subject that ends in a filter.
pub(crate) const MAX_TOKENS: usize = 256;

/// Checks a subject that messages are published to: non-empty tokens
///
/// Like nats-server outside pedantic mode, wildcard characters are allowed:
/// JetStream clients publish API requests such as
/// `$JS.API.CONSUMER.CREATE.<stream>.<consumer>.<filter>` whose filter part
/// may hold `*` or `>`.
pub(crate) fn is_valid_publish_subject(subject: &[u8]) -> bool {
    is_valid_subject(subject)
}

/// Whether a client may not have responses sent to `reply`: they would reach
/// JetStream, the acknowledgements of MQTT publishes, or the requester of
/// another account in the name of whoever responds
pub(crate) fn is_reserved_reply(reply: &[u8]) -> bool {
    reply.starts_with(b"$JS.") || reply.starts_with(b"_R_.") || is_internal(reply)
}

/// Whether only the broker itself publishes to `subject`
pub(crate) fn is_internal(subject: &[u8]) -> bool {
    subject.starts_with(b"$MQTT.")
}

/// Checks a subscription subject: `*` matches one token, `>` the rest and must come last
pub(crate) fn is_valid_subscribe_subject(subject: &[u8]) -> bool {
    if !is_valid_subject(subject) {
        return false;
    }
    let mut tokens = subject.split(|b| *b == b'.').peekable();
    while let Some(token) = tokens.next() {
        if token == b">" && tokens.peek().is_some() {
            return false;
        }
    }
    true
}

fn is_valid_subject(subject: &[u8]) -> bool {
    !subject.is_empty()
        && subject.split(|b| *b == b'.').all(|t| !t.is_empty())
        && subject.iter().filter(|b| **b == b'.').count() < MAX_TOKENS
        && !subject.iter().any(|b| b.is_ascii_whitespace())
}

fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn split_op(line: &[u8]) -> (&[u8], &[u8]) {
    let end = line
        .iter()
        .position(|b| *b == b' ' || *b == b'\t')
        .unwrap_or(line.len());
    line.split_at(end)
}

fn tokens(args: &[u8]) -> impl Iterator<Item = &[u8]> {
    args.split(|b| *b == b' ' || *b == b'\t')
        .filter(|t| !t.is_empty())
}

fn parse_size(token: &[u8]) -> Option<usize> {
    std::str::from_utf8(token).ok()?.parse().ok()
}

/// Position of `token`, a sub-slice of `whole`, as a range into `whole`
fn range_of(whole: &[u8], token: &[u8]) -> std::ops::Range<usize> {
    let start = token.as_ptr() as usize - whole.as_ptr() as usize;
    start..start + token.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn parses_a_publish_split_across_reads() {
        let parser = parser();
        let mut buf = BytesMut::from(&b"PUB dev.1.temp 4\r\n21."[..]);
        assert_eq!(parser.parse(&mut buf), Ok(None));

        buf.extend_from_slice(b"5\r\nPING\r\n");
        let op = parser.parse(&mut buf).unwrap().unwrap();
        assert_eq!(
            op,
            ClientOp::Pub(Message {
                subject: Bytes::from_static(b"dev.1.temp"),
                reply: None,
                headers: None,
                payload: Bytes::from_static(b"21.5"),
            })
        );
        assert_eq!(parser.parse(&mut buf), Ok(Some(ClientOp::Ping)));
        assert!(buf.is_empty());
    }

    #[test]
    fn parses_a_publish_with_reply_and_headers() {
        let mut buf = BytesMut::from(&b"HPUB svc _INBOX.1 12 14\r\nNATS/1.0\r\n\r\nhi\r\n"[..]);
        let Some(ClientOp::Pub(msg)) = parser().parse(&mut buf).unwrap() else {
            panic!("expected a publish");
        };
        assert_eq!(msg.reply.as_deref(), Some(&b"_INBOX.1"[..]));
        assert_eq!(msg.headers.as_deref(), Some(&b"NATS/1.0\r\n\r\n"[..]));
        assert_eq!(&msg.payload[..], b"hi");
    }

    #[test]
    fn parses_subscriptions_with_and_without_queue_group() {
        let mut buf = BytesMut::from(&b"sub a.* 1\r\nSUB a.> workers 2\r\nUNSUB 1 5\r\n"[..]);
        let parser = parser();
        assert_eq!(
            parser.parse(&mut buf).unwrap(),
            Some(ClientOp::Sub {
                subject: Bytes::from_static(b"a.*"),
                queue: None,
                sid: Bytes::from_static(b"1"),
            })
        );
        assert_eq!(
            parser.parse(&mut buf).unwrap(),
            Some(ClientOp::Sub {
                subject: Bytes::from_static(b"a.>"),
                queue: Some(Bytes::from_static(b"workers")),
                sid: Bytes::from_static(b"2"),
            })
        );
        assert_eq!(
            parser.parse(&mut buf).unwrap(),
            Some(ClientOp::Unsub {
                sid: Bytes::from_static(b"1"),
                max: Some(5),
            })
        );
    }

    #[test]
    fn accepts_wildcard_characters_in_publish_subjects_like_nats_server() {
        let mut buf = BytesMut::from(&b"PUB $JS.API.CONSUMER.CREATE.S.c.s.> 0\r\n\r\n"[..]);
        assert!(matches!(
            parser().parse(&mut buf),
            Ok(Some(ClientOp::Pub(_)))
        ));
    }

    #[test]
    fn rejects_empty_tokens_in_subjects_and_goes_on() {
        let mut buf = BytesMut::from(&b"PUB a..b 0\r\n\r\nSUB a. 1\r\nPING\r\n"[..]);
        for want in [
            ClientOp::Invalid(ProtocolError::InvalidPublishSubject),
            ClientOp::Invalid(ProtocolError::InvalidSubject),
            ClientOp::Ping,
        ] {
            assert_eq!(parser().parse(&mut buf), Ok(Some(want)));
        }
    }

    #[test]
    fn rejects_payloads_above_the_limit_before_they_arrive() {
        let mut buf = BytesMut::from(&b"PUB a 2000000\r\n"[..]);
        assert_eq!(
            parser().parse(&mut buf),
            Err(ProtocolError::PayloadTooLarge)
        );
    }

    #[test]
    fn a_claimed_size_does_not_allocate_before_the_bytes_arrive() {
        // Found by fuzzing: a short PUB line reserved the whole payload size.
        let parser = Parser {
            max_payload: 268_435_455,
        };
        let mut buf = BytesMut::from(&b"PUB a 268435455\r\n"[..]);
        assert_eq!(parser.parse(&mut buf), Ok(None));
        assert!(buf.capacity() <= 128 * 1024, "{} bytes", buf.capacity());
    }

    #[test]
    fn rejects_an_overlong_control_line() {
        let mut buf = BytesMut::from(vec![b'A'; MAX_CONTROL_LINE + 1].as_slice());
        assert_eq!(
            parser().parse(&mut buf),
            Err(ProtocolError::ControlLineTooLong)
        );
    }

    #[test]
    fn rejects_full_wildcard_that_is_not_last() {
        assert!(!is_valid_subscribe_subject(b"a.>.b"));
        assert!(is_valid_subscribe_subject(b"a.*.b.>"));
        assert!(!is_valid_subscribe_subject(b"a..b"));
        let long = |tokens: usize| vec!["a"; tokens].join(".");
        assert!(is_valid_subscribe_subject(long(MAX_TOKENS).as_bytes()));
        assert!(!is_valid_subscribe_subject(long(MAX_TOKENS + 1).as_bytes()));
        assert!(!is_valid_publish_subject(long(MAX_TOKENS + 1).as_bytes()));
    }

    #[test]
    fn connect_defaults_to_echo() {
        let mut buf = BytesMut::from(&b"CONNECT {\"verbose\":false,\"headers\":true}\r\n"[..]);
        let Some(ClientOp::Connect(opts)) = parser().parse(&mut buf).unwrap() else {
            panic!("expected CONNECT");
        };
        assert!(opts.echo);
        assert!(opts.headers);
    }

    #[test]
    fn encodes_messages_with_headers() {
        let msg = Message {
            subject: Bytes::from_static(b"a"),
            reply: Some(Bytes::from_static(b"r")),
            headers: Some(Bytes::from_static(b"NATS/1.0\r\n\r\n")),
            payload: Bytes::from_static(b"xy"),
        };
        let mut out = BytesMut::new();
        encode_msg(&mut out, &msg, b"7", true);
        assert_eq!(&out[..], b"HMSG a 7 r 12 14\r\nNATS/1.0\r\n\r\nxy\r\n");
        // for a client that takes them
        out.clear();
        encode_msg(&mut out, &msg, b"7", false);
        assert_eq!(&out[..], b"MSG a 7 r 2\r\nxy\r\n");
    }

    #[test]
    fn operations_are_case_insensitive() {
        let parser = parser();
        let mut buf = BytesMut::from(
            &b"pub a 1\r\nx\r\nHpUb b 12 13\r\nNATS/1.0\r\n\r\ny\r\nsub a 1\r\nPiNg\r\n"[..],
        );
        assert!(matches!(parser.parse(&mut buf), Ok(Some(ClientOp::Pub(_)))));
        assert!(
            matches!(parser.parse(&mut buf), Ok(Some(ClientOp::Pub(m))) if m.headers.is_some())
        );
        assert!(matches!(
            parser.parse(&mut buf),
            Ok(Some(ClientOp::Sub { .. }))
        ));
        assert_eq!(parser.parse(&mut buf), Ok(Some(ClientOp::Ping)));
        assert!(buf.is_empty());
    }

    #[test]
    fn rejects_a_publish_with_too_many_arguments() {
        let mut buf = BytesMut::from(&b"PUB a b c d e 1\r\nx\r\n"[..]);
        assert_eq!(
            parser().parse(&mut buf),
            Err(ProtocolError::InvalidArguments("PUB"))
        );
    }

    /// Whether `part` lies inside the memory of `whole`
    fn inside(part: &[u8], whole: std::ops::Range<usize>) -> bool {
        whole.contains(&(part.as_ptr() as usize))
    }

    #[test]
    fn a_small_message_does_not_keep_the_read_buffer_alive() {
        let mut buf = BytesMut::with_capacity(64 * 1024);
        buf.extend_from_slice(b"PUB a 5\r\nhello\r\nSUB b 1\r\n");
        let memory = buf.as_ptr() as usize..buf.as_ptr() as usize + buf.capacity();

        let Some(ClientOp::Pub(msg)) = parser().parse(&mut buf).unwrap() else {
            panic!("expected PUB");
        };
        let Some(ClientOp::Sub { subject, sid, .. }) = parser().parse(&mut buf).unwrap() else {
            panic!("expected SUB");
        };

        assert_eq!(&msg.payload[..], b"hello");
        for part in [&msg.subject[..], &msg.payload[..], &subject[..], &sid[..]] {
            assert!(!inside(part, memory.clone()), "points into the read buffer");
        }
    }

    #[test]
    fn a_message_filling_most_of_the_buffer_is_not_copied() {
        let payload = vec![b'x'; 3000];
        let mut buf = BytesMut::with_capacity(4096);
        buf.extend_from_slice(b"PUB a 3000\r\n");
        buf.extend_from_slice(&payload);
        buf.extend_from_slice(b"\r\n");
        let memory = buf.as_ptr() as usize..buf.as_ptr() as usize + buf.capacity();

        let Some(ClientOp::Pub(msg)) = parser().parse(&mut buf).unwrap() else {
            panic!("expected PUB");
        };

        assert_eq!(msg.payload, payload);
        assert!(inside(&msg.payload, memory));
    }

    #[test]
    fn encodes_sizes_as_decimals() {
        for n in [0, 7, 10, 99, 128, 65_536, usize::MAX] {
            let mut out = BytesMut::new();
            put_decimal(&mut out, n);
            assert_eq!(out, format!(" {n}").as_bytes());
        }
    }

    fn parser() -> Parser {
        Parser {
            max_payload: 1024 * 1024,
        }
    }
}
