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
use crate::mqtt::Mqtt;
use crate::security::Authenticator;
use crate::security::Tls;
use crate::server::Broker;
use base64::Engine;
use bytes::Buf;
use bytes::Bytes;
use futures_util::Sink;
use futures_util::Stream;
use sha1::Digest;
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
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

/// The largest upgrade request accepted
const MAX_REQUEST: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
/// Initial read buffer of a websocket connection; it grows for large frames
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
        .map(|mqtt| mqtt.auth().without_certificate_mapping());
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
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = shutdown.cancelled() => return,
            };
            match accepted {
                Ok((stream, peer)) => {
                    if let Err(e) = stream.set_nodelay(true) {
                        debug!("Cannot set TCP_NODELAY for {peer}: {e}");
                    }
                    tokio::spawn(self.clone().serve_socket(stream, peer));
                }
                Err(e) => {
                    warn!("Failed to accept a websocket connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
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
        self.upgrade(stream, peer, true).await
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
        let max_message = match &serve {
            Serve::Nats => self.broker.config.max_payload,
            Serve::Mqtt(mqtt) => mqtt.max_packet(),
        }
        .saturating_add(64 * 1024);
        let config = WebSocketConfig::default()
            .read_buffer_size(READ_BUFFER)
            .write_buffer_size(0)
            .max_message_size(Some(max_message))
            .max_frame_size(Some(max_message));
        let ws =
            WebSocketStream::from_partially_read(stream, rest, Role::Server, Some(config)).await;
        let mut io = WsIo::new(ws);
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

/// A websocket as a byte stream: binary and text messages are read in
/// order, and each write is sent as one binary message
///
/// A write returns only once its frame is written to the connection, so the
/// connection code, which does not flush, never leaves data behind.
pub(crate) struct WsIo<S> {
    ws: WebSocketStream<S>,
    /// What is left of the last message read
    read: Bytes,
    /// The length of a write whose frame is not yet fully written
    writing: Option<usize>,
    eof: bool,
}

impl<S> WsIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub fn new(ws: WebSocketStream<S>) -> Self {
        WsIo {
            ws,
            read: Bytes::new(),
            writing: None,
            eof: false,
        }
    }

    /// Sends a close frame, and waits for the client's
    pub async fn close(&mut self) -> io::Result<()> {
        use futures_util::SinkExt;
        use futures_util::StreamExt;
        let frame = CloseFrame {
            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
            reason: "".into(),
        };
        if self.ws.send(Message::Close(Some(frame))).await.is_err() {
            return Ok(());
        }
        // Read until the client's close frame, or the end of the connection
        while let Some(Ok(_)) = self.ws.next().await {}
        Ok(())
    }
}

fn to_io(e: tokio_tungstenite::tungstenite::Error) -> io::Error {
    use tokio_tungstenite::tungstenite::Error;
    match e {
        Error::Io(e) => e,
        Error::ConnectionClosed | Error::AlreadyClosed => io::ErrorKind::BrokenPipe.into(),
        e => io::Error::new(io::ErrorKind::InvalidData, e),
    }
}

impl<S> AsyncRead for WsIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if !self.read.is_empty() {
                let n = self.read.len().min(buf.remaining());
                buf.put_slice(&self.read[..n]);
                self.read.advance(n);
                return Poll::Ready(Ok(()));
            }
            if self.eof {
                return Poll::Ready(Ok(()));
            }
            match ready!(Pin::new(&mut self.ws).poll_next(cx)) {
                Some(Ok(Message::Binary(data))) => self.read = data,
                Some(Ok(Message::Text(text))) => self.read = text.into(),
                // Pings are answered by tungstenite
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Close(_))) | None => self.eof = true,
                Some(Err(e)) => return Poll::Ready(Err(to_io(e))),
            }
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
        // After Pending, the caller retries with the same data, whose frame
        // is already queued: only the flush is left to do.
        if self.writing.is_none() {
            ready!(Pin::new(&mut self.ws).poll_ready(cx)).map_err(to_io)?;
            let n = buf.len().min(MAX_FRAME_OUT);
            Pin::new(&mut self.ws)
                .start_send(Message::Binary(Bytes::copy_from_slice(&buf[..n])))
                .map_err(to_io)?;
            self.writing = Some(n);
        }
        ready!(Pin::new(&mut self.ws).poll_flush(cx)).map_err(to_io)?;
        Poll::Ready(Ok(self.writing.take().unwrap_or_default()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_flush(cx).map_err(to_io)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_close(cx).map_err(to_io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BrokerConfig;
    use pretty_assertions::assert_eq;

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
        let mut io = WsIo::new(WebSocketStream::from_raw_socket(server, Role::Server, None).await);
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

    #[tokio::test]
    async fn a_large_write_is_split_into_frames() {
        use futures_util::StreamExt;
        let (client, server) = tokio::io::duplex(4096);
        let mut io = WsIo::new(WebSocketStream::from_raw_socket(server, Role::Server, None).await);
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
