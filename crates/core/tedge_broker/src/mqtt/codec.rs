//! MQTT 5.0, 3.1.1 and 3.1 packets, parsed from and written to byte buffers
//!
//! Packets are read for the protocol level of the connection (given by its
//! CONNECT) and written for it: an MQTT 5 reason code becomes the closest
//! MQTT 3.1.1 return code, and properties are left out for older clients.

use crate::security::Secret;
use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

/// Protocol levels
pub(crate) const MQTT_3_1: u8 = 3;
pub(crate) const MQTT_3_1_1: u8 = 4;
pub(crate) const MQTT_5: u8 = 5;

/// MQTT 5 reason codes; see [v3_connack_code] for CONNACK in MQTT 3.1.1
pub(crate) mod reason {
    pub const SUCCESS: u8 = 0x00;
    pub const NO_MATCHING_SUBSCRIBERS: u8 = 0x10;
    pub const NO_SUBSCRIPTION_EXISTED: u8 = 0x11;
    pub const UNSPECIFIED_ERROR: u8 = 0x80;
    pub const MALFORMED_PACKET: u8 = 0x81;
    pub const PROTOCOL_ERROR: u8 = 0x82;
    pub const UNSUPPORTED_PROTOCOL_VERSION: u8 = 0x84;
    pub const CLIENT_ID_NOT_VALID: u8 = 0x85;
    pub const BAD_USER_NAME_OR_PASSWORD: u8 = 0x86;
    pub const NOT_AUTHORIZED: u8 = 0x87;
    pub const SERVER_UNAVAILABLE: u8 = 0x88;
    pub const SERVER_SHUTTING_DOWN: u8 = 0x8B;
    pub const BAD_AUTHENTICATION_METHOD: u8 = 0x8C;
    pub const KEEP_ALIVE_TIMEOUT: u8 = 0x8D;
    pub const SESSION_TAKEN_OVER: u8 = 0x8E;
    pub const TOPIC_FILTER_INVALID: u8 = 0x8F;
    pub const TOPIC_NAME_INVALID: u8 = 0x90;
    pub const PACKET_ID_NOT_FOUND: u8 = 0x92;
    pub const TOPIC_ALIAS_INVALID: u8 = 0x94;
    pub const PACKET_TOO_LARGE: u8 = 0x95;
    pub const QUOTA_EXCEEDED: u8 = 0x97;
}

/// SUBACK failure in MQTT 3.1.1
pub(crate) const SUBACK_FAILURE: u8 = 0x80;

/// The largest packet the protocol allows: a fixed header of 5 bytes and the
/// largest remaining length
pub(crate) const PROTOCOL_MAX_PACKET: usize = 5 + 268_435_455;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Packet {
    Connect(Box<Connect>),
    Publish(Publish),
    PubAck(Ack),
    PubRec(Ack),
    PubRel(Ack),
    PubComp(Ack),
    Subscribe(Subscribe),
    Unsubscribe { pid: u16, filters: Vec<Bytes> },
    PingReq,
    Disconnect(Disconnect),
    Auth,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Connect {
    /// 3 for MQTT 3.1, 4 for 3.1.1, 5 for 5.0; 0 for anything else, which is refused
    pub level: u8,
    pub client_id: String,
    /// Clean Session (3.1.1) or Clean Start (5)
    pub clean_start: bool,
    pub keep_alive: u16,
    pub will: Option<Publish>,
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub props: Properties,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Publish {
    /// Empty when a topic alias stands for it
    pub topic: Bytes,
    pub payload: Bytes,
    pub qos: u8,
    pub retain: bool,
    pub dup: bool,
    /// Packet identifier; 0 for QoS 0
    pub pid: u16,
    /// MQTT 5 properties; `None` when there are none, so that most
    /// publishes need no allocation for them
    pub props: Option<Box<Properties>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ack {
    pub pid: u16,
    pub reason: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Subscribe {
    pub pid: u16,
    pub filters: Vec<SubscribeFilter>,
    /// Subscription Identifier, MQTT 5
    pub id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubscribeFilter {
    pub filter: Bytes,
    pub qos: u8,
    pub no_local: bool,
    pub retain_as_published: bool,
    /// 0: send retained messages at subscribe, 1: only for a new
    /// subscription, 2: never
    pub retain_handling: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Disconnect {
    pub reason: u8,
    pub session_expiry: Option<u32>,
}

/// MQTT 5 properties; each packet type allows some of them
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Properties {
    pub payload_format: Option<u8>,
    pub message_expiry: Option<u32>,
    pub content_type: Option<Bytes>,
    pub response_topic: Option<Bytes>,
    pub correlation_data: Option<Bytes>,
    pub subscription_ids: Vec<u32>,
    pub session_expiry: Option<u32>,
    pub assigned_client_id: Option<String>,
    pub server_keep_alive: Option<u16>,
    pub auth_method: Option<Bytes>,
    pub will_delay: Option<u32>,
    pub receive_maximum: Option<u16>,
    pub topic_alias_maximum: Option<u16>,
    pub topic_alias: Option<u16>,
    pub maximum_packet_size: Option<u32>,
    pub user: Vec<(Bytes, Bytes)>,
}

mod id {
    pub const PAYLOAD_FORMAT: u8 = 0x01;
    pub const MESSAGE_EXPIRY: u8 = 0x02;
    pub const CONTENT_TYPE: u8 = 0x03;
    pub const RESPONSE_TOPIC: u8 = 0x08;
    pub const CORRELATION_DATA: u8 = 0x09;
    pub const SUBSCRIPTION_ID: u8 = 0x0B;
    pub const SESSION_EXPIRY: u8 = 0x11;
    pub const ASSIGNED_CLIENT_ID: u8 = 0x12;
    pub const SERVER_KEEP_ALIVE: u8 = 0x13;
    pub const AUTH_METHOD: u8 = 0x15;
    pub const AUTH_DATA: u8 = 0x16;
    pub const REQUEST_PROBLEM_INFO: u8 = 0x17;
    pub const WILL_DELAY: u8 = 0x18;
    pub const REQUEST_RESPONSE_INFO: u8 = 0x19;
    pub const SERVER_REFERENCE: u8 = 0x1C;
    pub const REASON_STRING: u8 = 0x1F;
    pub const RECEIVE_MAXIMUM: u8 = 0x21;
    pub const TOPIC_ALIAS_MAXIMUM: u8 = 0x22;
    pub const TOPIC_ALIAS: u8 = 0x23;
    pub const USER_PROPERTY: u8 = 0x26;
    pub const MAXIMUM_PACKET_SIZE: u8 = 0x27;
}

/// The properties a client may send in each packet
const CONNECT_PROPS: &[u8] = &[
    id::SESSION_EXPIRY,
    id::AUTH_METHOD,
    id::AUTH_DATA,
    id::REQUEST_PROBLEM_INFO,
    id::REQUEST_RESPONSE_INFO,
    id::RECEIVE_MAXIMUM,
    id::TOPIC_ALIAS_MAXIMUM,
    id::USER_PROPERTY,
    id::MAXIMUM_PACKET_SIZE,
];
const WILL_PROPS: &[u8] = &[
    id::PAYLOAD_FORMAT,
    id::MESSAGE_EXPIRY,
    id::CONTENT_TYPE,
    id::RESPONSE_TOPIC,
    id::CORRELATION_DATA,
    id::WILL_DELAY,
    id::USER_PROPERTY,
];
const PUBLISH_PROPS: &[u8] = &[
    id::PAYLOAD_FORMAT,
    id::MESSAGE_EXPIRY,
    id::CONTENT_TYPE,
    id::RESPONSE_TOPIC,
    id::CORRELATION_DATA,
    id::TOPIC_ALIAS,
    id::USER_PROPERTY,
];
const ACK_PROPS: &[u8] = &[id::REASON_STRING, id::USER_PROPERTY];
const SUBSCRIBE_PROPS: &[u8] = &[id::SUBSCRIPTION_ID, id::USER_PROPERTY];
const UNSUBSCRIBE_PROPS: &[u8] = &[id::USER_PROPERTY];
const DISCONNECT_PROPS: &[u8] = &[
    id::SESSION_EXPIRY,
    id::REASON_STRING,
    id::USER_PROPERTY,
    id::SERVER_REFERENCE,
];
const AUTH_PROPS: &[u8] = &[
    id::AUTH_METHOD,
    id::AUTH_DATA,
    id::REASON_STRING,
    id::USER_PROPERTY,
];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum CodecError {
    #[error("Malformed {0} packet")]
    Malformed(&'static str),

    #[error("Protocol error in {0} packet")]
    Protocol(&'static str),

    #[error("Packet of {0} bytes exceeds the maximum size")]
    TooLarge(usize),

    #[error("Unsupported packet type {0}")]
    UnknownType(u8),

    #[error("Invalid UTF-8 in {0}")]
    Utf8(&'static str),
}

impl CodecError {
    /// The reason code of the DISCONNECT that reports it to an MQTT 5 client
    pub fn reason(&self) -> u8 {
        match self {
            CodecError::Protocol(_) => reason::PROTOCOL_ERROR,
            CodecError::TooLarge(_) => reason::PACKET_TOO_LARGE,
            _ => reason::MALFORMED_PACKET,
        }
    }
}

/// Takes one complete packet off the front of `buf`, if there is one.
/// `level` is the protocol level of the connection, 0 before its CONNECT.
pub(crate) fn decode(
    buf: &mut BytesMut,
    max_size: usize,
    level: u8,
) -> Result<Option<Packet>, CodecError> {
    let Some((len, header_len)) = remaining_length(buf)? else {
        return Ok(None);
    };
    if len > max_size {
        return Err(CodecError::TooLarge(header_len + len));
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
    let v5 = level == MQTT_5;
    // PUBREL, SUBSCRIBE and UNSUBSCRIBE have the flags 0010, PUBLISH its
    // own, every other packet 0000.
    let expected_flags = match first >> 4 {
        3 => flags,
        6 | 8 | 10 => 2,
        _ => 0,
    };
    if flags != expected_flags && (v5 || level == 0) {
        return Err(CodecError::Malformed("fixed header"));
    }
    let packet = match first >> 4 {
        1 => Packet::Connect(Box::new(connect(&mut body)?)),
        3 => {
            const P: &str = "PUBLISH";
            let qos = (flags >> 1) & 3;
            if qos == 3 {
                return Err(CodecError::Malformed(P));
            }
            let topic = utf8(string_bytes(&mut body, P)?, P)?;
            let pid = if qos > 0 { u16_of(&mut body, P)? } else { 0 };
            if qos > 0 && pid == 0 {
                return Err(CodecError::Protocol(P));
            }
            let props = if v5 {
                boxed(properties(&mut body, PUBLISH_PROPS, P)?)
            } else {
                None
            };
            if topic.is_empty() && props.as_ref().and_then(|p| p.topic_alias).is_none() {
                return Err(CodecError::Protocol(P));
            }
            Packet::Publish(Publish {
                topic,
                payload: body,
                qos,
                retain: flags & 1 == 1,
                dup: flags & 8 == 8,
                pid,
                props,
            })
        }
        4 => Packet::PubAck(ack(&mut body, v5, "PUBACK")?),
        5 => Packet::PubRec(ack(&mut body, v5, "PUBREC")?),
        6 => Packet::PubRel(ack(&mut body, v5, "PUBREL")?),
        7 => Packet::PubComp(ack(&mut body, v5, "PUBCOMP")?),
        8 => Packet::Subscribe(subscribe(&mut body, v5)?),
        10 => {
            const P: &str = "UNSUBSCRIBE";
            let pid = u16_of(&mut body, P)?;
            if v5 {
                properties(&mut body, UNSUBSCRIBE_PROPS, P)?;
            }
            let mut filters = Vec::new();
            while body.has_remaining() {
                filters.push(utf8(string_bytes(&mut body, P)?, P)?);
            }
            if filters.is_empty() && v5 {
                return Err(CodecError::Protocol(P));
            }
            Packet::Unsubscribe { pid, filters }
        }
        12 => Packet::PingReq,
        14 => {
            let mut disconnect = Disconnect::default();
            if v5 && body.has_remaining() {
                disconnect.reason = body.get_u8();
                if body.has_remaining() {
                    let props = properties(&mut body, DISCONNECT_PROPS, "DISCONNECT")?;
                    disconnect.session_expiry = props.session_expiry;
                }
            }
            Packet::Disconnect(disconnect)
        }
        15 if v5 => {
            if body.has_remaining() {
                body.get_u8();
                if body.has_remaining() {
                    properties(&mut body, AUTH_PROPS, "AUTH")?;
                }
            }
            Packet::Auth
        }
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
        clean_start: flags & 2 == 2,
        keep_alive,
        ..Connect::default()
    };
    if !matches!(
        (&protocol[..], level),
        (b"MQTT", MQTT_3_1_1) | (b"MQTT", MQTT_5) | (b"MQIsdp", MQTT_3_1)
    ) {
        // Answered with "unacceptable protocol version"; the rest may differ.
        connect.level = 0;
        return Ok(connect);
    }
    let will_qos = (flags >> 3) & 3;
    let has_will = flags & 4 == 4;
    if flags & 1 == 1 || will_qos == 3 || (!has_will && flags & 0x38 != 0) {
        return Err(CodecError::Malformed(P));
    }
    if level == MQTT_5 {
        connect.props = properties(body, CONNECT_PROPS, P)?;
    }
    connect.client_id = string(body, P)?;
    if has_will {
        let props = if level == MQTT_5 {
            boxed(properties(body, WILL_PROPS, P)?)
        } else {
            None
        };
        connect.will = Some(Publish {
            topic: utf8(string_bytes(body, P)?, P)?,
            payload: string_bytes(body, P)?,
            qos: will_qos,
            retain: flags & 0x20 == 0x20,
            dup: false,
            pid: 0,
            props,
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

fn ack(body: &mut Bytes, v5: bool, packet: &'static str) -> Result<Ack, CodecError> {
    let pid = u16_of(body, packet)?;
    let mut reason = reason::SUCCESS;
    if v5 && body.has_remaining() {
        reason = body.get_u8();
        if body.has_remaining() {
            properties(body, ACK_PROPS, packet)?;
        }
    }
    Ok(Ack { pid, reason })
}

fn subscribe(body: &mut Bytes, v5: bool) -> Result<Subscribe, CodecError> {
    const P: &str = "SUBSCRIBE";
    let pid = u16_of(body, P)?;
    let id = if v5 {
        let props = properties(body, SUBSCRIBE_PROPS, P)?;
        match props.subscription_ids[..] {
            [] => None,
            [id] => Some(id),
            _ => return Err(CodecError::Protocol(P)),
        }
    } else {
        None
    };
    let mut filters = Vec::new();
    while body.has_remaining() {
        let filter = utf8(string_bytes(body, P)?, P)?;
        if !body.has_remaining() {
            return Err(CodecError::Malformed(P));
        }
        let options = body.get_u8();
        let qos = options & 3;
        if qos == 3 || options & 0xc0 != 0 || (!v5 && options & 0xfc != 0) {
            return Err(CodecError::Malformed(P));
        }
        let retain_handling = (options >> 4) & 3;
        if retain_handling == 3 {
            return Err(CodecError::Protocol(P));
        }
        filters.push(SubscribeFilter {
            filter,
            qos,
            no_local: options & 4 == 4,
            retain_as_published: options & 8 == 8,
            retain_handling,
        });
    }
    if filters.is_empty() {
        return Err(CodecError::Protocol(P));
    }
    Ok(Subscribe { pid, filters, id })
}

fn properties(
    body: &mut Bytes,
    allowed: &[u8],
    packet: &'static str,
) -> Result<Properties, CodecError> {
    let len = variable_int(body, packet)? as usize;
    if body.remaining() < len {
        return Err(CodecError::Malformed(packet));
    }
    let mut buf = body.split_to(len);
    let mut props = Properties::default();
    let mut seen = 0u64;
    while buf.has_remaining() {
        let id = buf.get_u8();
        if !allowed.contains(&id) {
            return Err(CodecError::Protocol(packet));
        }
        if id != id::USER_PROPERTY && id != id::SUBSCRIPTION_ID {
            let bit = 1u64 << (id & 63);
            if seen & bit != 0 {
                return Err(CodecError::Protocol(packet));
            }
            seen |= bit;
        }
        let flag = |buf: &mut Bytes| -> Result<u8, CodecError> {
            match u8_of(buf, packet)? {
                v @ (0 | 1) => Ok(v),
                _ => Err(CodecError::Protocol(packet)),
            }
        };
        match id {
            id::PAYLOAD_FORMAT => props.payload_format = Some(flag(&mut buf)?),
            id::MESSAGE_EXPIRY => props.message_expiry = Some(u32_of(&mut buf, packet)?),
            id::CONTENT_TYPE => {
                props.content_type = Some(utf8(string_bytes(&mut buf, packet)?, packet)?)
            }
            id::RESPONSE_TOPIC => {
                props.response_topic = Some(utf8(string_bytes(&mut buf, packet)?, packet)?)
            }
            id::CORRELATION_DATA => props.correlation_data = Some(string_bytes(&mut buf, packet)?),
            id::SUBSCRIPTION_ID => match variable_int(&mut buf, packet)? {
                0 => return Err(CodecError::Protocol(packet)),
                id => props.subscription_ids.push(id),
            },
            id::SESSION_EXPIRY => props.session_expiry = Some(u32_of(&mut buf, packet)?),
            id::AUTH_METHOD => {
                props.auth_method = Some(utf8(string_bytes(&mut buf, packet)?, packet)?)
            }
            id::AUTH_DATA => {
                string_bytes(&mut buf, packet)?;
            }
            id::REQUEST_PROBLEM_INFO | id::REQUEST_RESPONSE_INFO => {
                flag(&mut buf)?;
            }
            id::WILL_DELAY => props.will_delay = Some(u32_of(&mut buf, packet)?),
            id::REASON_STRING | id::SERVER_REFERENCE => {
                utf8(string_bytes(&mut buf, packet)?, packet)?;
            }
            id::RECEIVE_MAXIMUM => match u16_of(&mut buf, packet)? {
                0 => return Err(CodecError::Protocol(packet)),
                n => props.receive_maximum = Some(n),
            },
            id::TOPIC_ALIAS_MAXIMUM => props.topic_alias_maximum = Some(u16_of(&mut buf, packet)?),
            id::TOPIC_ALIAS => props.topic_alias = Some(u16_of(&mut buf, packet)?),
            id::MAXIMUM_PACKET_SIZE => match u32_of(&mut buf, packet)? {
                0 => return Err(CodecError::Protocol(packet)),
                n => props.maximum_packet_size = Some(n),
            },
            id::USER_PROPERTY => {
                let name = utf8(string_bytes(&mut buf, packet)?, packet)?;
                let value = utf8(string_bytes(&mut buf, packet)?, packet)?;
                props.user.push((name, value));
            }
            _ => return Err(CodecError::Protocol(packet)),
        }
    }
    Ok(props)
}

fn boxed(props: Properties) -> Option<Box<Properties>> {
    (props != Properties::default()).then(|| Box::new(props))
}

fn variable_int(body: &mut Bytes, packet: &'static str) -> Result<u32, CodecError> {
    let mut value = 0u32;
    for i in 0..4 {
        let byte = u8_of(body, packet)?;
        value |= u32::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(CodecError::Malformed(packet))
}

fn u8_of(body: &mut Bytes, packet: &'static str) -> Result<u8, CodecError> {
    if !body.has_remaining() {
        return Err(CodecError::Malformed(packet));
    }
    Ok(body.get_u8())
}

fn u16_of(body: &mut Bytes, packet: &'static str) -> Result<u16, CodecError> {
    if body.remaining() < 2 {
        return Err(CodecError::Malformed(packet));
    }
    Ok(body.get_u16())
}

fn u32_of(body: &mut Bytes, packet: &'static str) -> Result<u32, CodecError> {
    if body.remaining() < 4 {
        return Err(CodecError::Malformed(packet));
    }
    Ok(body.get_u32())
}

fn string_bytes(body: &mut Bytes, packet: &'static str) -> Result<Bytes, CodecError> {
    let len = usize::from(u16_of(body, packet)?);
    if body.remaining() < len {
        return Err(CodecError::Malformed(packet));
    }
    Ok(body.split_to(len))
}

/// Checks that a string is UTF-8 without NUL characters, as MQTT requires
fn utf8(bytes: Bytes, packet: &'static str) -> Result<Bytes, CodecError> {
    match std::str::from_utf8(&bytes) {
        Ok(s) if !s.contains('\0') => Ok(bytes),
        _ => Err(CodecError::Utf8(packet)),
    }
}

fn string(body: &mut Bytes, packet: &'static str) -> Result<String, CodecError> {
    let bytes = utf8(string_bytes(body, packet)?, packet)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| CodecError::Utf8(packet))
}

fn put_variable_int(out: &mut BytesMut, mut len: usize) {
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

fn variable_int_len(len: usize) -> usize {
    match len {
        0..=127 => 1,
        128..=16_383 => 2,
        16_384..=2_097_151 => 3,
        _ => 4,
    }
}

fn put_string(out: &mut BytesMut, s: &[u8]) {
    out.put_u16(s.len() as u16);
    out.put_slice(s);
}

/// Properties to send; the size of the property block comes first
fn encode_properties(props: &Properties) -> BytesMut {
    let mut out = BytesMut::new();
    if let Some(v) = props.payload_format {
        out.put_slice(&[id::PAYLOAD_FORMAT, v]);
    }
    if let Some(v) = props.message_expiry {
        out.put_u8(id::MESSAGE_EXPIRY);
        out.put_u32(v);
    }
    if let Some(v) = &props.content_type {
        out.put_u8(id::CONTENT_TYPE);
        put_string(&mut out, v);
    }
    if let Some(v) = &props.response_topic {
        out.put_u8(id::RESPONSE_TOPIC);
        put_string(&mut out, v);
    }
    if let Some(v) = &props.correlation_data {
        out.put_u8(id::CORRELATION_DATA);
        put_string(&mut out, v);
    }
    for v in &props.subscription_ids {
        out.put_u8(id::SUBSCRIPTION_ID);
        put_variable_int(&mut out, *v as usize);
    }
    if let Some(v) = props.session_expiry {
        out.put_u8(id::SESSION_EXPIRY);
        out.put_u32(v);
    }
    if let Some(v) = &props.assigned_client_id {
        out.put_u8(id::ASSIGNED_CLIENT_ID);
        put_string(&mut out, v.as_bytes());
    }
    if let Some(v) = props.server_keep_alive {
        out.put_u8(id::SERVER_KEEP_ALIVE);
        out.put_u16(v);
    }
    if let Some(v) = props.receive_maximum {
        out.put_u8(id::RECEIVE_MAXIMUM);
        out.put_u16(v);
    }
    if let Some(v) = props.topic_alias_maximum {
        out.put_u8(id::TOPIC_ALIAS_MAXIMUM);
        out.put_u16(v);
    }
    if let Some(v) = props.topic_alias {
        out.put_u8(id::TOPIC_ALIAS);
        out.put_u16(v);
    }
    if let Some(v) = props.maximum_packet_size {
        out.put_u8(id::MAXIMUM_PACKET_SIZE);
        out.put_u32(v);
    }
    for (name, value) in &props.user {
        out.put_u8(id::USER_PROPERTY);
        put_string(&mut out, name);
        put_string(&mut out, value);
    }
    out
}

/// CONNACK; for MQTT 3.1.1 the reason becomes a return code
pub(crate) fn encode_connack(
    out: &mut BytesMut,
    level: u8,
    session_present: bool,
    code: u8,
    props: &Properties,
) {
    if level != MQTT_5 {
        out.put_slice(&[0x20, 2, u8::from(session_present), v3_connack_code(code)]);
        return;
    }
    let props = encode_properties(props);
    out.put_u8(0x20);
    put_variable_int(out, 2 + variable_int_len(props.len()) + props.len());
    out.put_slice(&[u8::from(session_present), code]);
    put_variable_int(out, props.len());
    out.put_slice(&props);
}

/// The MQTT 3.1.1 CONNACK return code closest to an MQTT 5 reason code
pub(crate) fn v3_connack_code(code: u8) -> u8 {
    match code {
        reason::SUCCESS => 0,
        reason::UNSUPPORTED_PROTOCOL_VERSION => 1,
        reason::CLIENT_ID_NOT_VALID => 2,
        reason::BAD_USER_NAME_OR_PASSWORD => 4,
        reason::NOT_AUTHORIZED => 5,
        _ => 3,
    }
}

/// PUBLISH; `props` only for MQTT 5
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_publish(
    out: &mut BytesMut,
    topic: &[u8],
    payload: &[u8],
    qos: u8,
    retain: bool,
    dup: bool,
    pid: u16,
    props: Option<&Properties>,
) {
    let props = props.map(encode_properties);
    let flags = (u8::from(dup) << 3) | (qos << 1) | u8::from(retain);
    out.put_u8(0x30 | flags);
    let props_len = props
        .as_ref()
        .map_or(0, |p| variable_int_len(p.len()) + p.len());
    let len = 2 + topic.len() + if qos > 0 { 2 } else { 0 } + props_len + payload.len();
    put_variable_int(out, len);
    put_string(out, topic);
    if qos > 0 {
        out.put_u16(pid);
    }
    if let Some(props) = props {
        put_variable_int(out, props.len());
        out.put_slice(&props);
    }
    out.put_slice(payload);
}

/// PUBACK, PUBREC, PUBREL and PUBCOMP; the reason code only for MQTT 5
pub(crate) fn encode_ack(out: &mut BytesMut, level: u8, kind: Reply, pid: u16, code: u8) {
    let first = match kind {
        Reply::PubAck => 0x40,
        Reply::PubRec => 0x50,
        Reply::PubRel => 0x62,
        Reply::PubComp => 0x70,
    };
    if level == MQTT_5 && code != reason::SUCCESS {
        out.put_slice(&[first, 3]);
        out.put_u16(pid);
        out.put_u8(code);
    } else {
        out.put_slice(&[first, 2]);
        out.put_u16(pid);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // named after the packets
pub(crate) enum Reply {
    PubAck,
    PubRec,
    PubRel,
    PubComp,
}

/// SUBACK; MQTT 3.1.1 knows only the granted QoS and 0x80
pub(crate) fn encode_suback(out: &mut BytesMut, level: u8, pid: u16, codes: &[u8]) {
    out.put_u8(0x90);
    if level == MQTT_5 {
        put_variable_int(out, 3 + codes.len());
        out.put_u16(pid);
        out.put_u8(0);
        out.put_slice(codes);
    } else {
        put_variable_int(out, 2 + codes.len());
        out.put_u16(pid);
        for code in codes {
            out.put_u8(if *code < 0x80 { *code } else { SUBACK_FAILURE });
        }
    }
}

/// UNSUBACK; with a reason code per filter for MQTT 5
pub(crate) fn encode_unsuback(out: &mut BytesMut, level: u8, pid: u16, codes: &[u8]) {
    out.put_u8(0xb0);
    if level == MQTT_5 {
        put_variable_int(out, 3 + codes.len());
        out.put_u16(pid);
        out.put_u8(0);
        out.put_slice(codes);
    } else {
        out.put_u8(2);
        out.put_u16(pid);
    }
}

/// DISCONNECT from the broker, MQTT 5 only
pub(crate) fn encode_disconnect(out: &mut BytesMut, code: u8) {
    out.put_slice(&[0xe0, 1, code]);
}

pub(crate) fn encode_pingresp(out: &mut BytesMut) {
    out.put_slice(&[0xd0, 0]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn decode_all(bytes: &[u8], level: u8) -> Vec<Packet> {
        let mut buf = BytesMut::from(bytes);
        std::iter::from_fn(|| decode(&mut buf, 1 << 20, level).unwrap()).collect()
    }

    fn with_length(first: u8, body: &[u8]) -> Vec<u8> {
        let mut out = BytesMut::new();
        out.put_u8(first);
        put_variable_int(&mut out, body.len());
        out.put_slice(body);
        out.to_vec()
    }

    fn strings(parts: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for s in parts {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s);
        }
        out
    }

    #[test]
    fn decodes_a_connect_with_will_and_username() {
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
        body.extend(strings(&[b"dev1", b"will/t", b"bye", b"user"]));
        assert_eq!(
            decode_all(&with_length(0x10, &body), 0),
            vec![Packet::Connect(Box::new(Connect {
                level: 4,
                client_id: "dev1".into(),
                clean_start: true,
                keep_alive: 60,
                will: Some(Publish {
                    topic: Bytes::from_static(b"will/t"),
                    payload: Bytes::from_static(b"bye"),
                    qos: 1,
                    retain: true,
                    ..Publish::default()
                }),
                username: Some("user".into()),
                password: None,
                props: Properties::default(),
            }))]
        );
    }

    #[test]
    fn decodes_an_mqtt_5_connect_with_properties_and_a_will() {
        let mut body = vec![0, 4, b'M', b'Q', b'T', b'T', 5, 0x04 | 0x02, 0, 30];
        // session expiry 60, receive maximum 5, two user properties
        let mut props = vec![0x11, 0, 0, 0, 60, 0x21, 0, 5];
        props.push(0x26);
        props.extend(strings(&[b"a", b"1"]));
        props.push(0x26);
        props.extend(strings(&[b"a", b"2"]));
        body.push(props.len() as u8);
        body.extend(props);
        body.extend(strings(&[b"dev5"]));
        // will: delay 10, content type text
        let will_props = [&[0x18, 0, 0, 0, 10, 0x03][..], &strings(&[b"text"])].concat();
        body.push(will_props.len() as u8);
        body.extend(will_props);
        body.extend(strings(&[b"gone", b"bye"]));
        let Packet::Connect(connect) = &decode_all(&with_length(0x10, &body), 0)[0] else {
            panic!("not a CONNECT");
        };
        assert_eq!(connect.level, MQTT_5);
        assert_eq!(connect.client_id, "dev5");
        assert_eq!(connect.props.session_expiry, Some(60));
        assert_eq!(connect.props.receive_maximum, Some(5));
        assert_eq!(
            connect.props.user,
            vec![
                (Bytes::from("a"), Bytes::from("1")),
                (Bytes::from("a"), Bytes::from("2"))
            ]
        );
        let will = connect.will.as_ref().unwrap();
        assert_eq!(
            (&will.topic[..], &will.payload[..]),
            (&b"gone"[..], &b"bye"[..])
        );
        let props = will.props.as_ref().unwrap();
        assert_eq!(props.will_delay, Some(10));
        assert_eq!(props.content_type.as_deref(), Some(&b"text"[..]));
    }

    #[test]
    fn round_trips_a_publish_split_across_reads() {
        for level in [MQTT_3_1_1, MQTT_5] {
            let mut out = BytesMut::new();
            let payload = vec![7u8; 300];
            let props = Properties {
                content_type: Some("text/plain".into()),
                user: vec![("k".into(), "v".into())],
                message_expiry: Some(9),
                ..Properties::default()
            };
            let props = (level == MQTT_5).then_some(props);
            encode_publish(
                &mut out,
                b"a/b",
                &payload,
                1,
                true,
                false,
                42,
                props.as_ref(),
            );
            let mut buf = BytesMut::new();
            let (first, rest) = out.split_at(3);
            buf.extend_from_slice(first);
            assert_eq!(decode(&mut buf, 1 << 20, level).unwrap(), None);
            buf.extend_from_slice(rest);
            assert_eq!(
                decode(&mut buf, 1 << 20, level).unwrap(),
                Some(Packet::Publish(Publish {
                    topic: Bytes::from_static(b"a/b"),
                    payload: Bytes::from(payload),
                    qos: 1,
                    retain: true,
                    dup: false,
                    pid: 42,
                    props: props.map(Box::new),
                }))
            );
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn decodes_subscribe_unsubscribe_acks_and_pings() {
        let packets = decode_all(
            &[
                0x82, 8, 0, 5, 0, 3, b'a', b'/', b'#', 1, //
                0xa2, 5, 0, 6, 0, 1, b'x', //
                0x40, 2, 0, 9, //
                0x62, 2, 0, 10, //
                0xc0, 0, //
                0xe0, 0,
            ],
            MQTT_3_1_1,
        );
        assert_eq!(
            packets,
            vec![
                Packet::Subscribe(Subscribe {
                    pid: 5,
                    filters: vec![SubscribeFilter {
                        filter: Bytes::from_static(b"a/#"),
                        qos: 1,
                        no_local: false,
                        retain_as_published: false,
                        retain_handling: 0,
                    }],
                    id: None,
                }),
                Packet::Unsubscribe {
                    pid: 6,
                    filters: vec![Bytes::from_static(b"x")]
                },
                Packet::PubAck(Ack { pid: 9, reason: 0 }),
                Packet::PubRel(Ack { pid: 10, reason: 0 }),
                Packet::PingReq,
                Packet::Disconnect(Disconnect::default()),
            ]
        );
    }

    #[test]
    fn decodes_mqtt_5_subscription_options_and_identifier() {
        // properties: subscription id 300 (VBI 0xac 0x02)
        let body = [&[0, 7, 3, 0x0b, 0xac, 0x02][..], &strings(&[b"t"]), &[0x2e]].concat();
        let packets = decode_all(&with_length(0x82, &body), MQTT_5);
        assert_eq!(
            packets,
            vec![Packet::Subscribe(Subscribe {
                pid: 7,
                filters: vec![SubscribeFilter {
                    filter: Bytes::from_static(b"t"),
                    qos: 2,
                    no_local: true,
                    retain_as_published: true,
                    retain_handling: 2,
                }],
                id: Some(300),
            })]
        );
        // Retain handling 3 is a protocol error, reserved bits are malformed.
        let body = [&[0, 7, 0][..], &strings(&[b"t"]), &[0x30]].concat();
        let mut buf = BytesMut::from(&with_length(0x82, &body)[..]);
        assert_eq!(
            decode(&mut buf, 1024, MQTT_5),
            Err(CodecError::Protocol("SUBSCRIBE"))
        );
        let body = [&[0, 7, 0][..], &strings(&[b"t"]), &[0x40]].concat();
        let mut buf = BytesMut::from(&with_length(0x82, &body)[..]);
        assert_eq!(
            decode(&mut buf, 1024, MQTT_5),
            Err(CodecError::Malformed("SUBSCRIBE"))
        );
    }

    #[test]
    fn refuses_properties_a_packet_may_not_have_and_duplicates() {
        // A topic alias in SUBSCRIBE
        let body = [&[0, 7, 3, 0x23, 0, 1][..], &strings(&[b"t"]), &[0]].concat();
        let mut buf = BytesMut::from(&with_length(0x82, &body)[..]);
        assert_eq!(
            decode(&mut buf, 1024, MQTT_5),
            Err(CodecError::Protocol("SUBSCRIBE"))
        );
        // Two content types in PUBLISH
        let props = [&[0x03][..], &strings(&[b"a"]), &[0x03], &strings(&[b"b"])].concat();
        let body = [&strings(&[b"t"])[..], &[props.len() as u8], &props].concat();
        let mut buf = BytesMut::from(&with_length(0x30, &body)[..]);
        assert_eq!(
            decode(&mut buf, 1024, MQTT_5),
            Err(CodecError::Protocol("PUBLISH"))
        );
        // A PUBLISH without topic or alias
        let body = [&strings(&[b""])[..], &[0]].concat();
        let mut buf = BytesMut::from(&with_length(0x30, &body)[..]);
        assert_eq!(
            decode(&mut buf, 1024, MQTT_5),
            Err(CodecError::Protocol("PUBLISH"))
        );
    }

    #[test]
    fn decodes_mqtt_5_acks_and_disconnect_with_reason_codes() {
        let packets = decode_all(
            &[
                0x50, 3, 0, 1, 0x87, //
                0x70, 4, 0, 2, 0x92, 0, //
                0xe0, 7, 0x04, 5, 0x11, 0, 0, 0, 9, //
                0xf0, 0,
            ],
            MQTT_5,
        );
        assert_eq!(
            packets,
            vec![
                Packet::PubRec(Ack {
                    pid: 1,
                    reason: 0x87
                }),
                Packet::PubComp(Ack {
                    pid: 2,
                    reason: 0x92
                }),
                Packet::Disconnect(Disconnect {
                    reason: 0x04,
                    session_expiry: Some(9)
                }),
                Packet::Auth,
            ]
        );
    }

    #[test]
    fn encodes_acks_for_each_protocol_level() {
        let mut out = BytesMut::new();
        encode_ack(
            &mut out,
            MQTT_5,
            Reply::PubAck,
            3,
            reason::NO_MATCHING_SUBSCRIBERS,
        );
        encode_ack(&mut out, MQTT_5, Reply::PubComp, 4, 0);
        encode_ack(
            &mut out,
            MQTT_3_1_1,
            Reply::PubAck,
            5,
            reason::NOT_AUTHORIZED,
        );
        encode_suback(&mut out, MQTT_5, 6, &[1, 0x87]);
        encode_suback(&mut out, MQTT_3_1_1, 7, &[2, 0x8f]);
        encode_unsuback(&mut out, MQTT_5, 8, &[0, 0x11]);
        encode_unsuback(&mut out, MQTT_3_1_1, 9, &[0x11]);
        encode_connack(
            &mut out,
            MQTT_3_1_1,
            false,
            reason::BAD_USER_NAME_OR_PASSWORD,
            &Properties::default(),
        );
        encode_connack(
            &mut out,
            MQTT_5,
            true,
            0,
            &Properties {
                topic_alias_maximum: Some(10),
                ..Properties::default()
            },
        );
        assert_eq!(
            &out[..],
            &[
                0x40, 3, 0, 3, 0x10, //
                0x70, 2, 0, 4, //
                0x40, 2, 0, 5, //
                0x90, 5, 0, 6, 0, 1, 0x87, //
                0x90, 4, 0, 7, 2, 0x80, //
                0xb0, 5, 0, 8, 0, 0, 0x11, //
                0xb0, 2, 0, 9, //
                0x20, 2, 0, 4, //
                0x20, 6, 1, 0, 3, 0x22, 0, 10,
            ][..]
        );
    }

    #[test]
    fn refuses_other_protocol_versions_and_oversized_packets() {
        let connect6 = [0x10, 10, 0, 4, b'M', b'Q', b'T', b'T', 6, 2, 0, 60];
        assert_eq!(
            decode_all(&connect6, 0),
            vec![Packet::Connect(Box::new(Connect {
                level: 0,
                clean_start: true,
                keep_alive: 60,
                ..Connect::default()
            }))]
        );
        let mut buf = BytesMut::from(&[0x30u8, 0xff, 0xff, 0x7f][..]);
        assert_eq!(
            decode(&mut buf, 1024, 4),
            Err(CodecError::TooLarge(2_097_155))
        );
    }

    #[test]
    fn a_claimed_size_does_not_allocate_before_the_bytes_arrive() {
        // Found by fuzzing: five bytes made the broker reserve 256 MiB,
        // before the client had even authenticated.
        let mut buf = BytesMut::from(&[0x30u8, 0xff, 0xff, 0xff, 0x7f][..]);
        assert_eq!(decode(&mut buf, 268_435_455 + 65_552, 4), Ok(None));
        assert!(buf.capacity() <= 128 * 1024, "{} bytes", buf.capacity());
    }
}
