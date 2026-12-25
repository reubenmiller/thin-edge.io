//! Websocket listeners
//!
//! A websocket carries the same byte stream as a TCP connection: the NATS
//! client protocol, as nats-server's `websocket` block serves it, or MQTT, as
//! a mosquitto listener with `protocol websockets` serves it. After the HTTP
//! upgrade, [WsIo] turns the websocket messages back into a byte stream, so
//! the connection is served by the same code as a TCP client.
//!
//! As nats-server, a NATS websocket listener also serves MQTT clients that
//! connect on a path ending in `/mqtt`, when MQTT is configured.
//!
//! The upgrade request is checked as nats-server checks it, with the same
//! HTTP status codes: 405 for a method other than GET, 400 for missing or
//! wrong upgrade headers, 403 for an origin that is not allowed, and 404 for
//! `/mqtt` without MQTT. Compression (permessage-deflate) is never
//! negotiated; clients then send uncompressed frames.
//!
//! Clients log in with the users and tokens of the NATS (or MQTT) listener,
//! but never with a certificate: as nats-server, whose websocket clients are
//! mapped to users only by the `websocket` block's own `verify_and_map`
//! (which tedge-broker does not support), a certificate trusted by a
//! websocket listener's CA is not a login, whatever `verify_and_map` says
//! for the NATS or MQTT listener.

use crate::config::WebsocketConfig;
use crate::connections::Acceptor;
use crate::mqtt::Mqtt;
use crate::security::Authenticator;
use crate::security::Tls;
use crate::server::Broker;
use base64::Engine;
use bytes::Buf;
use bytes::BufMut;
use bytes::BytesMut;
use sha1::Digest;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::ready;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::ReadBuf;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

/// The largest upgrade request accepted
const MAX_REQUEST: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
/// Read buffer of a websocket connection
const READ_BUFFER: usize = 4 * 1024;
/// The largest chunk of the byte stream sent in one websocket frame
const MAX_FRAME_OUT: usize = 64 * 1024;
/// Time allowed for the closing handshake when the broker ends a connection
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// The path suffix on which a NATS websocket listener serves MQTT, as nats-server
const MQTT_PATH: &str = "/mqtt";
/// Subprotocols of MQTT over websockets: `mqtt`, and `mqttv3.1` of MQTT 3.1
const MQTT_SUBPROTOCOLS: [&str; 2] = ["mqtt", "mqttv3.1"];

/// What a listener serves
pub(crate) enum Protocols {
    /// NATS, and MQTT on paths ending in `/mqtt` if MQTT is configured
    Nats { mqtt: Option<Arc<Mqtt>> },
    /// MQTT on any path
    Mqtt(Arc<Mqtt>),
}

/// A websocket listener; see the module documentation
pub(crate) struct Listener {
    config: WebsocketConfig,
    tls: Option<Tls>,
    allowed_origins: Vec<Origin>,
    broker: Arc<Broker>,
    protocols: Protocols,
    /// The NATS listener's users, without certificate mapping
    nats_auth: Arc<Authenticator>,
    /// The MQTT listener's users, without certificate mapping
    mqtt_auth: Option<Authenticator>,
}

impl Listener {
    pub fn new(
        config: WebsocketConfig,
        tls: Option<Tls>,
        broker: Arc<Broker>,
        protocols: Protocols,
    ) -> anyhow::Result<Arc<Listener>> {
        let allowed_origins = config
            .allowed_origins
            .iter()
            .map(|o| Origin::parse(o).ok_or_else(|| anyhow::anyhow!("Invalid origin {o:?}")))
            .collect::<anyhow::Result<_>>()?;
        let nats_auth = Arc::new(broker.auth().without_certificate_mapping());
        let mqtt_auth = match &protocols {
            Protocols::Nats { mqtt } => mqtt.as_ref(),
            Protocols::Mqtt(mqtt) => Some(mqtt),
        }
        .map(|mqtt| {
            mqtt.auth()
                .without_certificate_mapping()
                .for_extra_listener()
        });
        Ok(Arc::new(Listener {
            config,
            tls,
            allowed_origins,
            broker,
            protocols,
            nats_auth,
            mqtt_auth,
        }))
    }

    fn name(&self) -> &'static str {
        match self.protocols {
            Protocols::Nats { .. } => "NATS",
            Protocols::Mqtt(_) => "MQTT",
        }
    }

    pub async fn serve(self: Arc<Self>, listener: TcpListener, shutdown: CancellationToken) {
        let scheme = if self.tls.is_some() { "wss" } else { "ws" };
        info!(
            target: "tedge-broker",
            "Listening for {} clients over websockets on {scheme}://{}",
            self.name(),
            listener.local_addr().map_or_else(|e| e.to_string(), |a| a.to_string()),
        );
        if self.tls.is_none() && !listener.local_addr().is_ok_and(|a| a.ip().is_loopback()) {
            warn!(
                "The {} websocket listener on {} has no TLS: traffic, including passwords, is not encrypted",
                self.name(),
                self.config.listen
            );
        }
        let acceptor = Acceptor::new(listener, self.broker.connections(), "a websocket");
        loop {
            let (stream, peer, admission) = tokio::select! {
                accepted = acceptor.accept() => accepted,
                _ = shutdown.cancelled() => return,
            };
            // Without one, there are too many: the connection is closed
            if let Some(admission) = admission {
                tokio::spawn(admission.serve(self.clone().serve_socket(stream, peer)));
            }
        }
    }

    /// Serves a TCP client, over TLS if it is configured
    async fn serve_socket(self: Arc<Self>, stream: TcpStream, peer: SocketAddr) {
        let Some(tls) = &self.tls else {
            return self.upgrade(stream, peer, false).await;
        };
        let stream = match tokio::time::timeout(tls.timeout, tls.acceptor.accept(stream)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                debug!("TLS handshake with websocket client {peer} failed: {e}");
                return;
            }
            Err(_) => {
                debug!("TLS handshake with websocket client {peer} timed out");
                return;
            }
        };
        // The certificate, if verified, only let the client in: it is not
        // a login (see the module documentation)
        // Boxed, as connections without TLS would take the memory for it too
        Box::pin(self.upgrade(stream, peer, true)).await
    }

    /// Answers the HTTP upgrade request and serves the client
    async fn upgrade<S>(self: Arc<Self>, mut stream: S, peer: SocketAddr, secure: bool)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        // The request is dropped once answered: a connection keeps only
        // what follows it
        let Some((serve, rest)) = self.handshake(&mut stream, peer, secure).await else {
            return;
        };
        let mut io = WsIo::new(stream, &rest);
        match serve {
            Serve::Nats => {
                let id = self.broker.next_client_id();
                let info = format!("INFO {}\r\n", self.info(id, peer)).into_bytes();
                if let Err(e) = io.write_all(&info).await {
                    debug!("Websocket client {peer} closed: {e}");
                    return;
                }
                drop(info);
                self.broker
                    .clone()
                    .serve_connection(
                        &mut io,
                        format!("{peer} (websocket)"),
                        id,
                        false,
                        Vec::new(),
                        self.nats_auth.clone(),
                    )
                    .await;
            }
            Serve::Mqtt(mqtt) => {
                let auth = self
                    .mqtt_auth
                    .as_ref()
                    .expect("set whenever the listener serves MQTT");
                if let Err(e) = mqtt
                    .clone()
                    .serve_connection(&mut io, Some(peer), Vec::new(), auth)
                    .await
                {
                    debug!("MQTT websocket client {peer} closed: {e}");
                }
            }
        }
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, io.close()).await;
    }

    /// Reads and answers the upgrade request; returns what to serve and
    /// the bytes the client sent after the request
    async fn handshake<S>(
        &self,
        stream: &mut S,
        peer: SocketAddr,
        secure: bool,
    ) -> Option<(Serve, Vec<u8>)>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let request =
            tokio::time::timeout(self.config.handshake_timeout, read_request(stream)).await;
        let (head, rest) = match request {
            Ok(Ok(Some(request))) => request,
            Ok(Ok(None)) => return None,
            Ok(Err(e)) => {
                debug!("Websocket client {peer} sent an invalid upgrade request: {e}");
                let _ = stream.write_all(&error_response(400)).await;
                return None;
            }
            Err(_) => {
                debug!("Websocket client {peer} did not complete the upgrade in time");
                return None;
            }
        };
        let accepted = match Request::parse(&head) {
            Some(request) => self.check(&request, secure),
            None => Err(Refused(400, "malformed request")),
        };
        match accepted {
            Ok(accepted) => match stream.write_all(accepted.response.as_bytes()).await {
                Ok(()) => Some((accepted.serve, rest)),
                Err(e) => {
                    debug!("Websocket client {peer} closed: {e}");
                    None
                }
            },
            Err(Refused(status, reason)) => {
                info!("Websocket upgrade from {peer} refused: {reason}");
                let _ = stream.write_all(&error_response(status)).await;
                None
            }
        }
    }

    /// INFO for a client of this listener: its address and TLS, not the
    /// NATS listener's
    fn info(&self, client_id: u64, peer: SocketAddr) -> serde_json::Value {
        let mut info = self.broker.info_json(client_id);
        info["client_ip"] = peer.ip().to_canonical().to_string().into();
        info["host"] = self.config.listen.ip().to_string().into();
        info["port"] = self.config.listen.port().into();
        info["tls_required"] = self.tls.is_some().into();
        info["tls_verify"] = self.tls.as_ref().is_some_and(|t| t.verify).into();
        info["auth_required"] = self.nats_auth.required().into();
        info
    }

    /// Whether the upgrade request is acceptable, and what it asks for
    fn check(&self, request: &Request, secure: bool) -> Result<Accepted, Refused> {
        if request.method != "GET" {
            return Err(Refused(405, "request method must be GET"));
        }
        let host = request
            .header("host")
            .ok_or(Refused(400, "missing Host header"))?;
        if !request.header_has_token("upgrade", "websocket") {
            return Err(Refused(400, "invalid value for header 'Upgrade'"));
        }
        if !request.header_has_token("connection", "upgrade") {
            return Err(Refused(400, "invalid value for header 'Connection'"));
        }
        let key = request
            .header("sec-websocket-key")
            .filter(|k| !k.is_empty())
            .ok_or(Refused(400, "key missing"))?;
        if request.header("sec-websocket-version") != Some("13") {
            return Err(Refused(400, "invalid version"));
        }
        self.check_origin(request, host, secure)?;

        let path = request.path.split('?').next().unwrap_or_default();
        let (serve, subprotocol) = match &self.protocols {
            Protocols::Nats { mqtt } if path.ends_with(MQTT_PATH) => match mqtt {
                Some(mqtt) => (Serve::Mqtt(mqtt.clone()), Some("mqtt")),
                None => return Err(Refused(404, "mqtt websocket endpoint not enabled")),
            },
            Protocols::Nats { .. } => (Serve::Nats, None),
            Protocols::Mqtt(mqtt) => {
                // As mosquitto: the client must ask for MQTT
                let offered = request.header_tokens("sec-websocket-protocol");
                let chosen = MQTT_SUBPROTOCOLS
                    .into_iter()
                    .find(|p| offered.iter().any(|o| o.eq_ignore_ascii_case(p)))
                    .ok_or(Refused(
                        400,
                        "the client did not ask for the mqtt subprotocol",
                    ))?;
                (Serve::Mqtt(mqtt.clone()), Some(chosen))
            }
        };
        let mut response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n",
            accept_key(key)
        );
        if let Some(protocol) = subprotocol {
            response.push_str(&format!("Sec-WebSocket-Protocol: {protocol}\r\n"));
        }
        response.push_str("\r\n");
        Ok(Accepted { serve, response })
    }

    /// nats-server's origin check: a request without an `Origin` header is
    /// accepted, as it does not come from a browser
    fn check_origin(&self, request: &Request, host: &str, secure: bool) -> Result<(), Refused> {
        if !self.config.same_origin && self.allowed_origins.is_empty() {
            return Ok(());
        }
        let Some(origin) = request
            .header("origin")
            .or_else(|| request.header("sec-websocket-origin"))
            .filter(|o| !o.is_empty())
        else {
            return Ok(());
        };
        let origin = Origin::parse(origin).ok_or(Refused(403, "origin not allowed: invalid"))?;
        if self.config.same_origin {
            let (host, port) = host_and_port(host, secure)
                .ok_or(Refused(403, "origin not allowed: invalid Host header"))?;
            if origin.host != host || origin.port != port {
                return Err(Refused(403, "origin not allowed: not same origin"));
            }
        }
        if !self.allowed_origins.is_empty() && !self.allowed_origins.contains(&origin) {
            return Err(Refused(403, "origin not allowed: not in the allowed list"));
        }
        Ok(())
    }
}

enum Serve {
    Nats,
    Mqtt(Arc<Mqtt>),
}

struct Accepted {
    serve: Serve,
    /// The 101 response
    response: String,
}

/// An HTTP status, and the reason that is logged
#[derive(Debug, PartialEq, Eq)]
struct Refused(u16, &'static str);

/// An HTTP error response, as nats-server sends it
fn error_response(status: u16) -> Vec<u8> {
    let reason = match status {
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Request",
    };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
Sec-Websocket-Version: 13\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\
Content-Length: {}\r\n\r\n{reason}\n",
        reason.len() + 1
    )
    .into_bytes()
}

/// `Sec-WebSocket-Accept` for a `Sec-WebSocket-Key` (RFC 6455, 4.2.2)
fn accept_key(key: &str) -> String {
    let mut sha1 = sha1::Sha1::new();
    sha1.update(key.as_bytes());
    sha1.update(WEBSOCKET_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha1.finalize())
}

/// Reads the request head; returns it and the bytes read after it, or `None`
/// if the client closed the connection first
async fn read_request<S>(stream: &mut S) -> io::Result<Option<(Vec<u8>, Vec<u8>)>>
where
    S: AsyncRead + Unpin,
{
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        // Search from just before the new bytes for the end of the head
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = from + end + 4;
            let rest = buf.split_off(end);
            return Ok(Some((buf, rest)));
        }
        if buf.len() > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
    }
}

/// The parts of an upgrade request the broker looks at
#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    /// Header names in lower case
    headers: Vec<(String, String)>,
}

impl Request {
    fn parse(head: &[u8]) -> Option<Request> {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut request = httparse::Request::new(&mut headers);
        if !request.parse(head).ok()?.is_complete() {
            return None;
        }
        Some(Request {
            method: request.method?.to_string(),
            path: request.path?.to_string(),
            headers: request
                .headers
                .iter()
                .map(|h| {
                    let value = String::from_utf8_lossy(h.value).trim().to_string();
                    (h.name.to_ascii_lowercase(), value)
                })
                .collect(),
        })
    }

    /// The first value of a header, by its lower-case name
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The comma-separated tokens of every occurrence of a header
    fn header_tokens(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n == name)
            .flat_map(|(_, v)| v.split(','))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect()
    }

    fn header_has_token(&self, name: &str, token: &str) -> bool {
        self.header_tokens(name)
            .iter()
            .any(|t| t.eq_ignore_ascii_case(token))
    }
}

/// An origin, `scheme://host[:port]`, with the port made explicit
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

impl Origin {
    pub fn parse(origin: &str) -> Option<Origin> {
        let (scheme, rest) = origin.trim().split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme.is_empty()
            || !scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            return None;
        }
        let authority = rest.split(['/', '?', '#']).next()?;
        // Credentials are not part of an origin
        let authority = authority.rsplit('@').next()?;
        let (host, port) = host_and_port(authority, scheme == "https" || scheme == "wss")?;
        Some(Origin { scheme, host, port })
    }
}

/// The host (in lower case) and port of `host[:port]` or `[v6]:port`, with
/// the default port of HTTP or HTTPS
fn host_and_port(authority: &str, secure: bool) -> Option<(String, u16)> {
    let default_port = if secure { 443 } else { 80 };
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        match after {
            "" => (host, None),
            port => (host, Some(port.strip_prefix(':')?)),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        None | Some("") => default_port,
        Some(port) => port.parse().ok()?,
    };
    Some((host.to_ascii_lowercase(), port))
}

/// A websocket as a byte stream: the payload of binary and text messages is
/// read in order, and each write is sent as one binary message
///
/// The payload of a frame is passed on as it arrives, whatever length the frame
/// claims to have. Libraries that return whole messages make room for the
/// claimed length first, before the client has even logged in.
///
/// A write returns only once its frame is written to the connection, so the
/// connection code, which does not flush, never leaves data behind.
pub(crate) struct WsIo<S> {
    stream: S,
    /// Read from the connection and not yet looked at
    input: BytesMut,
    /// What is left of the data frame being read, and its masking key rotated
    /// to the next byte
    payload: u64,
    mask: [u8; 4],
    /// The last data frame was not the last one of its message
    fragmented: bool,
    /// Frames not yet written to the connection
    output: BytesMut,
    /// The length of a write whose frame is not yet fully written
    writing: Option<usize>,
    close_sent: bool,
    eof: bool,
}

/// Frame types (RFC 6455, section 5.2)
const CONTINUATION: u8 = 0;
const TEXT: u8 = 1;
const BINARY: u8 = 2;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

/// The largest payload of a control frame
const MAX_CONTROL: usize = 125;

/// The largest frame header: a 64 bit length and the masking key
const MAX_HEADER: usize = 14;

/// Pongs are left out while more than this waits to be written, for clients
/// that send pings without reading the answers
const MAX_PONGS: usize = 1024;

struct FrameHeader {
    last: bool,
    kind: u8,
    len: u64,
    mask: [u8; 4],
    /// Of the header itself
    size: usize,
}

impl FrameHeader {
    /// The header at the start of `buf`, or `None` if it is not complete
    fn parse(buf: &[u8]) -> io::Result<Option<FrameHeader>> {
        let &[first, second, ref rest @ ..] = buf else {
            return Ok(None);
        };
        if first & 0x70 != 0 {
            return Err(invalid_frame("reserved bits are set"));
        }
        if second & 0x80 == 0 {
            return Err(invalid_frame("a frame of a client must be masked"));
        }
        let (len, rest) = match second & 0x7f {
            126 => match rest.split_first_chunk() {
                Some((len, rest)) => (u64::from(u16::from_be_bytes(*len)), rest),
                None => return Ok(None),
            },
            127 => match rest.split_first_chunk() {
                Some((len, rest)) => (u64::from_be_bytes(*len), rest),
                None => return Ok(None),
            },
            len => (u64::from(len), rest),
        };
        let Some((mask, rest)) = rest.split_first_chunk() else {
            return Ok(None);
        };
        Ok(Some(FrameHeader {
            last: first & 0x80 != 0,
            kind: first & 0x0f,
            len,
            mask: *mask,
            size: buf.len() - rest.len(),
        }))
    }
}

fn invalid_frame(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Unmasks the next bytes of a payload, and rotates the key past them
fn unmask(data: &mut [u8], mask: &mut [u8; 4]) {
    for chunk in data.chunks_mut(4) {
        for (byte, key) in chunk.iter_mut().zip(*mask) {
            *byte ^= key;
        }
    }
    mask.rotate_left(data.len() % 4);
}

/// Appends an unmasked frame that is a whole message
fn put_frame(out: &mut BytesMut, kind: u8, payload: &[u8]) {
    out.put_u8(0x80 | kind);
    match payload.len() {
        len @ 0..=125 => out.put_u8(len as u8),
        len => match u16::try_from(len) {
            Ok(len) => {
                out.put_u8(126);
                out.put_u16(len);
            }
            Err(_) => {
                out.put_u8(127);
                out.put_u64(len as u64);
            }
        },
    }
    out.put_slice(payload);
}

impl<S> WsIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// `input` is what was already read from the connection
    pub fn new(stream: S, input: &[u8]) -> Self {
        WsIo {
            stream,
            input: BytesMut::from(input),
            payload: 0,
            mask: [0; 4],
            fragmented: false,
            output: BytesMut::new(),
            writing: None,
            close_sent: false,
            eof: false,
        }
    }

    /// Sends a close frame, and waits for the client's
    pub async fn close(&mut self) -> io::Result<()> {
        self.put_close(&1000u16.to_be_bytes());
        self.flush().await?;
        // Read until the client's close frame, or the end of the connection
        let mut discarded = [0; 256];
        while self.read(&mut discarded).await? > 0 {}
        Ok(())
    }

    /// Queues a close frame with a status code, unless one was sent
    fn put_close(&mut self, status: &[u8]) {
        if !self.close_sent {
            put_frame(&mut self.output, CLOSE, status);
            self.close_sent = true;
        }
    }

    /// Reads the header of the next data frame, and answers control frames
    /// before it; `false` if there is not enough input yet
    fn next_frame(&mut self) -> io::Result<bool> {
        while let Some(header) = FrameHeader::parse(&self.input)? {
            if matches!(header.kind, CONTINUATION | TEXT | BINARY) {
                if self.fragmented != (header.kind == CONTINUATION) {
                    return Err(invalid_frame("unexpected or missing continuation"));
                }
                self.fragmented = !header.last;
                self.input.advance(header.size);
                self.payload = header.len;
                self.mask = header.mask;
                if self.payload > 0 {
                    return Ok(true);
                }
                continue;
            }
            let len = match usize::try_from(header.len) {
                Ok(len) if len <= MAX_CONTROL && header.last => len,
                _ => return Err(invalid_frame("invalid control frame")),
            };
            if self.input.len() < header.size + len {
                return Ok(false);
            }
            self.input.advance(header.size);
            let mut payload = self.input.split_to(len);
            unmask(&mut payload, &mut header.mask.clone());
            match header.kind {
                PING if self.output.len() < MAX_PONGS => {
                    put_frame(&mut self.output, PONG, &payload)
                }
                PING | PONG => {}
                CLOSE => {
                    // Answered with the same status code
                    self.put_close(&payload[..len.min(2)]);
                    self.eof = true;
                    return Ok(true);
                }
                _ => return Err(invalid_frame("unknown frame type")),
            }
        }
        Ok(false)
    }

    /// Writes the queued frames to the connection
    fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.output.is_empty() {
            let written = ready!(Pin::new(&mut self.stream).poll_write(cx, &self.output))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.output.advance(written);
        }
        if self.output.capacity() > READ_BUFFER {
            self.output = BytesMut::new();
        }
        Pin::new(&mut self.stream).poll_flush(cx)
    }
}

impl<S> AsyncRead for WsIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.payload == 0 && !this.eof {
                let ready = this.next_frame()?;
                // Pongs, which the next write sends if the connection is busy
                if !this.output.is_empty() && this.writing.is_none() {
                    if let Poll::Ready(Err(e)) = this.poll_output(cx) {
                        return Poll::Ready(Err(e));
                    }
                }
                if !ready {
                    this.input
                        .reserve(READ_BUFFER.max(MAX_HEADER + MAX_CONTROL));
                    let read = std::pin::pin!(this.stream.read_buf(&mut this.input));
                    this.eof = ready!(read.poll(cx))? == 0;
                    continue;
                }
            }
            if this.eof || buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let start = buf.filled().len();
            let most =
                usize::try_from(this.payload).map_or(buf.remaining(), |n| n.min(buf.remaining()));
            let n = if this.input.is_empty() {
                // The rest of a large frame is read to where it goes
                let mut part = ReadBuf::new(buf.initialize_unfilled_to(most));
                ready!(Pin::new(&mut this.stream).poll_read(cx, &mut part))?;
                let n = part.filled().len();
                buf.advance(n);
                this.eof = n == 0;
                n
            } else {
                let n = most.min(this.input.len());
                buf.put_slice(&this.input[..n]);
                this.input.advance(n);
                n
            };
            unmask(&mut buf.filled_mut()[start..], &mut this.mask);
            this.payload -= n as u64;
            return Poll::Ready(Ok(()));
        }
    }
}

impl<S> AsyncWrite for WsIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if self.close_sent {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        // After Pending, the caller retries with the same data, whose frame
        // is already queued: only the rest of it is left to write.
        if self.writing.is_none() {
            let n = buf.len().min(MAX_FRAME_OUT);
            put_frame(&mut self.output, BINARY, &buf[..n]);
            self.writing = Some(n);
        }
        ready!(self.poll_output(cx))?;
        Poll::Ready(Ok(self.writing.take().unwrap_or_default()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_output(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_output(cx))?;
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BrokerConfig;
    use bytes::Bytes;
    use pretty_assertions::assert_eq;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::WebSocketStream;

    #[test]
    fn computes_the_accept_key_of_rfc_6455() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn parses_origins_with_their_default_ports() {
        let origin = |s: &str, h: &str, p: u16| Origin {
            scheme: s.into(),
            host: h.into(),
            port: p,
        };
        assert_eq!(
            Origin::parse("http://Example.com"),
            Some(origin("http", "example.com", 80))
        );
        assert_eq!(
            Origin::parse("https://example.com/"),
            Some(origin("https", "example.com", 443))
        );
        assert_eq!(
            Origin::parse("https://example.com:8443"),
            Some(origin("https", "example.com", 8443))
        );
        assert_eq!(
            Origin::parse("http://[::1]:8080"),
            Some(origin("http", "::1", 8080))
        );
        assert_eq!(Origin::parse("example.com"), None);
        assert_eq!(Origin::parse("http://"), None);
        assert_eq!(Origin::parse("http://host:port"), None);
    }

    fn listener(same_origin: bool, allowed: &[&str], protocols: Protocols) -> Arc<Listener> {
        let mut config = WebsocketConfig::plain("127.0.0.1:8080".parse().unwrap());
        config.same_origin = same_origin;
        config.allowed_origins = allowed.iter().map(|s| s.to_string()).collect();
        Listener::new(
            config,
            None,
            Broker::new(BrokerConfig::default()),
            protocols,
        )
        .unwrap()
    }

    fn request(extra: &str) -> Request {
        let head = format!(
            "GET /path HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nUpgrade: websocket\r\n\
Connection: keep-alive, Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n{extra}\r\n"
        );
        Request::parse(head.as_bytes()).unwrap()
    }

    fn status(listener: &Listener, request: &Request) -> u16 {
        match listener.check(request, false) {
            Ok(_) => 101,
            Err(Refused(status, _)) => status,
        }
    }

    #[test]
    fn accepts_an_upgrade_and_answers_with_the_accept_key() {
        let listener = listener(false, &[], Protocols::Nats { mqtt: None });
        let accepted = listener.check(&request(""), false).unwrap();
        assert!(matches!(accepted.serve, Serve::Nats));
        assert_eq!(
            accepted.response,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n"
        );
    }

    #[test]
    fn refuses_bad_upgrades_with_the_status_codes_of_nats_server() {
        let listener = listener(false, &[], Protocols::Nats { mqtt: None });
        let post = Request::parse(
            b"POST / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();
        assert_eq!(status(&listener, &post), 405);
        let no_upgrade = Request::parse(
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();
        assert_eq!(status(&listener, &no_upgrade), 400);
        let old_version = Request::parse(
            b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 8\r\n\r\n",
        )
        .unwrap();
        assert_eq!(status(&listener, &old_version), 400);
        let no_host = Request::parse(
            b"GET / HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();
        assert_eq!(status(&listener, &no_host), 400);
    }

    #[test]
    fn mqtt_on_a_nats_listener_needs_mqtt() {
        let listener = listener(false, &[], Protocols::Nats { mqtt: None });
        let mqtt = Request::parse(
            b"GET /some/mqtt?x=1 HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();
        assert_eq!(status(&listener, &mqtt), 404);
    }

    #[test]
    fn an_mqtt_listener_serves_any_path_but_only_the_mqtt_subprotocols() {
        let broker = Broker::new(BrokerConfig::default());
        let mqtt = Mqtt::new(
            broker,
            None,
            Duration::from_secs(1),
            None,
            crate::security::Authenticator::open(),
        );
        let listener = listener(false, &[], Protocols::Mqtt(mqtt));
        assert_eq!(status(&listener, &request("")), 400);
        assert_eq!(
            status(&listener, &request("Sec-WebSocket-Protocol: foo\r\n")),
            400
        );
        let accepted = listener
            .check(&request("Sec-WebSocket-Protocol: foo, MQTTv3.1\r\n"), false)
            .unwrap();
        assert!(matches!(accepted.serve, Serve::Mqtt(_)));
        assert!(accepted
            .response
            .ends_with("Sec-WebSocket-Protocol: mqttv3.1\r\n\r\n"));
        let accepted = listener
            .check(&request("Sec-WebSocket-Protocol: mqtt\r\n"), false)
            .unwrap();
        assert!(accepted
            .response
            .ends_with("Sec-WebSocket-Protocol: mqtt\r\n\r\n"));
    }

    #[test]
    fn checks_the_origin_only_when_configured_and_present() {
        let open = listener(false, &[], Protocols::Nats { mqtt: None });
        assert_eq!(status(&open, &request("Origin: http://evil.com\r\n")), 101);

        let same = listener(true, &[], Protocols::Nats { mqtt: None });
        assert_eq!(status(&same, &request("")), 101);
        assert_eq!(
            status(&same, &request("Origin: http://127.0.0.1:8080\r\n")),
            101
        );
        assert_eq!(
            status(&same, &request("Origin: http://127.0.0.1:8081\r\n")),
            403
        );
        assert_eq!(status(&same, &request("Origin: http://evil.com\r\n")), 403);

        let list = listener(
            false,
            &["http://good.com", "https://secure.com:8443"],
            Protocols::Nats { mqtt: None },
        );
        assert_eq!(status(&list, &request("Origin: http://good.com\r\n")), 101);
        assert_eq!(
            status(&list, &request("Origin: http://good.com:80\r\n")),
            101
        );
        assert_eq!(status(&list, &request("Origin: https://good.com\r\n")), 403);
        assert_eq!(
            status(&list, &request("Origin: https://secure.com:8443\r\n")),
            101
        );
        assert_eq!(
            status(&list, &request("Origin: https://secure.com\r\n")),
            403
        );
        assert_eq!(
            status(&list, &request("Sec-WebSocket-Origin: http://evil.com\r\n")),
            403
        );
    }

    #[test]
    fn host_and_port_takes_the_default_port_of_the_scheme() {
        assert_eq!(host_and_port("a:1", false), Some(("a".into(), 1)));
        assert_eq!(host_and_port("A", false), Some(("a".into(), 80)));
        assert_eq!(host_and_port("a", true), Some(("a".into(), 443)));
        assert_eq!(host_and_port("[::1]", true), Some(("::1".into(), 443)));
        assert_eq!(host_and_port(":80", true), None);
    }

    #[tokio::test]
    async fn reads_the_request_head_and_keeps_what_follows() {
        let (mut client, mut server) = tokio::io::duplex(64);
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n\x82\x00")
            .await
            .unwrap();
        let (head, rest) = read_request(&mut server).await.unwrap().unwrap();
        assert_eq!(head, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(rest, b"\x82\x00");
    }

    #[tokio::test]
    async fn refuses_requests_with_endless_headers() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let line = b"X-Header: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n";
            while client.write_all(line).await.is_ok() {}
        });
        assert!(read_request(&mut server).await.is_err());
    }

    #[tokio::test]
    async fn turns_messages_into_a_byte_stream_and_writes_into_messages() {
        use futures_util::SinkExt;
        use futures_util::StreamExt;
        let (client, server) = tokio::io::duplex(1024);
        let mut io = WsIo::new(server, b"");
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;

        client
            .send(Message::binary(b"PING\r".to_vec()))
            .await
            .unwrap();
        client.send(Message::text("\nPUB a 1\r\n")).await.unwrap();
        client
            .send(Message::Ping(Bytes::from_static(b"p")))
            .await
            .unwrap();
        client
            .send(Message::binary(b"x\r\n".to_vec()))
            .await
            .unwrap();
        let mut got = vec![0; 18];
        io.read_exact(&mut got).await.unwrap();
        assert_eq!(got, b"PING\r\nPUB a 1\r\nx\r\n");

        io.write_all(b"PONG\r\n").await.unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::Pong(Bytes::from_static(b"p"))
        );
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::binary(b"PONG\r\n".to_vec())
        );

        client.close(None).await.unwrap();
        assert_eq!(io.read(&mut got).await.unwrap(), 0);
    }

    /// A masked frame that claims a payload of `len` bytes
    fn frame(first: u8, len: u64, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![first];
        match len {
            0..=125 => frame.push(0x80 | len as u8),
            126..=0xffff => {
                frame.push(0x80 | 126);
                frame.extend((len as u16).to_be_bytes());
            }
            _ => {
                frame.push(0x80 | 127);
                frame.extend(len.to_be_bytes());
            }
        }
        let mask = [1, 2, 3, 4];
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        frame
    }

    #[tokio::test]
    async fn a_claimed_length_takes_no_memory() {
        let (mut client, server) = tokio::io::duplex(1024);
        let mut io = WsIo::new(server, b"");
        client
            .write_all(&frame(0x82, u64::MAX >> 1, b"CONNECT"))
            .await
            .unwrap();
        // What has arrived is there to read, for the protocol to judge
        let mut got = [0; 7];
        io.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"CONNECT");
        assert!(io.input.capacity() <= 2 * READ_BUFFER);
    }

    #[tokio::test]
    async fn frames_are_read_however_they_are_cut() {
        let payload: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let mut sent = Vec::new();
        sent.extend(frame(0x02, 3, &payload[..3]));
        sent.extend(frame(0x89, 2, b"hi"));
        sent.extend(frame(0x00, 0, b""));
        sent.extend(frame(0x80, 200, &payload[3..203]));
        let rest = &payload[203..];
        sent.extend(frame(0x82, rest.len() as u64, rest));
        for (chunk, first) in [(1, 0), (3, 1), (7, 40), (5000, 6), (sent.len(), 100)] {
            let (mut client, server) = tokio::io::duplex(1024);
            // Some of it came with the upgrade request
            let mut io = WsIo::new(server, &sent[..first]);
            let sent = sent[first..].to_vec();
            let writer = tokio::spawn(async move {
                for part in sent.chunks(chunk) {
                    client.write_all(part).await.unwrap();
                }
                client
            });
            let mut got = vec![0; payload.len()];
            io.read_exact(&mut got).await.unwrap();
            assert!(got == payload, "in chunks of {chunk}");
            let mut client = writer.await.unwrap();
            let mut pong = [0; 4];
            client.read_exact(&mut pong).await.unwrap();
            assert_eq!(&pong, b"\x8a\x02hi");
        }
    }

    #[tokio::test]
    async fn refuses_frames_that_break_the_protocol() {
        for (what, sent) in [
            ("reserved bits", frame(0xc2, 1, b"x")),
            ("not masked", b"\x82\x01x".to_vec()),
            ("unknown type", frame(0x83, 1, b"x")),
            ("continues nothing", frame(0x80, 1, b"x")),
            (
                "not continued",
                [frame(0x02, 0, b""), frame(0x82, 1, b"x")].concat(),
            ),
            ("control in parts", frame(0x09, 1, b"x")),
            ("large control", frame(0x89, 126, &[0; 126])),
        ] {
            let (_client, server) = tokio::io::duplex(1024);
            let mut io = WsIo::new(server, &sent);
            let err = io.read(&mut [0; 10]).await.expect_err(what);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{what}");
        }
    }

    #[tokio::test]
    async fn pings_without_reading_the_answers_take_no_memory() {
        let (mut client, server) = tokio::io::duplex(64);
        let mut io = WsIo::new(server, b"");
        let pings = tokio::spawn(async move {
            for _ in 0..10_000 {
                client.write_all(&frame(0x89, 3, b"abc")).await.unwrap();
            }
            client.write_all(&frame(0x82, 1, b"x")).await.unwrap();
            client
        });
        let mut got = [0; 1];
        io.read_exact(&mut got).await.unwrap();
        assert!(io.output.len() < 2 * MAX_PONGS, "{}", io.output.len());
        pings.await.unwrap();
    }

    #[tokio::test]
    async fn a_large_write_is_split_into_frames() {
        use futures_util::StreamExt;
        let (client, server) = tokio::io::duplex(4096);
        let mut io = WsIo::new(server, b"");
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let data = vec![7u8; MAX_FRAME_OUT + 10];
        let writer = tokio::spawn(async move {
            io.write_all(&data).await.unwrap();
            io
        });
        let mut total = 0;
        let mut frames = 0;
        while total < MAX_FRAME_OUT + 10 {
            let Message::Binary(b) = client.next().await.unwrap().unwrap() else {
                panic!("not binary")
            };
            total += b.len();
            frames += 1;
        }
        assert_eq!(frames, 2);
        writer.await.unwrap();
    }
}
