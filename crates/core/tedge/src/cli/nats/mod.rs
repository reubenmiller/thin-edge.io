//! `tedge nats`: publish, subscribe, send requests and replay streams over
//! the NATS client protocol, against `tedge-broker` or nats-server

mod consumer;
mod stream;

use crate::command::BuildCommand;
use crate::command::Command;
use crate::log::MaybeFancy;
use anyhow::Context;
use base64::prelude::*;
use camino::Utf8PathBuf;
use std::str::FromStr;
use std::time::Duration;
use tedge_broker::client::Client;
use tedge_broker::client::ClientOptions;
use tedge_broker::client::Headers;
use tedge_broker::client::ReplayStart;
use tedge_config::models::SecondsOrHumanTime;
use tedge_config::TEdgeConfig;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt;
use tracing::info;

#[derive(clap::Args, Debug)]
pub struct TEdgeNatsOpt {
    #[command(flatten)]
    connect: ConnectArgs,

    #[command(subcommand)]
    command: TEdgeNatsCli,
}

/// How to reach the NATS server
///
/// Each setting comes from its flag, then its environment variable, then
/// tedge.toml (`broker.nats.client.*`).
#[derive(clap::Args, Debug, Clone)]
struct ConnectArgs {
    /// Server URL: nats://host:port, or tls://host:port for TLS
    /// [default: from broker.nats.client.host and broker.nats.client.port]
    #[clap(long, short = 's', env = "NATS_URL", global = true)]
    server: Option<String>,

    /// User name [default: broker.nats.client.auth.username]
    #[clap(long, env = "NATS_USER", global = true)]
    user: Option<String>,

    /// Password of the user [default: read from broker.nats.client.auth.password_file]
    #[clap(long, env = "NATS_PASSWORD", hide_env_values = true, global = true)]
    password: Option<String>,

    /// Authentication token [default: read from broker.nats.client.auth.token_file]
    #[clap(long, env = "NATS_TOKEN", hide_env_values = true, global = true)]
    token: Option<String>,

    /// CA certificates (PEM) to verify the server's certificate; needed for TLS
    /// [default: broker.nats.client.auth.ca_file]
    #[clap(long, global = true)]
    ca_file: Option<Utf8PathBuf>,

    /// Client certificate (PEM), for servers that verify clients
    /// [default: broker.nats.client.auth.cert_file]
    #[clap(long, global = true, requires = "key_file")]
    cert_file: Option<Utf8PathBuf>,

    /// Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]
    #[clap(long, global = true, requires = "cert_file")]
    key_file: Option<Utf8PathBuf>,

    /// Give up connecting to the server after this duration (e.g., 10s, 500ms)
    #[clap(long, default_value = "10s", global = true)]
    connection_timeout: SecondsOrHumanTime,
}

#[derive(clap::Subcommand, Debug)]
enum TEdgeNatsCli {
    /// Publish a message on a subject
    Pub {
        /// Subject to publish on, such as te.device.main.m.env
        subject: String,
        /// Message to publish
        message: String,
        /// Header to add, as Name:value (repeatable)
        #[clap(long = "header", short = 'H', value_parser = parse_header)]
        headers: Vec<(String, String)>,
        /// Reply subject
        #[clap(long)]
        reply: Option<String>,
        /// Wait for the JetStream stream to store the message, print the
        /// stream and sequence number, and fail if the stream rejects it.
        /// On whenever a Nats-* header is given without --reply
        #[clap(long, alias = "js", conflicts_with = "reply")]
        ack: bool,
        /// Decode the message from base64 before publishing
        #[clap(long)]
        base64: bool,
        /// Repeat the message
        #[clap(long)]
        repeat: Option<u32>,
        /// Pause between repeated messages (e.g., 60s, 1h)
        #[clap(long, default_value = "1s")]
        sleep: SecondsOrHumanTime,
    },

    /// Subscribe to a subject, which may hold the wildcards * and >
    Sub {
        /// Subject to subscribe to, such as te.device.*.m.>
        subject: String,
        /// Share the messages with the other members of this queue group
        #[clap(long)]
        queue: Option<String>,
        #[command(flatten)]
        output: OutputArgs,
        /// Exit after this duration (e.g., 60s, 1h)
        #[clap(long, short = 'W')]
        duration: Option<SecondsOrHumanTime>,
        /// Exit after receiving this many messages
        #[clap(long, short = 'C')]
        count: Option<u32>,
    },

    /// Send a request and print the first reply
    Req {
        /// Subject to send the request to
        subject: String,
        /// Request payload
        message: String,
        /// Header to add, as Name:value (repeatable)
        #[clap(long = "header", short = 'H', value_parser = parse_header)]
        headers: Vec<(String, String)>,
        /// Decode the request from base64 before sending it
        #[clap(long)]
        base64_request: bool,
        /// Give up waiting for a reply after this duration
        #[clap(long, default_value = "5s")]
        timeout: SecondsOrHumanTime,
        #[command(flatten)]
        output: OutputArgs,
    },

    /// Replay the messages a JetStream stream holds on a subject
    ///
    /// Replays from the first stored message unless told otherwise, and exits
    /// at the end of the stream unless --follow is given.
    Replay {
        /// Subject to replay, which may hold wildcards, such as te.device.child1.>
        subject: String,
        /// Stream to replay from; found from the subject if not given
        #[clap(long)]
        stream: Option<String>,
        /// Start with messages stored since this time: a duration back from
        /// now (e.g., 1h, 30m) or an RFC 3339 time
        #[clap(long, value_parser = parse_since, group = "start")]
        since: Option<OffsetDateTime>,
        /// Start at this stream sequence number
        #[clap(long, group = "start")]
        seq: Option<u64>,
        /// Only the last stored message
        #[clap(long, group = "start")]
        last: bool,
        /// Only the last stored message of each subject
        #[clap(long, group = "start")]
        last_per_subject: bool,
        /// Keep waiting for new messages at the end of the stream
        #[clap(long, short = 'f')]
        follow: bool,
        /// Exit after this many messages
        #[clap(long, short = 'C')]
        count: Option<u32>,
        /// Print each message's stream sequence number and time
        #[clap(long)]
        show_seq: bool,
        #[command(flatten)]
        output: OutputArgs,
    },

    /// Manage JetStream streams, which keep the messages on their subjects for replay
    Stream {
        #[command(subcommand)]
        command: stream::StreamCmd,
    },

    /// Manage durable consumers, which hand out a stream's messages until acknowledged
    Consumer {
        #[command(subcommand)]
        command: consumer::ConsumerCmd,
    },
}

#[derive(clap::Args, Debug, Clone)]
struct OutputArgs {
    /// Do not print the message subjects
    #[clap(long = "no-subject")]
    hide_subject: bool,
    /// Print message headers
    #[clap(long)]
    show_headers: bool,
    /// Print payloads in base64
    #[clap(long)]
    base64: bool,
}

#[async_trait::async_trait]
impl BuildCommand for TEdgeNatsOpt {
    async fn build_command(
        self,
        config: &TEdgeConfig,
    ) -> Result<Box<dyn Command>, crate::ConfigError> {
        let c = self.connect;
        let nats = &config.broker.nats.client;
        let path = |p: Option<&tedge_config::models::AbsolutePath>| -> Option<Utf8PathBuf> {
            p.map(|p| p.clone().into())
        };
        // A certificate given on the command line replaces the configured pair.
        let (cert_file, key_file) = match (c.cert_file, c.key_file) {
            (Some(cert), Some(key)) => (Some(cert), Some(key)),
            _ => (
                path(nats.auth.cert_file.or_none()),
                path(nats.auth.key_file.or_none()),
            ),
        };
        let ca_file = c.ca_file.or_else(|| path(nats.auth.ca_file.or_none()));
        let url = c.server.unwrap_or_else(|| {
            let scheme = if ca_file.is_some() { "tls" } else { "nats" };
            let host = &nats.host;
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            format!("{scheme}://{host}:{}", nats.port)
        });
        let options = ClientOptions {
            url,
            user: c.user.or_else(|| nats.auth.username.or_none().cloned()),
            password: c.password,
            token: c.token,
            ca_file,
            cert_file,
            key_file,
            name: format!("tedge-nats-{}", std::process::id()),
            connect_timeout: c.connection_timeout.duration(),
        };
        Ok(NatsCommand {
            password_file: options
                .password
                .is_none()
                .then(|| path(nats.auth.password_file.or_none()))
                .flatten(),
            token_file: options
                .token
                .is_none()
                .then(|| path(nats.auth.token_file.or_none()))
                .flatten(),
            options,
            command: self.command,
        }
        .into_boxed())
    }
}

struct NatsCommand {
    options: ClientOptions,
    /// Read when connecting, if no password or token was given directly
    password_file: Option<Utf8PathBuf>,
    token_file: Option<Utf8PathBuf>,
    command: TEdgeNatsCli,
}

#[async_trait::async_trait]
impl Command for NatsCommand {
    fn description(&self) -> String {
        match &self.command {
            TEdgeNatsCli::Pub { subject, .. } => format!("publish on the NATS subject {subject:?}"),
            TEdgeNatsCli::Sub { subject, .. } => {
                format!("subscribe to the NATS subject {subject:?}")
            }
            TEdgeNatsCli::Req { subject, .. } => {
                format!("send a request to the NATS subject {subject:?}")
            }
            TEdgeNatsCli::Replay { subject, .. } => format!("replay the NATS subject {subject:?}"),
            TEdgeNatsCli::Stream { command } => command.description(),
            TEdgeNatsCli::Consumer { command } => command.description(),
        }
    }

    async fn execute(&self, _: TEdgeConfig) -> Result<(), MaybeFancy<anyhow::Error>> {
        Ok(self.run().await?)
    }
}

impl NatsCommand {
    async fn run(&self) -> anyhow::Result<()> {
        let mut options = self.options.clone();
        if let Some(file) = &self.password_file {
            options.password = Some(read_secret(file).await?);
        }
        if let Some(file) = &self.token_file {
            options.token = Some(read_secret(file).await?);
        }
        let mut client = Client::connect(&options).await?;
        match &self.command {
            TEdgeNatsCli::Pub {
                subject,
                message,
                headers,
                reply,
                ack,
                base64,
                repeat,
                sleep,
            } => {
                let payload = payload(message, *base64)?;
                let wait_for_ack = *ack || (reply.is_none() && has_jetstream_header(headers));
                let headers = headers_of(headers);
                let count = repeat.unwrap_or(1).max(1);
                for i in 0..count {
                    if i > 0 {
                        tokio::time::sleep(sleep.duration()).await;
                    }
                    if wait_for_ack {
                        let ack = client
                            .publish_jetstream(subject, headers.as_ref(), &payload, PUB_ACK_TIMEOUT)
                            .await
                            .with_context(|| format!("the message on {subject} was not stored"))?;
                        if ack.duplicate {
                            println!(
                                "Duplicate of stream {} sequence {}: not stored again",
                                ack.stream, ack.seq
                            );
                        } else {
                            println!("Stored in stream {} at sequence {}", ack.stream, ack.seq);
                        }
                        continue;
                    }
                    client
                        .publish(subject, reply.as_deref(), headers.as_ref(), &payload)
                        .await?;
                    // Reports errors such as a permission violation
                    client.flush().await?;
                }
            }

            TEdgeNatsCli::Sub {
                subject,
                queue,
                output,
                duration,
                count,
            } => {
                client.subscribe(subject, queue.as_deref()).await?;
                client.flush().await?;
                let mut signals =
                    tedge_utils::signals::TermSignals::new(duration.as_ref().map(|d| d.duration()));
                let mut received = 0;
                loop {
                    let msg = match signals.might_interrupt(client.next_message()).await {
                        Ok(msg) => msg?,
                        Err(signal) => {
                            info!(target: "NATS", "{signal:?}");
                            break;
                        }
                    };
                    print(
                        output,
                        None,
                        &msg.subject,
                        msg.headers.as_ref(),
                        &msg.payload,
                    )
                    .await;
                    received += 1;
                    if count.is_some_and(|c| c > 0 && received >= c) {
                        break;
                    }
                }
            }

            TEdgeNatsCli::Req {
                subject,
                message,
                headers,
                base64_request,
                timeout,
                output,
            } => {
                let payload = payload(message, *base64_request)?;
                let reply = client
                    .request(
                        subject,
                        headers_of(headers).as_ref(),
                        &payload,
                        timeout.duration(),
                    )
                    .await?;
                let output = OutputArgs {
                    hide_subject: true,
                    ..output.clone()
                };
                print(
                    &output,
                    None,
                    &reply.subject,
                    reply.headers.as_ref(),
                    &reply.payload,
                )
                .await;
            }

            TEdgeNatsCli::Replay {
                subject,
                stream,
                since,
                seq,
                last,
                last_per_subject,
                follow,
                count,
                show_seq,
                output,
            } => {
                let stream = match stream {
                    Some(stream) => stream.clone(),
                    None => client.stream_for(subject).await?,
                };
                let start = match (since, seq) {
                    (Some(time), _) => ReplayStart::Time(*time),
                    (_, Some(seq)) => ReplayStart::Sequence(*seq),
                    _ if *last => ReplayStart::Last,
                    _ if *last_per_subject => ReplayStart::LastPerSubject,
                    _ => ReplayStart::All,
                };
                let mut replay = client
                    .replay(&stream, subject, start, *follow)
                    .await
                    .with_context(|| format!("cannot replay {subject} from stream {stream}"))?;
                let mut signals = tedge_utils::signals::TermSignals::new(None);
                let mut received = 0;
                loop {
                    let msg = match signals
                        .might_interrupt(client.replay_next(&mut replay))
                        .await
                    {
                        Ok(Ok(Some(msg))) => msg,
                        Ok(Ok(None)) => break,
                        Ok(Err(e)) => return Err(e.into()),
                        Err(signal) => {
                            info!(target: "NATS", "{signal:?}");
                            break;
                        }
                    };
                    let meta = show_seq.then(|| {
                        let time = msg.time.format(&Rfc3339).unwrap_or_default();
                        format!("#{} {time} ", msg.seq)
                    });
                    print(
                        output,
                        meta,
                        &msg.subject,
                        msg.headers.as_ref(),
                        &msg.payload,
                    )
                    .await;
                    received += 1;
                    if count.is_some_and(|c| c > 0 && received >= c) {
                        break;
                    }
                }
                // The server also removes the consumer once it is idle.
                let _ = client.end_replay(replay).await;
            }

            TEdgeNatsCli::Stream { command } => command.run(&mut client).await?,
            TEdgeNatsCli::Consumer { command } => command.run(&mut client).await?,
        }
        Ok(())
    }
}

/// How long `tedge nats pub --ack` waits for the stream to store a message
const PUB_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether a header is one that JetStream acts on, such as Nats-Msg-Id or
/// Nats-Expected-Last-Sequence
fn has_jetstream_header(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, _)| {
        name.get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("nats-"))
    })
}

async fn read_secret(file: &Utf8PathBuf) -> anyhow::Result<String> {
    let secret = tokio::fs::read_to_string(file)
        .await
        .with_context(|| format!("cannot read {file}"))?;
    Ok(secret.trim_end_matches(['\r', '\n']).to_string())
}

fn payload(message: &str, base64: bool) -> anyhow::Result<Vec<u8>> {
    if base64 {
        BASE64_STANDARD
            .decode(message)
            .context("the message is not valid base64")
    } else {
        Ok(message.as_bytes().to_vec())
    }
}

fn headers_of(values: &[(String, String)]) -> Option<Headers> {
    (!values.is_empty()).then(|| Headers {
        values: values.to_vec(),
        ..Headers::default()
    })
}

async fn print(
    output: &OutputArgs,
    meta: Option<String>,
    subject: &str,
    headers: Option<&Headers>,
    payload: &[u8],
) {
    let payload = if output.base64 {
        BASE64_STANDARD.encode(payload)
    } else {
        match std::str::from_utf8(payload) {
            Ok(text) => text.to_string(),
            Err(_) => format!("<ERR=NON-UTF8> {}", BASE64_STANDARD.encode(payload)),
        }
    };
    let mut line = meta.unwrap_or_default();
    if !output.hide_subject {
        line.push_str(&format!("[{subject}] "));
    }
    if output.show_headers {
        if let Some(headers) = headers {
            let shown: Vec<String> = headers
                .values
                .iter()
                .map(|(n, v)| format!("{n}: {v}"))
                .collect();
            line.push_str(&format!("{{{}}} ", shown.join(", ")));
        }
    }
    line.push_str(&payload);
    line.push('\n');
    let mut stdout = tokio::io::stdout();
    let _ = stdout.write_all(line.as_bytes()).await;
    let _ = stdout.flush().await;
}

fn parse_header(src: &str) -> Result<(String, String), String> {
    let (name, value) = src
        .split_once(':')
        .ok_or_else(|| format!("expected Name:value, got {src:?}"))?;
    let name = name.trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return Err(format!("invalid header name {name:?}"));
    }
    Ok((name.to_string(), value.trim().to_string()))
}

fn parse_since(src: &str) -> Result<OffsetDateTime, String> {
    if let Ok(time) = OffsetDateTime::parse(src, &Rfc3339) {
        return Ok(time);
    }
    let ago: Duration = SecondsOrHumanTime::from_str(src)
        .map_err(|_| format!("expected a duration (e.g. 1h) or an RFC 3339 time, got {src:?}"))?
        .duration();
    Ok(OffsetDateTime::now_utc() - ago)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headers() {
        assert_eq!(
            parse_header("Nats-Msg-Id: 42").unwrap(),
            ("Nats-Msg-Id".to_string(), "42".to_string())
        );
        assert!(parse_header("no-colon").is_err());
        assert!(parse_header(": x").is_err());
    }

    #[test]
    fn detects_jetstream_headers() {
        let header = |name: &str| vec![(name.to_string(), "1".to_string())];
        assert!(has_jetstream_header(&header("Nats-Msg-Id")));
        assert!(has_jetstream_header(&header("nats-expected-last-sequence")));
        assert!(!has_jetstream_header(&header("Content-Type")));
        assert!(!has_jetstream_header(&header("Nats")));
        assert!(!has_jetstream_header(&[]));
    }

    #[test]
    fn parses_start_times() {
        let time = parse_since("2026-12-09T10:00:00Z").unwrap();
        assert_eq!(time.unix_timestamp(), 1_796_810_400);
        let ago = OffsetDateTime::now_utc() - parse_since("1h").unwrap();
        assert!((ago.whole_seconds() - 3600).abs() < 5);
        assert!(parse_since("yesterday").is_err());
    }
}
