//! The connection of one remote: connect, exchange interest and messages,
//! and reconnect when the connection is lost

use super::config::redact;
use super::config::RemoteTls;
use super::config::RemoteUrl;
use super::creds::Credentials;
use super::perms::HubPermissions;
use super::proto;
use super::proto::HubOp;
use super::InterestKey;
use super::Leaf;
use super::Outbound;
use super::Remote;
use crate::protocol::Message;
use crate::server::Broker;
use crate::server::COMPATIBLE_NATS_VERSION;
use anyhow::bail;
use anyhow::Context;
use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use rustls::RootCertStore;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// nats-server's defaults: a PING every 2 minutes, closed after 2 unanswered
const PING_INTERVAL: Duration = Duration::from_secs(120);
const MAX_PINGS_OUT: u32 = 2;
/// Largest message accepted from a hub that does not say
const DEFAULT_MAX_PAYLOAD: usize = 1024 * 1024;
const READ_BUFFER: usize = 4096;
const WRITE_BATCH: usize = 64 * 1024;
/// nats-server's default `write_deadline`: a hub that takes no data for this
/// long is disconnected as a slow consumer
#[cfg(not(test))]
const WRITE_DEADLINE: Duration = Duration::from_secs(10);
#[cfg(test)]
const WRITE_DEADLINE: Duration = Duration::from_secs(1);
/// How long the hub has to confirm the connection after CONNECT (the INFO
/// with `connect_info`, which carries the leaf user's permissions)
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);
/// nats-server's delay before reconnecting after the hub reported a
/// permissions violation, a loop or another leaf with the same name
const RECONNECT_AFTER_VIOLATION: Duration = Duration::from_secs(30);

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Keeps the remote connected until shutdown
pub(super) async fn run(
    leaf: Arc<Leaf>,
    remote: Arc<Remote>,
    broker: Arc<Broker>,
    mut rx: mpsc::Receiver<Outbound>,
    shutdown: CancellationToken,
) {
    let name = leaf.name(&broker);
    let mut attempt = 0usize;
    let mut failing = false;
    loop {
        let url = &remote.config.urls[attempt % remote.config.urls.len()];
        attempt = attempt.wrapping_add(1);
        let mut session = Session {
            leaf: &leaf,
            remote: &remote,
            broker: &broker,
            url,
            name: &name,
            sent: HashMap::new(),
            pings_out: 0,
            max_payload: DEFAULT_MAX_PAYLOAD,
            headers: false,
            established: false,
            last_err: None,
            retry_after: None,
        };
        let result = tokio::select! {
            result = session.run(&mut rx) => result,
            _ = shutdown.cancelled() => Ok(()),
        };
        let established = session.established;
        let retry_after = session.retry_after;
        remote.disconnected();
        // What was queued for the lost connection is not sent to the next one.
        while let Ok(out) = rx.try_recv() {
            remote.dequeued(&out);
        }
        if shutdown.is_cancelled() {
            return;
        }
        match result {
            Ok(()) => info!("Leafnode connection to {} closed", redact(url)),
            // Say why the first time; keep quiet while the hub stays away.
            Err(e) if established || !failing => {
                warn!("Leafnode connection to {}: {e:#}", redact(url));
            }
            Err(e) => debug!("Leafnode connection to {}: {e:#}", redact(url)),
        }
        failing = !established;
        // A little jitter, so leaves of a restarted hub do not all reconnect at once
        let delay = retry_after.map_or(leaf.reconnect, |d| d.max(leaf.reconnect));
        let jitter = delay.mul_f64(fastrand::f64() * 0.1);
        tokio::select! {
            _ = tokio::time::sleep(delay + jitter) => {}
            _ = shutdown.cancelled() => return,
        }
    }
}

struct Session<'a> {
    leaf: &'a Arc<Leaf>,
    remote: &'a Arc<Remote>,
    broker: &'a Arc<Broker>,
    url: &'a str,
    name: &'a str,
    /// The interest announced to the hub on this connection
    sent: HashMap<InterestKey, u32>,
    pings_out: u32,
    max_payload: usize,
    /// The hub takes headers
    headers: bool,
    /// The hub accepted the connection: interest is exchanged from then on
    established: bool,
    /// The last -ERR from the hub, which closes the connection after it
    last_err: Option<String>,
    /// Wait at least this long before reconnecting
    retry_after: Option<Duration>,
}

impl Session<'_> {
    async fn run(&mut self, rx: &mut mpsc::Receiver<Outbound>) -> anyhow::Result<()> {
        let url = RemoteUrl::parse(self.url)?;
        let tls = self.remote.config.tls.as_ref();
        let credentials = match &self.remote.config.credentials {
            Some(path) => Some(Credentials::load(path)?),
            None => None,
        };
        let tcp = tokio::time::timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((url.host.as_str(), url.port)),
        )
        .await
        .context("timed out connecting")?
        .context("cannot connect")?;
        let _ = tcp.set_nodelay(true);

        let mut rbuf = BytesMut::with_capacity(READ_BUFFER);
        let (stream, info): (Box<dyn Io>, Value) = match tls {
            Some(tls) if tls.handshake_first => {
                let mut stream = tls_connect(tcp, &url.host, tls).await?;
                let info = read_info(&mut stream, &mut rbuf).await?;
                (Box::new(stream), info)
            }
            _ => {
                let mut tcp = tcp;
                let info = read_info(&mut tcp, &mut rbuf).await?;
                let tls_required = info["tls_required"].as_bool().unwrap_or(false);
                match tls {
                    Some(tls) => (Box::new(tls_connect(tcp, &url.host, tls).await?), info),
                    None if tls_required => {
                        let tls = RemoteTls::default();
                        (Box::new(tls_connect(tcp, &url.host, &tls).await?), info)
                    }
                    None => (Box::new(tcp), info),
                }
            }
        };
        if let Some(max) = info["max_payload"].as_u64() {
            self.max_payload = usize::try_from(max).unwrap_or(usize::MAX);
        }
        self.headers = info["headers"].as_bool().unwrap_or(false);
        // A hub that says so confirms the connection with a second INFO,
        // which carries the leaf user's permissions: interest is announced
        // only then, so that it keeps to them.
        let info_on_connect = info["info_on_connect"].as_bool().unwrap_or(false);
        let connect = self.connect_options(&url, &info, credentials.as_ref())?;

        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut wbuf = BytesMut::new();
        wbuf.extend_from_slice(format!("CONNECT {connect}\r\n").as_bytes());
        if !info_on_connect {
            self.confirmed(&info, &mut wbuf);
        }

        let max_in = self.max_payload.max(self.broker.config.max_payload);
        let now = tokio::time::Instant::now();
        let mut ping = tokio::time::interval_at(now + PING_INTERVAL, PING_INTERVAL);
        let confirm_deadline = now + CONFIRM_TIMEOUT;
        // What is being written; `wbuf` collects what comes next. Reading
        // goes on while a write waits, so the hub's PINGs are still seen.
        let mut out = Bytes::new();
        let mut flush = false;
        let mut progress = now;
        loop {
            if out.is_empty() && !wbuf.is_empty() {
                out = wbuf.split().freeze();
                if wbuf.capacity() > 4 * WRITE_BATCH {
                    wbuf = BytesMut::new();
                }
                progress = tokio::time::Instant::now();
            }
            let writing = !out.is_empty() || flush;
            tokio::select! {
                read = reader.read_buf(&mut rbuf) => {
                    if read? == 0 {
                        match self.last_err.take() {
                            Some(e) => bail!("the hub closed the connection: {e}"),
                            None => bail!("the hub closed the connection"),
                        }
                    }
                    while let Some(op) = proto::parse(&mut rbuf, max_in)? {
                        self.handle(op, &mut wbuf)?;
                    }
                    if rbuf.is_empty() && rbuf.capacity() > 16 * READ_BUFFER {
                        rbuf = BytesMut::with_capacity(READ_BUFFER);
                    }
                }
                written = write_or_flush(&mut writer, &out), if writing => {
                    let n = written?;
                    if out.is_empty() {
                        flush = false;
                    } else if n == 0 {
                        bail!("the hub closed the connection");
                    } else {
                        out.advance(n);
                        flush = out.is_empty();
                        progress = tokio::time::Instant::now();
                    }
                }
                _ = tokio::time::sleep_until(progress + WRITE_DEADLINE), if writing => {
                    bail!(
                        "slow consumer: the hub took no data for {}s (write deadline exceeded)",
                        WRITE_DEADLINE.as_secs()
                    );
                }
                // Only as much as one batch is encoded ahead of the writer;
                // the rest waits in the queue, which is bounded in bytes.
                Some(out) = rx.recv(), if wbuf.len() < WRITE_BATCH => {
                    self.encode(out, &mut wbuf);
                    while wbuf.len() < WRITE_BATCH {
                        let Ok(out) = rx.try_recv() else { break };
                        self.encode(out, &mut wbuf);
                    }
                }
                _ = ping.tick() => {
                    if self.pings_out >= MAX_PINGS_OUT {
                        bail!("the hub did not answer PING (stale connection)");
                    }
                    self.pings_out += 1;
                    wbuf.extend_from_slice(b"PING\r\n");
                }
                _ = tokio::time::sleep_until(confirm_deadline), if !self.established => {
                    bail!(
                        "the hub did not confirm the connection within {}s",
                        CONFIRM_TIMEOUT.as_secs()
                    );
                }
            }
            if self.established && self.remote.resync.swap(false, Ordering::AcqRel) {
                self.sync_all(&mut wbuf);
            }
        }
    }

    /// The hub accepted the connection: from now on, interest changes are
    /// queued for it, and what was subscribed before is announced now
    fn confirmed(&mut self, info: &Value, wbuf: &mut BytesMut) {
        self.established = true;
        self.remote.connected.store(true, Ordering::Release);
        self.remote.resync.store(false, Ordering::Release);
        self.sync_all(wbuf);
        info!(
            "Leafnode connection to {} (server {}) established",
            redact(self.url),
            info["server_name"].as_str().unwrap_or("?")
        );
    }

    /// The leaf's CONNECT, with the credentials the hub asks for
    fn connect_options(
        &self,
        url: &RemoteUrl,
        info: &Value,
        credentials: Option<&Credentials>,
    ) -> anyhow::Result<Value> {
        let mut connect = json!({
            "version": COMPATIBLE_NATS_VERSION,
            "server_id": self.broker.server_id(),
            "name": self.name,
            "cluster": self.name,
            "headers": true,
            "jetstream": self.leaf.local_js,
            "compress_mode": "off",
            "remote_account": "$G",
            "protocol": 1,
        });
        if let Some(domain) = self.leaf.domain() {
            connect["domain"] = json!(domain);
        }
        if let Some(creds) = credentials {
            let Some(nonce) = info["nonce"].as_str() else {
                bail!("the hub sent no nonce to sign with the credentials");
            };
            connect["jwt"] = json!(creds.jwt);
            connect["sig"] = json!(creds.sign(nonce.as_bytes()));
        }
        match (&url.user, &url.password) {
            (Some(user), Some(password)) => {
                connect["user"] = json!(user);
                connect["pass"] = json!(password);
            }
            (Some(token), None) => connect["auth_token"] = json!(token),
            _ => {}
        }
        Ok(connect)
    }

    fn handle(&mut self, op: HubOp, wbuf: &mut BytesMut) -> anyhow::Result<()> {
        match op {
            HubOp::Ping => wbuf.extend_from_slice(b"PONG\r\n"),
            HubOp::Pong => self.pings_out = 0,
            HubOp::Ok => {}
            HubOp::Info(info) => {
                let info: Value = serde_json::from_slice(&info).unwrap_or_default();
                // Permissions come with the INFO that confirms the
                // connection, and again whenever they change.
                let perms = HubPermissions::from_info(&info);
                let changed = perms.is_some();
                if let Some(perms) = perms {
                    self.remote.set_perms(perms);
                }
                if !self.established {
                    if info["connect_info"].as_bool().unwrap_or(false) {
                        self.confirmed(&info, wbuf);
                    }
                } else if changed {
                    self.sync_all(wbuf);
                }
            }
            // The hub closes the connection after an error; the reason is
            // reported then. As nats-server, wait longer before coming back
            // after a violation, which would happen again at once.
            HubOp::Err(mut e) => {
                if e.contains("Duplicate Remote LeafNode") {
                    self.retry_after = Some(RECONNECT_AFTER_VIOLATION);
                    e.push_str(": another broker has the name ");
                    e.push_str(self.name);
                }
                if e.contains("Permissions Violation")
                    || e.contains("Loop detected")
                    || e.contains("same cluster name")
                    // The port for clients rather than leafnodes
                    || e.contains("Unknown Protocol Operation")
                {
                    self.retry_after = Some(RECONNECT_AFTER_VIOLATION);
                }
                debug!("Leafnode connection to {}: -ERR {e}", redact(self.url));
                self.last_err = Some(e);
            }
            HubOp::Sub { subject, queue } => self.remote.hub_subscribed(subject, queue),
            HubOp::Unsub { subject, queue } => self.remote.hub_unsubscribed((subject, queue)),
            HubOp::Msg(m) => {
                if !self.leaf.may_import(self.remote, &m.route) {
                    return Ok(());
                }
                let msg = Message {
                    subject: m.subject.unwrap_or_else(|| m.route.clone()),
                    reply: m.reply,
                    headers: m.headers,
                    payload: m.payload,
                };
                self.broker
                    .publish_from_leaf(msg, m.route, self.remote.id, &m.queues);
            }
        }
        Ok(())
    }

    fn encode(&mut self, out: Outbound, wbuf: &mut BytesMut) {
        self.remote.dequeued(&out);
        match out {
            Outbound::Msg {
                route, msg, queues, ..
            } => {
                let size = msg.payload.len() + msg.headers.as_ref().map_or(0, |h| h.len());
                if size > self.max_payload {
                    debug!(
                        "Not forwarding a message of {size} bytes on {:?} to the hub, whose limit is {}",
                        String::from_utf8_lossy(&route),
                        self.max_payload
                    );
                    return;
                }
                let reply = msg.reply.as_ref().map(|r| self.leaf.exported_reply(r));
                let msg_headers = msg.headers.as_deref().filter(|_| self.headers);
                proto::encode_msg(
                    wbuf,
                    &route,
                    &msg.subject,
                    reply.as_deref(),
                    &queues,
                    msg_headers,
                    &msg.payload,
                );
            }
            Outbound::Interest(key) => {
                let wanted = self.leaf.wanted(self.remote, &key);
                self.announce(key, wanted, wbuf);
            }
        }
    }

    /// Announces everything that changed since the last announcement
    fn sync_all(&mut self, wbuf: &mut BytesMut) {
        let wanted = self.leaf.wanted_all(self.remote);
        let gone: Vec<InterestKey> = self
            .sent
            .keys()
            .filter(|k| !wanted.contains_key(*k))
            .cloned()
            .collect();
        for key in gone {
            self.announce(key, 0, wbuf);
        }
        for (key, weight) in wanted {
            self.announce(key, weight, wbuf);
        }
    }

    /// Sends LS+ or LS- if `wanted` differs from what the hub was told
    fn announce(&mut self, key: InterestKey, wanted: u32, wbuf: &mut BytesMut) {
        let sent = self.sent.get(&key).copied().unwrap_or(0);
        if sent == wanted {
            return;
        }
        if wanted == 0 {
            proto::encode_unsub(wbuf, &key.0, key.1.as_deref());
            self.sent.remove(&key);
            return;
        }
        match &key.1 {
            Some(queue) => proto::encode_sub(wbuf, &key.0, Some((queue, wanted))),
            None if sent == 0 => proto::encode_sub(wbuf, &key.0, None),
            None => {}
        }
        self.sent.insert(key, wanted);
    }
}

/// Writes some of `out`, or flushes what was written when it is empty
/// (TLS keeps data until then); cancel safe, for use in `select!`
async fn write_or_flush<W: AsyncWrite + Unpin>(
    writer: &mut W,
    out: &[u8],
) -> std::io::Result<usize> {
    if out.is_empty() {
        writer.flush().await?;
        Ok(0)
    } else {
        writer.write(out).await
    }
}

/// Reads the hub's INFO, the first line it sends
async fn read_info<S: AsyncRead + Unpin>(
    stream: &mut S,
    rbuf: &mut BytesMut,
) -> anyhow::Result<Value> {
    let read = async {
        loop {
            if let Some(end) = rbuf.windows(2).position(|w| w == b"\r\n") {
                let line = rbuf.split_to(end + 2);
                let line = &line[..end];
                let Some(json) = line.strip_prefix(b"INFO ") else {
                    bail!(
                        "expected INFO from the hub, got {:?}",
                        String::from_utf8_lossy(&line[..line.len().min(128)])
                    );
                };
                return serde_json::from_slice(json).context("invalid INFO from the hub");
            }
            if rbuf.len() > 64 * 1024 {
                bail!("INFO from the hub is too long");
            }
            if stream.read_buf(rbuf).await? == 0 {
                bail!("the hub closed the connection before INFO");
            }
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, read)
        .await
        .context("timed out waiting for INFO from the hub")?
}

async fn tls_connect(
    tcp: TcpStream,
    host: &str,
    tls: &RemoteTls,
) -> anyhow::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let config = tls_config(tls)?;
    let name = ServerName::try_from(host.to_string()).context("invalid host name for TLS")?;
    tokio::time::timeout(
        tls.timeout,
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .context("TLS handshake timed out")?
    .context("TLS handshake failed")
}

fn tls_config(tls: &RemoteTls) -> anyhow::Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    match &tls.ca_file {
        Some(ca_file) => {
            for cert in CertificateDer::pem_file_iter(ca_file)
                .with_context(|| format!("cannot read {ca_file}"))?
            {
                roots.add(cert.with_context(|| format!("invalid certificate in {ca_file}"))?)?;
            }
        }
        None => {
            let native = rustls_native_certs::load_native_certs();
            for cert in native.certs {
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                bail!("no CA certificates to verify the hub: set ca_file");
            }
        }
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots);
    Ok(match (&tls.cert_file, &tls.key_file) {
        (Some(cert_file), Some(key_file)) => {
            let certs = CertificateDer::pem_file_iter(cert_file)
                .with_context(|| format!("cannot read {cert_file}"))?
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("invalid certificate in {cert_file}"))?;
            let key = PrivateKeyDer::from_pem_file(key_file)
                .with_context(|| format!("cannot read the private key {key_file}"))?;
            builder.with_client_auth_cert(certs, key)?
        }
        _ => builder.with_no_client_auth(),
    })
}

#[cfg(test)]
mod tests {
    use crate::Config;
    use base64::Engine;
    use ring::signature::UnparsedPublicKey;
    use ring::signature::ED25519;
    use std::time::Duration;
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::io::BufReader;
    use tokio::net::TcpListener;
    use tokio::net::TcpStream;
    use tokio::time::timeout;

    const SEED: &str = "SUAD3LF2V6BMBSTES7B64TL7JXLU7OFOW4UTCUUW4NZOAMQSZN6HWM2SKY";
    /// The ed25519 public key of SEED, from its nkey `UC6ZUSTAXZ2HJTOVAHNKBBPXMI6VAVZ6JMZPEKOPQC66XQJHFIJGHEIA`
    fn public_key() -> Vec<u8> {
        // Base32 of the nkey, without its prefix byte and CRC
        let nkey = b"UC6ZUSTAXZ2HJTOVAHNKBBPXMI6VAVZ6JMZPEKOPQC66XQJHFIJGHEIA";
        let mut bits = 0u32;
        let mut n = 0;
        let mut out = Vec::new();
        for c in nkey {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                _ => c - b'2' + 26,
            };
            bits = (bits << 5) | u32::from(v);
            n += 5;
            if n >= 8 {
                n -= 8;
                out.push((bits >> n) as u8);
            }
        }
        out[1..33].to_vec()
    }

    struct Line<R>(BufReader<R>);

    impl<R: tokio::io::AsyncRead + Unpin> Line<R> {
        async fn next(&mut self) -> String {
            let mut line = String::new();
            timeout(Duration::from_secs(5), self.0.read_line(&mut line))
                .await
                .expect("timed out waiting for a line")
                .unwrap();
            line.trim_end().to_string()
        }

        /// The next line that is not a PING, PONG or the given noise
        async fn next_except(&mut self, skip: &[&str]) -> String {
            loop {
                let line = self.next().await;
                if line != "PING" && line != "PONG" && !skip.iter().any(|s| line.starts_with(s)) {
                    return line;
                }
            }
        }
    }

    #[tokio::test]
    async fn a_leaf_signs_in_with_credentials_and_exchanges_interest_and_messages() {
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join("leaf.creds");
        std::fs::write(
            &creds,
            format!(
                "-----BEGIN NATS USER JWT-----\nthe.user.jwt\n------END NATS USER JWT------\n\n\
-----BEGIN USER NKEY SEED-----\n{SEED}\n------END USER NKEY SEED------\n"
            ),
        )
        .unwrap();
        let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_port = hub.local_addr().unwrap().port();
        let nats = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let nats_port = nats.local_addr().unwrap().port();
        drop(nats);
        let config = Config::parse(&format!(
            "listen: 127.0.0.1:{nats_port}\n\
             server_name: dev1-broker\n\
             leafnodes {{ reconnect: 100ms, remotes: [ {{ url: \"nats://127.0.0.1:{hub_port}\", credentials: \"{}\", deny_imports: [\"no.>\"] }} ] }}\n",
            // A backslash is an escape in the file, so that Windows paths need slashes
            creds.display().to_string().replace('\\', "/")
        ))
        .unwrap();
        let broker = crate::start(config).await.unwrap();

        // The hub's side of the handshake
        let (socket, _) = timeout(Duration::from_secs(5), hub.accept())
            .await
            .unwrap()
            .unwrap();
        let (r, mut hub_w) = tokio::io::split(socket);
        let mut hub_r = Line(BufReader::new(r));
        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\",\"server_name\":\"hub\",\"headers\":true,\"max_payload\":1048576,\"nonce\":\"abc123\"}\r\n")
            .await
            .unwrap();
        let connect = hub_r.next().await;
        let connect: serde_json::Value =
            serde_json::from_str(connect.strip_prefix("CONNECT ").unwrap()).unwrap();
        assert_eq!(connect["jwt"], "the.user.jwt");
        assert_eq!(connect["name"], "dev1-broker");
        assert_eq!(connect["headers"], true);
        assert_eq!(connect["compress_mode"], "off");
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(connect["sig"].as_str().unwrap())
            .unwrap();
        UnparsedPublicKey::new(&ED25519, public_key())
            .verify(b"abc123", &sig)
            .expect("the nonce signature does not verify");
        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\",\"connect_info\":true}\r\nLS+ up.>\r\nLS+ work q 1\r\n")
            .await
            .unwrap();

        // A local client subscribes: the hub is told, except for denied imports
        let client = TcpStream::connect(("127.0.0.1", nats_port)).await.unwrap();
        let (r, mut client_w) = tokio::io::split(client);
        let mut client_r = Line(BufReader::new(r));
        client_r.next().await; // INFO
        client_w
            .write_all(b"CONNECT {\"headers\":true}\r\nSUB no.x 1\r\nSUB down.> 2\r\nSUB work q 3\r\nSUB work q 4\r\nPING\r\n")
            .await
            .unwrap();
        assert_eq!(client_r.next().await, "PONG");
        assert_eq!(hub_r.next_except(&[]).await, "LS+ down.>");
        // The weight of the queue group, possibly 1 first if the hub was told in between
        assert_eq!(hub_r.next_except(&["LS+ work q 1"]).await, "LS+ work q 2");

        // The hub's messages reach the client; its own go to the hub
        hub_w
            .write_all(
                b"LMSG down.cmd $MQTT.ack.1.1 2\r\nno\r\nLMSG down.cmd reply.1 2\r\nhi\r\nLMSG no.x 1\r\nx\r\nLMSG work | q 1\r\nw\r\n",
            )
            .await
            .unwrap();
        assert_eq!(client_r.next().await, "MSG down.cmd 2 reply.1 2");
        assert_eq!(client_r.next().await, "hi");
        let queued = client_r.next().await;
        assert!(
            queued == "MSG work 3 1" || queued == "MSG work 4 1",
            "{queued}"
        );
        assert_eq!(client_r.next().await, "w");
        client_w
            .write_all(b"HPUB up.m 12 14\r\nNATS/1.0\r\n\r\nok\r\nPUB work 1\r\nz\r\nPUB other 1\r\nz\r\nPING\r\n")
            .await
            .unwrap();
        assert_eq!(hub_r.next_except(&[]).await, "HMSG up.m 12 14");
        assert_eq!(hub_r.next().await, "NATS/1.0");
        assert_eq!(hub_r.next().await, "");
        assert_eq!(hub_r.next().await, "ok");
        // `work` has local members, which are preferred to the hub's
        let local = client_r.next().await;
        assert!(
            local == "MSG work 3 1" || local == "MSG work 4 1",
            "{local}"
        );
        assert_eq!(client_r.next().await, "z");
        assert_eq!(client_r.next().await, "PONG");

        // Unsubscribing withdraws the interest
        client_w
            .write_all(b"UNSUB 2\r\nUNSUB 3\r\nPING\r\n")
            .await
            .unwrap();
        assert_eq!(hub_r.next_except(&[]).await, "LS- down.>");
        assert_eq!(hub_r.next_except(&[]).await, "LS+ work q 1");

        // After the hub drops the connection, the leaf comes back and announces again
        drop((hub_r, hub_w));
        let (socket, _) = timeout(Duration::from_secs(5), hub.accept())
            .await
            .unwrap()
            .unwrap();
        let (r, mut hub_w) = tokio::io::split(socket);
        let mut hub_r = Line(BufReader::new(r));
        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\",\"nonce\":\"n2\"}\r\n")
            .await
            .unwrap();
        assert!(hub_r.next().await.starts_with("CONNECT "));
        assert_eq!(hub_r.next_except(&[]).await, "LS+ work q 1");

        broker.stop().await.unwrap();
    }

    /// Starts a broker that is a leaf of a hub listening on `hub_port`; returns it and its NATS port
    async fn leaf_broker(hub_port: u16) -> (crate::RunningBroker, u16) {
        let nats = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let nats_port = nats.local_addr().unwrap().port();
        drop(nats);
        let config = Config::parse(&format!(
            "listen: 127.0.0.1:{nats_port}\n\
             leafnodes {{ reconnect: 100ms, remotes: [ {{ url: \"nats://127.0.0.1:{hub_port}\" }} ] }}\n"
        ))
        .unwrap();
        (crate::start(config).await.unwrap(), nats_port)
    }

    async fn client(
        port: u16,
    ) -> (
        Line<tokio::io::ReadHalf<TcpStream>>,
        tokio::io::WriteHalf<TcpStream>,
    ) {
        let client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (r, mut w) = tokio::io::split(client);
        let mut r = Line(BufReader::new(r));
        r.next().await; // INFO
        w.write_all(b"CONNECT {\"headers\":true}\r\n")
            .await
            .unwrap();
        (r, w)
    }

    #[tokio::test]
    async fn a_leaf_keeps_to_the_permissions_the_hub_sends() {
        let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (broker, nats_port) = leaf_broker(hub.local_addr().unwrap().port()).await;
        let (mut client_r, mut client_w) = client(nats_port).await;
        client_w
            .write_all(b"SUB other.x 1\r\nSUB down.x 2\r\nSUB _INBOX.> 3\r\nPING\r\n")
            .await
            .unwrap();
        assert_eq!(client_r.next().await, "PONG");

        let (socket, _) = timeout(Duration::from_secs(5), hub.accept())
            .await
            .unwrap()
            .unwrap();
        let (r, mut hub_w) = tokio::io::split(socket);
        let mut hub_r = Line(BufReader::new(r));
        hub_w
            .write_all(
                b"INFO {\"server_id\":\"HUB\",\"headers\":true,\"info_on_connect\":true}\r\n",
            )
            .await
            .unwrap();
        assert!(hub_r.next().await.starts_with("CONNECT "));
        // Nothing is announced before the hub confirms the connection
        hub_w.write_all(b"PING\r\n").await.unwrap();
        assert_eq!(hub_r.next().await, "PONG");

        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\",\"server_name\":\"hub\",\"connect_info\":true,\"import\":{\"allow\":[\"down.>\"]},\"export\":{\"allow\":[\"up.>\"],\"deny\":[\"up.no\"]}}\r\nLS+ >\r\n")
            .await
            .unwrap();
        assert_eq!(hub_r.next_except(&[]).await, "LS+ down.x");
        client_w
            .write_all(b"PUB other.y 1\r\nx\r\nPUB up.no 1\r\nx\r\nPUB up.y 1\r\ny\r\nPING\r\n")
            .await
            .unwrap();
        // other.y and up.no are not the leaf's to send
        assert_eq!(hub_r.next_except(&[]).await, "LMSG up.y 1");
        assert_eq!(hub_r.next().await, "y");

        // New permissions are applied at once, both ways
        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\",\"import\":{\"allow\":[\"other.>\"]},\"export\":{\"allow\":[\"other.>\"]}}\r\n")
            .await
            .unwrap();
        let mut changes = vec![hub_r.next_except(&[]).await, hub_r.next_except(&[]).await];
        changes.sort();
        assert_eq!(changes, vec!["LS+ other.x", "LS- down.x"]);
        client_w
            .write_all(b"PUB up.y 1\r\ny\r\nPUB other.z 1\r\nz\r\n")
            .await
            .unwrap();
        assert_eq!(hub_r.next_except(&[]).await, "LMSG other.z 1");

        // A -ERR does not end the connection; the hub closing it does
        hub_w
            .write_all(b"-ERR 'Permissions Violation for Subscription to \"x\"'\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        client_w
            .write_all(b"PUB other.after 1\r\na\r\n")
            .await
            .unwrap();
        assert_eq!(hub_r.next_except(&["z"]).await, "LMSG other.after 1");

        broker.stop().await.unwrap();
    }

    /// Starts a broker that stores in `store`, and returns the name it gives the hub
    async fn name_of_a_leaf(store: &std::path::Path) -> (crate::RunningBroker, String) {
        let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config::parse(&format!(
            "listen: 127.0.0.1:0\n\
             jetstream {{ store_dir: \"{}\" }}\n\
             leafnodes {{ remotes: [ {{ url: \"nats://{}\" }} ] }}\n",
            store.display().to_string().replace('\\', "/"),
            hub.local_addr().unwrap()
        ))
        .unwrap();
        let broker = crate::start(config).await.unwrap();
        let (socket, _) = timeout(Duration::from_secs(5), hub.accept())
            .await
            .unwrap()
            .unwrap();
        let (r, mut hub_w) = tokio::io::split(socket);
        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\"}\r\n")
            .await
            .unwrap();
        let connect = Line(BufReader::new(r)).next().await;
        let connect: serde_json::Value =
            serde_json::from_str(connect.strip_prefix("CONNECT ").unwrap()).unwrap();
        assert_eq!(connect["name"], connect["cluster"]);
        (broker, connect["name"].as_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn a_leaf_without_a_name_has_one_of_its_own_and_keeps_it() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (broker_a, name_a) = name_of_a_leaf(a.path()).await;
        let (broker_b, name_b) = name_of_a_leaf(b.path()).await;
        assert_ne!(name_a, name_b, "the hub would drop one of them");
        broker_a.stop().await.unwrap();
        broker_b.stop().await.unwrap();
        let (broker_a, again) = name_of_a_leaf(a.path()).await;
        assert_eq!(again, name_a);
        broker_a.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_hub_that_takes_no_data_is_dropped_as_a_slow_consumer() {
        // A hub with a small receive buffer that stops reading
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let hub = socket.listen(4).unwrap();
        let (broker, nats_port) = leaf_broker(hub.local_addr().unwrap().port()).await;
        let (socket, _) = timeout(Duration::from_secs(5), hub.accept())
            .await
            .unwrap()
            .unwrap();
        let (r, mut hub_w) = tokio::io::split(socket);
        let mut hub_r = Line(BufReader::new(r));
        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\",\"headers\":true}\r\n")
            .await
            .unwrap();
        assert!(hub_r.next().await.starts_with("CONNECT "));
        hub_w.write_all(b"LS+ >\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        // A local client publishes far more than the connection takes
        let (mut client_r, mut client_w) = client(nats_port).await;
        let payload = vec![b'x'; 100_000];
        for _ in 0..300 {
            client_w
                .write_all(format!("PUB big.x {}\r\n", payload.len()).as_bytes())
                .await
                .unwrap();
            client_w.write_all(&payload).await.unwrap();
            client_w.write_all(b"\r\n").await.unwrap();
        }
        client_w.write_all(b"PING\r\n").await.unwrap();
        // Local clients are not held up
        assert_eq!(client_r.next().await, "PONG");

        // The leaf gives up on the stalled connection and connects again
        let started = std::time::Instant::now();
        let (socket, _) = timeout(Duration::from_secs(10), hub.accept())
            .await
            .expect("the leaf did not drop the stalled connection")
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        let (r, mut hub_w) = tokio::io::split(socket);
        let mut hub_r = Line(BufReader::new(r));
        hub_w
            .write_all(b"INFO {\"server_id\":\"HUB\"}\r\n")
            .await
            .unwrap();
        assert!(hub_r.next().await.starts_with("CONNECT "));
        broker.stop().await.unwrap();
    }
}
