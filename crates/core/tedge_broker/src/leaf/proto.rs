//! The leafnode protocol, as a leaf speaks it to its hub
//!
//! After the hub's `INFO` and the leaf's `CONNECT`, each side tells the other
//! which subjects it wants with `LS+ <subject> [<queue> <weight>]` and
//! `LS- <subject> [<queue>]`, and sends messages the other side wants as
//! `LMSG <subject> [<reply>] <size>`, or `HMSG ... <header size> <total size>`
//! with headers. When the message is for queue groups, the reply is
//! preceded by `+`, or replaced by `|` without a reply, and the queue names
//! follow: `LMSG <subject> + <reply> <q1> <q2> <size>`. A JetStream delivery,
//! whose subject differs from the subject it is routed on, carries the
//! subject after an `@` in the reply: `LMSG <inbox> <ack reply>@<subject> <size>`.

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

/// The longest control line accepted from the hub (INFO can be long)
const MAX_CONTROL_LINE: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HubOp {
    Info(Bytes),
    Ping,
    Pong,
    Ok,
    Err(String),
    Sub {
        subject: Bytes,
        queue: Option<(Bytes, u32)>,
    },
    Unsub {
        subject: Bytes,
        queue: Option<Bytes>,
    },
    Msg(LeafMsg),
}

/// A message from the hub
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LeafMsg {
    /// The subject it is routed on
    pub route: Bytes,
    /// The subject subscribers see, when it differs from `route`
    pub subject: Option<Bytes>,
    pub reply: Option<Bytes>,
    /// Queue groups to deliver it to; none means plain subscribers only
    pub queues: Vec<Bytes>,
    pub headers: Option<Bytes>,
    pub payload: Bytes,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ProtoError {
    #[error("leafnode protocol error: {0}")]
    Invalid(String),

    #[error("message of {0} bytes is larger than the {1} bytes allowed")]
    TooLarge(usize, usize),
}

fn invalid(line: &[u8]) -> ProtoError {
    ProtoError::Invalid(String::from_utf8_lossy(&line[..line.len().min(256)]).into_owned())
}

/// Parses one operation from the start of `buf`, if it holds a whole one
pub(crate) fn parse(buf: &mut BytesMut, max_payload: usize) -> Result<Option<HubOp>, ProtoError> {
    let Some(end) = buf.windows(2).position(|w| w == b"\r\n") else {
        if buf.len() > MAX_CONTROL_LINE {
            return Err(ProtoError::Invalid("control line too long".into()));
        }
        return Ok(None);
    };
    let line = &buf[..end];
    let (op, rest) = match line.iter().position(|b| *b == b' ' || *b == b'\t') {
        Some(i) => (&line[..i], trim(&line[i + 1..])),
        None => (line, &[][..]),
    };
    let op = op.to_ascii_uppercase();
    let args: Vec<&[u8]> = rest
        .split(|b| *b == b' ' || *b == b'\t')
        .filter(|a| !a.is_empty())
        .collect();

    let parsed = match op.as_slice() {
        b"LMSG" | b"HMSG" => {
            let msg = parse_msg_args(&args, op[0] == b'H').ok_or_else(|| invalid(line))?;
            let (route, reply, queues, header_size, total) = msg;
            if total > max_payload {
                return Err(ProtoError::TooLarge(total, max_payload));
            }
            let needed = end + 2 + total + 2;
            if buf.len() < needed {
                buf.reserve(needed - buf.len());
                return Ok(None);
            }
            let route = Bytes::copy_from_slice(route);
            let mut reply = reply.map(Bytes::copy_from_slice);
            let queues = queues.iter().map(|q| Bytes::copy_from_slice(q)).collect();
            buf.advance(end + 2);
            let mut body = buf.split_to(total).freeze();
            if &buf[..2] != b"\r\n" {
                return Err(ProtoError::Invalid("message not followed by CRLF".into()));
            }
            buf.advance(2);
            let headers = header_size.map(|size| body.split_to(size));
            // `<reply>@<subject>`: a delivery whose subject is not its route
            let mut subject = None;
            if let Some(r) = &reply {
                if let Some(at) = r.iter().position(|b| *b == b'@') {
                    subject = Some(r.slice(at + 1..));
                    reply = Some(r.slice(..at)).filter(|r| !r.is_empty());
                }
            }
            return Ok(Some(HubOp::Msg(LeafMsg {
                route,
                subject,
                reply,
                queues,
                headers,
                payload: body,
            })));
        }
        b"LS+" => match args.as_slice() {
            [subject] => HubOp::Sub {
                subject: Bytes::copy_from_slice(subject),
                queue: None,
            },
            [subject, queue, weight] => HubOp::Sub {
                subject: Bytes::copy_from_slice(subject),
                queue: Some((
                    Bytes::copy_from_slice(queue),
                    number(weight).ok_or_else(|| invalid(line))? as u32,
                )),
            },
            [subject, queue] => HubOp::Sub {
                subject: Bytes::copy_from_slice(subject),
                queue: Some((Bytes::copy_from_slice(queue), 1)),
            },
            _ => return Err(invalid(line)),
        },
        b"LS-" => match args.as_slice() {
            [subject] => HubOp::Unsub {
                subject: Bytes::copy_from_slice(subject),
                queue: None,
            },
            [subject, queue] => HubOp::Unsub {
                subject: Bytes::copy_from_slice(subject),
                queue: Some(Bytes::copy_from_slice(queue)),
            },
            _ => return Err(invalid(line)),
        },
        b"INFO" => HubOp::Info(Bytes::copy_from_slice(rest)),
        b"PING" => HubOp::Ping,
        b"PONG" => HubOp::Pong,
        b"+OK" => HubOp::Ok,
        b"-ERR" => HubOp::Err(
            String::from_utf8_lossy(rest)
                .trim_matches(|c| c == '\'' || c == ' ')
                .to_string(),
        ),
        _ => return Err(invalid(line)),
    };
    buf.advance(end + 2);
    Ok(Some(parsed))
}

type MsgArgs<'a> = (
    &'a [u8],
    Option<&'a [u8]>,
    Vec<&'a [u8]>,
    Option<usize>,
    usize,
);

/// `subject [reply | + reply queues... | | queues...] [header size] size`
fn parse_msg_args<'a>(args: &[&'a [u8]], headers: bool) -> Option<MsgArgs<'a>> {
    let sizes = if headers { 2 } else { 1 };
    if args.len() < 1 + sizes {
        return None;
    }
    let (head, tail) = args.split_at(args.len() - sizes);
    let total = number(tail[sizes - 1])?;
    let header_size = if headers {
        let size = number(tail[0])?;
        if size > total {
            return None;
        }
        Some(size)
    } else {
        None
    };
    let subject = head[0];
    let (reply, queues) = match &head[1..] {
        [] => (None, Vec::new()),
        [reply] => (Some(*reply), Vec::new()),
        [b"+", reply, queues @ ..] => (Some(*reply), queues.to_vec()),
        [b"|", queues @ ..] => (None, queues.to_vec()),
        _ => return None,
    };
    Some((subject, reply, queues, header_size, total))
}

fn number(digits: &[u8]) -> Option<usize> {
    if digits.is_empty() || digits.len() > 12 {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn trim(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |e| e + 1);
    &s[start..end]
}

/// Appends `LS+ subject [queue weight]`
pub(crate) fn encode_sub(out: &mut BytesMut, subject: &[u8], queue: Option<(&[u8], u32)>) {
    out.put_slice(b"LS+ ");
    out.put_slice(subject);
    if let Some((queue, weight)) = queue {
        out.put_u8(b' ');
        out.put_slice(queue);
        out.put_slice(format!(" {weight}").as_bytes());
    }
    out.put_slice(b"\r\n");
}

/// Appends `LS- subject [queue]`
pub(crate) fn encode_unsub(out: &mut BytesMut, subject: &[u8], queue: Option<&[u8]>) {
    out.put_slice(b"LS- ");
    out.put_slice(subject);
    if let Some(queue) = queue {
        out.put_u8(b' ');
        out.put_slice(queue);
    }
    out.put_slice(b"\r\n");
}

/// Appends a message for the hub, routed on `route`; `subject` is the
/// message's own subject, sent after the reply when it differs
pub(crate) fn encode_msg(
    out: &mut BytesMut,
    route: &[u8],
    subject: &[u8],
    reply: Option<&[u8]>,
    queues: &[Bytes],
    headers: Option<&[u8]>,
    payload: &[u8],
) {
    out.put_slice(if headers.is_some() {
        b"HMSG "
    } else {
        b"LMSG "
    });
    out.put_slice(route);
    out.put_u8(b' ');
    let original = (route != subject).then_some(subject);
    let has_reply = reply.is_some() || original.is_some();
    if !queues.is_empty() {
        out.put_slice(if has_reply { b"+ " } else { b"| " });
    }
    if has_reply {
        out.put_slice(reply.unwrap_or_default());
        if let Some(subject) = original {
            out.put_u8(b'@');
            out.put_slice(subject);
        }
        out.put_u8(b' ');
    }
    for queue in queues {
        out.put_slice(queue);
        out.put_u8(b' ');
    }
    let header_len = headers.map_or(0, <[u8]>::len);
    if headers.is_some() {
        out.put_slice(format!("{header_len} ").as_bytes());
    }
    out.put_slice(format!("{}\r\n", header_len + payload.len()).as_bytes());
    if let Some(headers) = headers {
        out.put_slice(headers);
    }
    out.put_slice(payload);
    out.put_slice(b"\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn parse_all(input: &[u8]) -> Vec<HubOp> {
        let mut buf = BytesMut::from(input);
        let mut ops = Vec::new();
        while let Some(op) = parse(&mut buf, 1024).unwrap() {
            ops.push(op);
        }
        assert!(buf.is_empty(), "left over: {buf:?}");
        ops
    }

    fn msg(route: &str, reply: Option<&str>, queues: &[&str], payload: &str) -> HubOp {
        HubOp::Msg(LeafMsg {
            route: Bytes::copy_from_slice(route.as_bytes()),
            subject: None,
            reply: reply.map(|r| Bytes::copy_from_slice(r.as_bytes())),
            queues: queues
                .iter()
                .map(|q| Bytes::copy_from_slice(q.as_bytes()))
                .collect(),
            headers: None,
            payload: Bytes::copy_from_slice(payload.as_bytes()),
        })
    }

    #[test]
    fn parses_what_nats_server_sends_to_a_leaf() {
        // As captured from nats-server 2.15.3
        let ops = parse_all(
            b"LS+ foo.>\r\nLS+ foo.> q1 1\r\nLS+ bar qq 2\r\nLS- foo.> q1\r\nLS- foo.>\r\n\
LMSG bar + _INBOX.x qq 3\r\nabc\r\nLMSG _INBOX.x 1\r\nz\r\nLMSG a | q1 q2 0\r\n\r\n\
LMSG a r 2\r\nhi\r\nPING\r\nPONG\r\n-ERR 'Authorization Violation'\r\n",
        );
        let b = |s: &str| Bytes::copy_from_slice(s.as_bytes());
        assert_eq!(
            ops,
            vec![
                HubOp::Sub {
                    subject: b("foo.>"),
                    queue: None
                },
                HubOp::Sub {
                    subject: b("foo.>"),
                    queue: Some((b("q1"), 1))
                },
                HubOp::Sub {
                    subject: b("bar"),
                    queue: Some((b("qq"), 2))
                },
                HubOp::Unsub {
                    subject: b("foo.>"),
                    queue: Some(b("q1"))
                },
                HubOp::Unsub {
                    subject: b("foo.>"),
                    queue: None
                },
                msg("bar", Some("_INBOX.x"), &["qq"], "abc"),
                msg("_INBOX.x", None, &[], "z"),
                msg("a", None, &["q1", "q2"], ""),
                msg("a", Some("r"), &[], "hi"),
                HubOp::Ping,
                HubOp::Pong,
                HubOp::Err("Authorization Violation".into()),
            ]
        );
    }

    #[test]
    fn parses_headers_and_the_subject_of_a_jetstream_delivery() {
        let ops = parse_all(
            b"HMSG bar | qq 12 15\r\nNATS/1.0\r\n\r\nabc\r\nLMSG _INBOX.b.2 $JS.ACK.DEV.C1.1.1.1.17.0@dev.m.1 3\r\nxyz\r\n",
        );
        assert_eq!(
            ops,
            vec![
                HubOp::Msg(LeafMsg {
                    route: Bytes::from_static(b"bar"),
                    subject: None,
                    reply: None,
                    queues: vec![Bytes::from_static(b"qq")],
                    headers: Some(Bytes::from_static(b"NATS/1.0\r\n\r\n")),
                    payload: Bytes::from_static(b"abc"),
                }),
                HubOp::Msg(LeafMsg {
                    route: Bytes::from_static(b"_INBOX.b.2"),
                    subject: Some(Bytes::from_static(b"dev.m.1")),
                    reply: Some(Bytes::from_static(b"$JS.ACK.DEV.C1.1.1.1.17.0")),
                    queues: vec![],
                    headers: None,
                    payload: Bytes::from_static(b"xyz"),
                }),
            ]
        );
    }

    #[test]
    fn waits_for_a_whole_message() {
        let mut buf = BytesMut::from(&b"LMSG a 5\r\nhel"[..]);
        assert_eq!(parse(&mut buf, 1024).unwrap(), None);
        buf.extend_from_slice(b"lo\r\nPI");
        assert_eq!(
            parse(&mut buf, 1024).unwrap(),
            Some(msg("a", None, &[], "hello"))
        );
        assert_eq!(parse(&mut buf, 1024).unwrap(), None);
        buf.extend_from_slice(b"NG\r\n");
        assert_eq!(parse(&mut buf, 1024).unwrap(), Some(HubOp::Ping));
    }

    #[test]
    fn rejects_malformed_operations() {
        for input in [
            &b"LMSG a\r\n"[..],
            b"LMSG a b c d 1\r\nx\r\n",
            b"HMSG a 5 3\r\nabc\r\n",
            b"LS+ a q notanumber\r\n",
            b"LS+\r\n",
            b"WHAT\r\n",
            b"LMSG a 1\r\nxy\r\n",
        ] {
            let mut buf = BytesMut::from(input);
            assert!(parse(&mut buf, 1024).is_err(), "accepted {input:?}");
        }
        let mut buf = BytesMut::from(&b"LMSG a 2000\r\n"[..]);
        assert_eq!(parse(&mut buf, 1024), Err(ProtoError::TooLarge(2000, 1024)));
    }

    #[test]
    fn encodes_as_nats_server_does() {
        let mut out = BytesMut::new();
        encode_sub(&mut out, b"bar", None);
        encode_sub(&mut out, b"bar", Some((b"qq", 2)));
        encode_unsub(&mut out, b"bar", Some(b"qq"));
        encode_msg(
            &mut out,
            b"foo.a",
            b"foo.a",
            Some(b"rep"),
            &[Bytes::from_static(b"q1")],
            None,
            b"hi",
        );
        encode_msg(
            &mut out,
            b"foo.b",
            b"foo.b",
            None,
            &[Bytes::from_static(b"q1")],
            Some(b"NATS/1.0\r\n\r\n"),
            b"hi",
        );
        encode_msg(&mut out, b"x", b"x", None, &[], None, b"");
        encode_msg(
            &mut out,
            b"_INBOX.b.2",
            b"dev.m.1",
            Some(b"$JS.ACK.D.C.1"),
            &[],
            None,
            b"xyz",
        );
        assert_eq!(
            String::from_utf8(out.to_vec()).unwrap(),
            "LS+ bar\r\nLS+ bar qq 2\r\nLS- bar qq\r\n\
LMSG foo.a + rep q1 2\r\nhi\r\nHMSG foo.b | q1 12 14\r\nNATS/1.0\r\n\r\nhi\r\nLMSG x 0\r\n\r\n\
LMSG _INBOX.b.2 $JS.ACK.D.C.1@dev.m.1 3\r\nxyz\r\n"
        );
    }

    #[test]
    fn what_is_encoded_parses_back() {
        let mut out = BytesMut::new();
        encode_msg(
            &mut out,
            b"r",
            b"s",
            Some(b"rep"),
            &[Bytes::from_static(b"q")],
            Some(b"NATS/1.0\r\n\r\n"),
            b"data",
        );
        let op = parse(&mut out, 1024).unwrap().unwrap();
        assert_eq!(
            op,
            HubOp::Msg(LeafMsg {
                route: Bytes::from_static(b"r"),
                subject: Some(Bytes::from_static(b"s")),
                reply: Some(Bytes::from_static(b"rep")),
                queues: vec![Bytes::from_static(b"q")],
                headers: Some(Bytes::from_static(b"NATS/1.0\r\n\r\n")),
                payload: Bytes::from_static(b"data"),
            })
        );
    }
}
