//! A small NATS client, for `tedge nats`
//!
//! It speaks the NATS client protocol over TCP or TLS to `tedge-broker` or
//! nats-server: it connects with a user and password, a token or a client
//! certificate, publishes (with headers and a reply subject), subscribes,
//! sends requests, and replays messages from a JetStream stream through a
//! temporary consumer.
//!
//! A [Client] runs on the caller's task: it reads from the connection only
//! while the caller waits for a message, a flush or a reply, and answers the
//! server's PINGs then. That suits a command-line tool, not a long-running
//! service.

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use camino::Utf8PathBuf;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use rustls::RootCertStore;
use serde_json::json;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::ReadHalf;
use tokio::io::WriteHalf;
use tokio::net::TcpStream;

pub const DEFAULT_URL: &str = "nats://127.0.0.1:4222";

/// The longest server control line accepted (INFO can be long)
const MAX_LINE: usize = 64 * 1024;

/// Messages pulled from a stream per request
const REPLAY_BATCH: u64 = 256;

/// How long a pull waits for new messages when following a stream
const FOLLOW_WAIT: Duration = Duration::from_secs(5);

/// How long the server keeps a replay consumer after the client goes away
const REPLAY_CONSUMER_IDLE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// `nats://host:port` or `tls://host:port`
    pub url: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub token: Option<String>,
    /// CA certificates to verify the server with; required for TLS
    pub ca_file: Option<Utf8PathBuf>,
    /// Client certificate and key, for servers that verify clients
    pub cert_file: Option<Utf8PathBuf>,
    pub key_file: Option<Utf8PathBuf>,
    /// Shown by the server in its logs and monitoring
    pub name: String,
    pub connect_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            url: DEFAULT_URL.to_string(),
            user: None,
            password: None,
            token: None,
            ca_file: None,
            cert_file: None,
            key_file: None,
            name: "tedge".to_string(),
            connect_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("Invalid server URL {0:?}: expected nats://host:port or tls://host:port")]
    InvalidUrl(String),

    #[error("Cannot connect to {url}")]
    Connect { url: String, source: std::io::Error },

    #[error("Timed out connecting to {0}")]
    ConnectTimeout(String),

    #[error("The server requires TLS: give a CA certificate with --ca-file")]
    TlsNeedsCa,

    #[error("TLS: {0}")]
    Tls(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("The server closed the connection")]
    Closed,

    #[error("Unexpected data from the server: {0}")]
    Protocol(String),

    #[error("Server error: {0}")]
    Server(String),

    #[error("No one is listening for requests on {0}")]
    NoResponders(String),

    #[error("No reply within {0:?}")]
    Timeout(Duration),

    #[error("JetStream: {0}")]
    JetStream(String),

    #[error(
        "No stream stores messages on {0}. Messages are kept only on subjects that a JetStream stream \
captures: set broker.stream.enable to true for those under the topic root (te.>), or create a stream, \
for example: tedge nats stream add APP --subject 'app.>'"
    )]
    NoStream(String),

    #[error("Several streams store messages on {subject}: {streams}; pick one with --stream")]
    SeveralStreams { subject: String, streams: String },
}

/// Message headers, as in NATS (`NATS/1.0` followed by `Name: value` lines)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
    /// Status code sent by the server, such as 503 for no responders
    pub status: Option<u16>,
    pub description: Option<String>,
    pub values: Vec<(String, String)>,
}

impl Headers {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = b"NATS/1.0".to_vec();
        if let Some(status) = self.status {
            out.extend_from_slice(format!(" {status}").as_bytes());
            if let Some(description) = &self.description {
                out.extend_from_slice(format!(" {description}").as_bytes());
            }
        }
        out.extend_from_slice(b"\r\n");
        for (name, value) in &self.values {
            out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out
    }

    pub fn decode(raw: &[u8]) -> Headers {
        let text = String::from_utf8_lossy(raw);
        let mut lines = text.split("\r\n");
        let mut headers = Headers::default();
        if let Some(first) = lines.next() {
            let mut parts = first.splitn(3, ' ');
            parts.next(); // NATS/1.0
            headers.status = parts.next().and_then(|s| s.parse().ok());
            headers.description = parts.next().map(str::to_string);
        }
        for line in lines.filter(|l| !l.is_empty()) {
            if let Some((name, value)) = line.split_once(':') {
                headers
                    .values
                    .push((name.trim().to_string(), value.trim().to_string()));
            }
        }
        headers
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedMessage {
    pub subject: String,
    pub sid: u64,
    pub reply: Option<String>,
    pub headers: Option<Headers>,
    pub payload: Bytes,
}

/// What JetStream answered to a message published with [Client::publish_jetstream]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubAck {
    /// The stream that stored the message
    pub stream: String,
    /// The message's sequence number in the stream
    pub seq: u64,
    /// Whether the stream had stored a message with the same Nats-Msg-Id
    /// already, and kept only that one
    pub duplicate: bool,
}

impl PubAck {
    /// Reads a JetStream publish acknowledgement; an error reply becomes
    /// [ClientError::JetStream]
    pub fn from_reply(payload: &[u8]) -> Result<PubAck, ClientError> {
        let value: Value = serde_json::from_slice(payload)
            .map_err(|e| ClientError::JetStream(format!("invalid publish acknowledgement: {e}")))?;
        if let Some(error) = value.get("error") {
            let description = error["description"].as_str().unwrap_or("unknown error");
            return Err(ClientError::JetStream(description.to_string()));
        }
        match (value["stream"].as_str(), value["seq"].as_u64()) {
            (Some(stream), Some(seq)) => Ok(PubAck {
                stream: stream.to_string(),
                seq,
                duplicate: value["duplicate"].as_bool().unwrap_or(false),
            }),
            _ => Err(ClientError::JetStream(format!(
                "invalid publish acknowledgement: {}",
                String::from_utf8_lossy(payload)
            ))),
        }
    }
}

/// A message replayed from a stream
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamMessage {
    pub subject: String,
    pub seq: u64,
    pub time: OffsetDateTime,
    pub headers: Option<Headers>,
    pub payload: Bytes,
    /// How many times the consumer has delivered this message (1 the first time)
    pub delivered: u64,
    /// Where to acknowledge the message; see [Client::ack]
    pub ack_subject: Option<String>,
}

/// How to answer a message from a consumer that expects acknowledgements
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckKind {
    /// Processed: do not deliver it again
    Ack,
    /// Not processed: deliver it again now
    Nak,
    /// Still being processed: restart the ack wait
    InProgress,
    /// Never deliver it again, even though it was not processed
    Term,
}

/// Where a replay starts
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayStart {
    /// The first stored message
    All,
    /// The last stored message
    Last,
    /// The last stored message of each subject
    LastPerSubject,
    /// Only messages stored from now on
    New,
    Sequence(u64),
    Time(OffsetDateTime),
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

enum ServerOp {
    Info,
    Msg(ReceivedMessage),
    Ping,
    Pong,
    Ok,
    Err(String),
}

pub struct Client {
    reader: ReadHalf<Box<dyn Io>>,
    writer: WriteHalf<Box<dyn Io>>,
    rbuf: BytesMut,
    /// Messages read while waiting for something else
    pending: VecDeque<ReceivedMessage>,
    next_sid: u64,
    /// Whether the server takes message headers
    headers: bool,
}

impl Client {
    pub async fn connect(options: &ClientOptions) -> Result<Client, ClientError> {
        tokio::time::timeout(options.connect_timeout, Client::connect_now(options))
            .await
            .map_err(|_| ClientError::ConnectTimeout(options.url.clone()))?
    }

    async fn connect_now(options: &ClientOptions) -> Result<Client, ClientError> {
        let (tls_url, host, port) = parse_url(&options.url)?;
        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|source| ClientError::Connect {
                url: options.url.clone(),
                source,
            })?;
        let _ = tcp.set_nodelay(true);

        // The server sends INFO in plain text, then the client upgrades to TLS.
        let mut tcp = tcp;
        let mut rbuf = BytesMut::with_capacity(4096);
        let info = loop {
            if let Some(line) = take_line(&mut rbuf)? {
                break line;
            }
            if tcp.read_buf(&mut rbuf).await? == 0 {
                return Err(ClientError::Closed);
            }
        };
        let info: Value = info
            .strip_prefix(b"INFO ")
            .and_then(|json| serde_json::from_slice(json).ok())
            .ok_or_else(|| ClientError::Protocol(String::from_utf8_lossy(&info).into_owned()))?;
        let tls_required = info["tls_required"].as_bool().unwrap_or(false);
        let headers = info["headers"].as_bool().unwrap_or(false);

        let stream: Box<dyn Io> = if tls_url || tls_required || options.ca_file.is_some() {
            Box::new(tls_handshake(tcp, &host, options).await?)
        } else {
            Box::new(tcp)
        };
        let (reader, writer) = tokio::io::split(stream);
        let mut client = Client {
            reader,
            writer,
            rbuf,
            pending: VecDeque::new(),
            next_sid: 1,
            headers,
        };

        let mut connect = json!({
            "verbose": false,
            "pedantic": false,
            "lang": "rust",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": 1,
            "headers": true,
            "no_responders": true,
            "name": options.name,
        });
        if let Some(user) = &options.user {
            connect["user"] = json!(user);
        }
        if let Some(password) = &options.password {
            connect["pass"] = json!(password);
        }
        if let Some(token) = &options.token {
            connect["auth_token"] = json!(token);
        }
        client
            .writer
            .write_all(format!("CONNECT {connect}\r\n").as_bytes())
            .await?;
        // The PONG confirms the server accepted the credentials.
        client.flush().await?;
        Ok(client)
    }

    /// Publishes a message; [Client::flush] confirms the server got it
    pub async fn publish(
        &mut self,
        subject: &str,
        reply: Option<&str>,
        headers: Option<&Headers>,
        payload: &[u8],
    ) -> Result<(), ClientError> {
        let reply = reply.map(|r| format!(" {r}")).unwrap_or_default();
        let mut out = Vec::with_capacity(subject.len() + payload.len() + 64);
        match headers {
            Some(headers) if self.headers => {
                let headers = headers.encode();
                out.extend_from_slice(
                    format!(
                        "HPUB {subject}{reply} {} {}\r\n",
                        headers.len(),
                        headers.len() + payload.len()
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(&headers);
            }
            Some(_) => {
                return Err(ClientError::Protocol(
                    "the server does not support headers".into(),
                ))
            }
            None => out.extend_from_slice(
                format!("PUB {subject}{reply} {}\r\n", payload.len()).as_bytes(),
            ),
        }
        out.extend_from_slice(payload);
        out.extend_from_slice(b"\r\n");
        self.writer.write_all(&out).await?;
        Ok(())
    }

    /// Subscribes to a subject (with wildcards), optionally in a queue group;
    /// returns the subscription id
    pub async fn subscribe(
        &mut self,
        subject: &str,
        queue: Option<&str>,
    ) -> Result<u64, ClientError> {
        let sid = self.next_sid;
        self.next_sid += 1;
        let queue = queue.map(|q| format!(" {q}")).unwrap_or_default();
        self.writer
            .write_all(format!("SUB {subject}{queue} {sid}\r\n").as_bytes())
            .await?;
        Ok(sid)
    }

    /// Ends a subscription, after `after` more messages if given
    pub async fn unsubscribe(&mut self, sid: u64, after: Option<u64>) -> Result<(), ClientError> {
        let after = after.map(|n| format!(" {n}")).unwrap_or_default();
        self.writer
            .write_all(format!("UNSUB {sid}{after}\r\n").as_bytes())
            .await?;
        Ok(())
    }

    /// Waits until the server has processed everything sent so far; reports
    /// errors such as permission violations
    pub async fn flush(&mut self) -> Result<(), ClientError> {
        self.writer.write_all(b"PING\r\n").await?;
        self.writer.flush().await?;
        loop {
            match self.read_op().await? {
                ServerOp::Pong => return Ok(()),
                ServerOp::Msg(msg) => self.pending.push_back(msg),
                ServerOp::Err(e) => return Err(ClientError::Server(e)),
                ServerOp::Ping => self.writer.write_all(b"PONG\r\n").await?,
                ServerOp::Info | ServerOp::Ok => {}
            }
        }
    }

    /// The next message for any subscription
    pub async fn next_message(&mut self) -> Result<ReceivedMessage, ClientError> {
        if let Some(msg) = self.pending.pop_front() {
            return Ok(msg);
        }
        self.writer.flush().await?;
        loop {
            match self.read_op().await? {
                ServerOp::Msg(msg) => return Ok(msg),
                ServerOp::Ping => self.writer.write_all(b"PONG\r\n").await?,
                ServerOp::Err(e) => return Err(ClientError::Server(e)),
                ServerOp::Pong | ServerOp::Info | ServerOp::Ok => {}
            }
        }
    }

    /// The next message for one subscription; others are kept for later
    async fn next_message_for(&mut self, sid: u64) -> Result<ReceivedMessage, ClientError> {
        if let Some(i) = self.pending.iter().position(|m| m.sid == sid) {
            return Ok(self.pending.remove(i).expect("just found"));
        }
        self.writer.flush().await?;
        loop {
            match self.read_op().await? {
                ServerOp::Msg(msg) if msg.sid == sid => return Ok(msg),
                ServerOp::Msg(msg) => self.pending.push_back(msg),
                ServerOp::Ping => self.writer.write_all(b"PONG\r\n").await?,
                ServerOp::Err(e) => return Err(ClientError::Server(e)),
                ServerOp::Pong | ServerOp::Info | ServerOp::Ok => {}
            }
        }
    }

    /// Sends a request and waits for the first reply
    pub async fn request(
        &mut self,
        subject: &str,
        headers: Option<&Headers>,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<ReceivedMessage, ClientError> {
        let inbox = new_inbox();
        let sid = self.subscribe(&inbox, None).await?;
        self.unsubscribe(sid, Some(1)).await?;
        self.publish(subject, Some(&inbox), headers, payload)
            .await?;
        let reply = tokio::time::timeout(timeout, self.next_message_for(sid))
            .await
            .map_err(|_| ClientError::Timeout(timeout))??;
        if reply.headers.as_ref().and_then(|h| h.status) == Some(503) {
            return Err(ClientError::NoResponders(subject.to_string()));
        }
        Ok(reply)
    }

    /// Publishes a message to be stored by a JetStream stream, and waits for
    /// the stream to acknowledge it; a rejection, such as a failed
    /// Nats-Expected-* check, becomes [ClientError::JetStream]
    pub async fn publish_jetstream(
        &mut self,
        subject: &str,
        headers: Option<&Headers>,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<PubAck, ClientError> {
        let reply = match self.request(subject, headers, payload, timeout).await {
            Err(ClientError::NoResponders(_)) => {
                return Err(ClientError::NoStream(subject.to_string()))
            }
            other => other?,
        };
        PubAck::from_reply(&reply.payload)
    }

    /// Sends a JetStream API request, such as `STREAM.INFO.<name>` (the part
    /// after `$JS.API.`), and returns the JSON reply; an error reply becomes
    /// [ClientError::JetStream]
    pub async fn jetstream_api(&mut self, api: &str, body: Value) -> Result<Value, ClientError> {
        let payload = if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        };
        let subject = format!("$JS.API.{api}");
        let reply = match self
            .request(&subject, None, &payload, Duration::from_secs(5))
            .await
        {
            Err(ClientError::NoResponders(_)) => {
                return Err(ClientError::JetStream("JetStream is not enabled".into()))
            }
            other => other?,
        };
        let value: Value = serde_json::from_slice(&reply.payload)
            .map_err(|e| ClientError::JetStream(format!("invalid reply: {e}")))?;
        if let Some(error) = value.get("error") {
            let description = error["description"].as_str().unwrap_or("unknown error");
            return Err(ClientError::JetStream(description.to_string()));
        }
        Ok(value)
    }

    /// Creates the stream described by `config` (a JetStream stream
    /// configuration), or updates it to `config` if it exists; returns
    /// whether it was created
    pub async fn ensure_stream(&mut self, config: Value) -> Result<bool, ClientError> {
        let name = config["name"]
            .as_str()
            .ok_or_else(|| ClientError::JetStream("the stream has no name".into()))?
            .to_string();
        match self
            .jetstream_api(&format!("STREAM.INFO.{name}"), Value::Null)
            .await
        {
            Ok(_) => {
                self.jetstream_api(&format!("STREAM.UPDATE.{name}"), config)
                    .await?;
                Ok(false)
            }
            Err(ClientError::JetStream(_)) => {
                self.jetstream_api(&format!("STREAM.CREATE.{name}"), config)
                    .await?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    /// The one stream that stores messages on `subject`
    pub async fn stream_for(&mut self, subject: &str) -> Result<String, ClientError> {
        let reply = self
            .jetstream_api("STREAM.NAMES", json!({"subject": subject}))
            .await?;
        let names: Vec<String> = reply["streams"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        match names.as_slice() {
            [] => Err(ClientError::NoStream(subject.to_string())),
            [one] => Ok(one.clone()),
            several => Err(ClientError::SeveralStreams {
                subject: subject.to_string(),
                streams: several.join(", "),
            }),
        }
    }

    /// Starts replaying the messages a stream holds on `filter`
    pub async fn replay(
        &mut self,
        stream: &str,
        filter: &str,
        start: ReplayStart,
        follow: bool,
    ) -> Result<Replay, ClientError> {
        let mut config = json!({
            "ack_policy": "none",
            "filter_subject": filter,
            "inactive_threshold": REPLAY_CONSUMER_IDLE.as_nanos() as u64,
            "mem_storage": true,
            "num_replicas": 1,
        });
        match start {
            ReplayStart::All => config["deliver_policy"] = json!("all"),
            ReplayStart::Last => config["deliver_policy"] = json!("last"),
            ReplayStart::LastPerSubject => config["deliver_policy"] = json!("last_per_subject"),
            ReplayStart::New => config["deliver_policy"] = json!("new"),
            ReplayStart::Sequence(seq) => {
                config["deliver_policy"] = json!("by_start_sequence");
                config["opt_start_seq"] = json!(seq);
            }
            ReplayStart::Time(time) => {
                config["deliver_policy"] = json!("by_start_time");
                config["opt_start_time"] = json!(time
                    .format(&time::format_description::well_known::Rfc3339)
                    .map_err(|e| ClientError::JetStream(e.to_string()))?);
            }
        }
        let reply = self
            .jetstream_api(
                &format!("CONSUMER.CREATE.{stream}"),
                json!({"stream_name": stream, "config": config}),
            )
            .await?;
        let consumer = reply["name"]
            .as_str()
            .ok_or_else(|| ClientError::JetStream("no consumer name in reply".into()))?
            .to_string();
        let inbox = new_inbox();
        let sid = self.subscribe(&inbox, None).await?;
        Ok(Replay {
            stream: stream.to_string(),
            consumer,
            inbox,
            sid,
            follow,
            batch: REPLAY_BATCH,
            owned: true,
            remaining: 0,
            done: false,
        })
    }

    /// Starts pulling messages from an existing consumer of a stream, `batch`
    /// at a time; read them with [Client::replay_next], and acknowledge them
    /// with [Client::ack] if the consumer expects it. The consumer is kept
    /// when the pull ends.
    pub async fn consume(
        &mut self,
        stream: &str,
        consumer: &str,
        batch: u64,
        follow: bool,
    ) -> Result<Replay, ClientError> {
        let inbox = new_inbox();
        let sid = self.subscribe(&inbox, None).await?;
        Ok(Replay {
            stream: stream.to_string(),
            consumer: consumer.to_string(),
            inbox,
            sid,
            follow,
            batch: batch.clamp(1, REPLAY_BATCH),
            owned: false,
            remaining: 0,
            done: false,
        })
    }

    /// Answers a message pulled from a consumer that expects acknowledgements
    pub async fn ack(&mut self, msg: &StreamMessage, kind: AckKind) -> Result<(), ClientError> {
        let Some(subject) = &msg.ack_subject else {
            return Ok(());
        };
        let body: &[u8] = match kind {
            AckKind::Ack => b"+ACK",
            AckKind::Nak => b"-NAK",
            AckKind::InProgress => b"+WPI",
            AckKind::Term => b"+TERM",
        };
        let subject = subject.clone();
        self.publish(&subject, None, None, body).await
    }

    /// The next replayed message, or `None` once the stream has no more
    /// (unless following it)
    pub async fn replay_next(
        &mut self,
        replay: &mut Replay,
    ) -> Result<Option<StreamMessage>, ClientError> {
        loop {
            if replay.done {
                return Ok(None);
            }
            if replay.remaining == 0 {
                let request = if replay.follow {
                    json!({"batch": replay.batch, "expires": FOLLOW_WAIT.as_nanos() as u64})
                } else {
                    json!({"batch": replay.batch, "no_wait": true})
                };
                let subject = format!(
                    "$JS.API.CONSUMER.MSG.NEXT.{}.{}",
                    replay.stream, replay.consumer
                );
                let body = request.to_string();
                let inbox = replay.inbox.clone();
                self.publish(&subject, Some(&inbox), None, body.as_bytes())
                    .await?;
                replay.remaining = replay.batch;
            }
            let msg = self.next_message_for(replay.sid).await?;
            if let Some(status) = msg.headers.as_ref().and_then(|h| h.status) {
                match status {
                    // Heartbeat or flow control
                    100 => continue,
                    // No more messages for now, or the pull expired
                    404 | 408 if replay.follow => {
                        replay.remaining = 0;
                        continue;
                    }
                    404 | 408 => {
                        replay.done = true;
                        return Ok(None);
                    }
                    // The batch is complete or the request was replaced
                    409 => {
                        replay.remaining = 0;
                        continue;
                    }
                    _ => {
                        let description =
                            msg.headers.and_then(|h| h.description).unwrap_or_default();
                        return Err(ClientError::JetStream(format!("{status} {description}")));
                    }
                }
            }
            replay.remaining = replay.remaining.saturating_sub(1);
            let meta =
                msg.reply.as_deref().and_then(ack_metadata).ok_or_else(|| {
                    ClientError::Protocol("replayed message without metadata".into())
                })?;
            if !replay.follow && meta.pending == 0 {
                replay.done = true;
            }
            return Ok(Some(StreamMessage {
                subject: msg.subject,
                seq: meta.stream_seq,
                time: OffsetDateTime::from_unix_timestamp_nanos(i128::from(meta.timestamp))
                    .unwrap_or(OffsetDateTime::UNIX_EPOCH),
                headers: msg.headers,
                payload: msg.payload,
                delivered: meta.delivered,
                ack_subject: msg.reply,
            }));
        }
    }

    /// Removes the replay's consumer (the server also removes it when idle)
    pub async fn end_replay(&mut self, replay: Replay) -> Result<(), ClientError> {
        self.unsubscribe(replay.sid, None).await?;
        if !replay.owned {
            // Delivers the acknowledgements sent so far
            return self.flush().await;
        }
        self.jetstream_api(
            &format!("CONSUMER.DELETE.{}.{}", replay.stream, replay.consumer),
            Value::Null,
        )
        .await?;
        Ok(())
    }

    async fn read_op(&mut self) -> Result<ServerOp, ClientError> {
        loop {
            if let Some(op) = parse_op(&mut self.rbuf)? {
                return Ok(op);
            }
            if self.reader.read_buf(&mut self.rbuf).await? == 0 {
                return Err(ClientError::Closed);
            }
        }
    }
}

/// A replay in progress; see [Client::replay]
pub struct Replay {
    stream: String,
    consumer: String,
    inbox: String,
    sid: u64,
    follow: bool,
    /// Messages asked for in each pull request
    batch: u64,
    /// Whether the consumer was made for this replay, and is deleted at its end
    owned: bool,
    /// Messages still to come for the last pull request
    remaining: u64,
    done: bool,
}

struct AckMetadata {
    delivered: u64,
    stream_seq: u64,
    timestamp: u64,
    pending: u64,
}

/// Reads the metadata in a JetStream ack subject, in either of its forms:
/// `$JS.ACK.<stream>.<consumer>.<delivered>.<sseq>.<dseq>.<ts>.<pending>`, or
/// the same with a domain and account hash after `ACK` and a token at the end
fn ack_metadata(reply: &str) -> Option<AckMetadata> {
    let tokens: Vec<&str> = reply.split('.').collect();
    let numbers = match tokens.len() {
        9 => &tokens[4..9],
        n if n >= 12 => &tokens[6..11],
        _ => return None,
    };
    Some(AckMetadata {
        delivered: numbers[0].parse().ok()?,
        stream_seq: numbers[1].parse().ok()?,
        timestamp: numbers[3].parse().ok()?,
        pending: numbers[4].parse().ok()?,
    })
}

fn new_inbox() -> String {
    format!(
        "_INBOX.{:016x}{:016x}",
        fastrand::u64(..),
        fastrand::u64(..)
    )
}

/// Returns whether the URL asks for TLS, and the host and port
fn parse_url(url: &str) -> Result<(bool, String, u16), ClientError> {
    let invalid = || ClientError::InvalidUrl(url.to_string());
    let (tls, rest) = match url.split_once("://") {
        Some(("nats", rest)) => (false, rest),
        Some(("tls", rest)) => (true, rest),
        Some(_) => return Err(invalid()),
        None => (false, url),
    };
    let rest = rest.trim_end_matches('/');
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || host.starts_with('[') => {
            (host, port.parse().map_err(|_| invalid())?)
        }
        _ => (rest, 4222),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return Err(invalid());
    }
    Ok((tls, host.to_string(), port))
}

async fn tls_handshake(
    tcp: TcpStream,
    host: &str,
    options: &ClientOptions,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, ClientError> {
    let tls_error = |e: &dyn std::fmt::Display| ClientError::Tls(e.to_string());
    let ca_file = options.ca_file.as_ref().ok_or(ClientError::TlsNeedsCa)?;
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca_file).map_err(|e| tls_error(&e))? {
        roots
            .add(cert.map_err(|e| tls_error(&e))?)
            .map_err(|e| tls_error(&e))?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| tls_error(&e))?
        .with_root_certificates(roots);
    let config = match (&options.cert_file, &options.key_file) {
        (Some(cert_file), Some(key_file)) => {
            let certs = CertificateDer::pem_file_iter(cert_file)
                .map_err(|e| tls_error(&e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| tls_error(&e))?;
            let key = PrivateKeyDer::from_pem_file(key_file).map_err(|e| tls_error(&e))?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| tls_error(&e))?
        }
        (None, None) => builder.with_no_client_auth(),
        _ => {
            return Err(ClientError::Tls(
                "a client certificate needs both --cert-file and --key-file".into(),
            ))
        }
    };
    let name = ServerName::try_from(host.to_string()).map_err(|e| tls_error(&e))?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|e| tls_error(&e))
}

/// Takes one `\r\n`-terminated line from the buffer, without the terminator
fn take_line(buf: &mut BytesMut) -> Result<Option<Bytes>, ClientError> {
    match buf.windows(2).position(|w| w == b"\r\n") {
        Some(end) => {
            let line = buf.split_to(end).freeze();
            buf.advance(2);
            Ok(Some(line))
        }
        None if buf.len() > MAX_LINE => Err(ClientError::Protocol("control line too long".into())),
        None => Ok(None),
    }
}

/// Parses one server operation from the buffer, if it holds a whole one
fn parse_op(buf: &mut BytesMut) -> Result<Option<ServerOp>, ClientError> {
    let Some(end) = buf.windows(2).position(|w| w == b"\r\n") else {
        if buf.len() > MAX_LINE {
            return Err(ClientError::Protocol("control line too long".into()));
        }
        return Ok(None);
    };
    let line = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut args = line.split_ascii_whitespace();
    let op = args.next().unwrap_or_default().to_ascii_uppercase();
    let bad = || ClientError::Protocol(line.clone());
    let parsed = match op.as_str() {
        "MSG" | "HMSG" => {
            let args: Vec<&str> = args.collect();
            let with_headers = op == "HMSG";
            // MSG <subject> <sid> [reply] <size>
            // HMSG <subject> <sid> [reply] <header size> <total size>
            let sizes = if with_headers { 2 } else { 1 };
            if args.len() < 2 + sizes || args.len() > 3 + sizes {
                return Err(bad());
            }
            let total: usize = args[args.len() - 1].parse().map_err(|_| bad())?;
            let header_len: usize = if with_headers {
                args[args.len() - 2].parse().map_err(|_| bad())?
            } else {
                0
            };
            if header_len > total {
                return Err(bad());
            }
            // Wait for the whole payload and its \r\n
            if buf.len() < end + 2 + total + 2 {
                return Ok(None);
            }
            let reply = (args.len() == 3 + sizes).then(|| args[2].to_string());
            let subject = args[0].to_string();
            let sid = args[1].parse().map_err(|_| bad())?;
            buf.advance(end + 2);
            let mut body = buf.split_to(total).freeze();
            buf.advance(2);
            let headers = with_headers.then(|| Headers::decode(&body.split_to(header_len)));
            ServerOp::Msg(ReceivedMessage {
                subject,
                sid,
                reply,
                headers,
                payload: body,
            })
        }
        "PING" => ServerOp::Ping,
        "PONG" => ServerOp::Pong,
        "+OK" => ServerOp::Ok,
        "-ERR" => {
            let message = line[4..].trim().trim_matches('\'').to_string();
            ServerOp::Err(message)
        }
        "INFO" => ServerOp::Info,
        _ => return Err(bad()),
    };
    if !matches!(parsed, ServerOp::Msg(_)) {
        buf.advance(end + 2);
    }
    Ok(Some(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn parse_all(input: &[u8]) -> Vec<String> {
        let mut buf = BytesMut::from(input);
        let mut out = Vec::new();
        while let Some(op) = parse_op(&mut buf).unwrap() {
            out.push(match op {
                ServerOp::Msg(m) => format!(
                    "{} {} {:?} {:?} {:?}",
                    m.subject,
                    m.sid,
                    m.reply,
                    m.headers.map(|h| (h.status, h.values)),
                    m.payload
                ),
                ServerOp::Ping => "PING".into(),
                ServerOp::Pong => "PONG".into(),
                ServerOp::Ok => "+OK".into(),
                ServerOp::Err(e) => format!("ERR {e}"),
                ServerOp::Info => "INFO".into(),
            });
        }
        out
    }

    #[test]
    fn parses_server_operations() {
        let input = b"INFO {}\r\nMSG a.b 1 5\r\nhello\r\nMSG a.b 2 inbox.1 0\r\n\r\n\
HMSG c 3 22 24\r\nNATS/1.0 503\r\nA: 1\r\n\r\nhi\r\nPING\r\n-ERR 'Permissions Violation'\r\n";
        assert_eq!(
            parse_all(input),
            vec![
                "INFO".to_string(),
                "a.b 1 None None b\"hello\"".to_string(),
                "a.b 2 Some(\"inbox.1\") None b\"\"".to_string(),
                "c 3 None Some((Some(503), [(\"A\", \"1\")])) b\"hi\"".to_string(),
                "PING".to_string(),
                "ERR Permissions Violation".to_string(),
            ]
        );
    }

    #[test]
    fn waits_for_a_whole_message() {
        let mut buf = BytesMut::from(&b"MSG a 1 10\r\nhello"[..]);
        assert!(parse_op(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"world\r\n");
        assert!(matches!(
            parse_op(&mut buf).unwrap(),
            Some(ServerOp::Msg(_))
        ));
        assert!(buf.is_empty());
    }

    #[test]
    fn encodes_and_decodes_headers() {
        let headers = Headers {
            status: None,
            description: None,
            values: vec![("Nats-Msg-Id".into(), "42".into())],
        };
        let encoded = headers.encode();
        assert_eq!(encoded, b"NATS/1.0\r\nNats-Msg-Id: 42\r\n\r\n");
        assert_eq!(Headers::decode(&encoded), headers);
        assert_eq!(Headers::decode(&encoded).get("nats-msg-id"), Some("42"));
    }

    #[test]
    fn reads_both_forms_of_ack_metadata() {
        let v1 = ack_metadata("$JS.ACK.S.C.1.42.7.1700000000000000000.3").unwrap();
        assert_eq!(
            (v1.stream_seq, v1.timestamp, v1.pending),
            (42, 1_700_000_000_000_000_000, 3)
        );
        let v2 = ack_metadata("$JS.ACK.dom.hash.S.C.1.42.7.1700000000000000000.0.tok").unwrap();
        assert_eq!((v2.stream_seq, v2.pending), (42, 0));
        assert!(ack_metadata("_INBOX.x").is_none());
    }

    #[test]
    fn reads_publish_acknowledgements() {
        assert_eq!(
            PubAck::from_reply(br#"{"stream":"S","seq":4}"#).unwrap(),
            PubAck {
                stream: "S".into(),
                seq: 4,
                duplicate: false
            }
        );
        assert!(
            PubAck::from_reply(br#"{"stream":"S","seq":4,"duplicate":true}"#)
                .unwrap()
                .duplicate
        );
        let error = PubAck::from_reply(
            br#"{"error":{"code":400,"err_code":10071,"description":"wrong last sequence: 3"}}"#,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "JetStream: wrong last sequence: 3");
        assert!(PubAck::from_reply(b"hello").is_err());
        assert!(PubAck::from_reply(b"{}").is_err());
    }

    #[test]
    fn parses_server_urls() {
        assert_eq!(
            parse_url("nats://127.0.0.1:4222").unwrap(),
            (false, "127.0.0.1".into(), 4222)
        );
        assert_eq!(
            parse_url("tls://broker.local").unwrap(),
            (true, "broker.local".into(), 4222)
        );
        assert_eq!(
            parse_url("localhost:5222").unwrap(),
            (false, "localhost".into(), 5222)
        );
        assert_eq!(
            parse_url("nats://[::1]:4222").unwrap(),
            (false, "::1".into(), 4222)
        );
        assert!(parse_url("http://x").is_err());
    }
}
