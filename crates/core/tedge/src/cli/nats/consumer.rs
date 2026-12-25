//! `tedge nats consumer`: manage durable consumers of a JetStream stream
//!
//! A consumer remembers how far a reader got in a stream: each message it
//! hands out must be acknowledged, or it is delivered again. Several
//! processes can read from one consumer, and each message goes to one of them.

use super::print;
use super::OutputArgs;
use anyhow::Context;
use serde_json::json;
use serde_json::Value;
use std::time::Duration;
use tedge_broker::client::AckKind;
use tedge_broker::client::Client;
use tedge_config::models::SecondsOrHumanTime;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tracing::info;

#[derive(clap::Subcommand, Debug)]
pub enum ConsumerCmd {
    /// Create a durable consumer of a stream
    ///
    /// Example: tedge nats consumer add TEDGE alarms --filter 'te.*.*.*.*.a.>'
    Add {
        /// Stream to read from
        stream: String,
        /// Name of the consumer (letters, digits, - and _)
        name: String,
        /// Only messages on this subject, which may hold wildcards (repeatable)
        #[clap(long = "filter", short = 'F', value_delimiter = ',')]
        filters: Vec<String>,
        /// Where to start: all stored messages, only new ones, the last
        /// message, or the last message of each subject
        #[clap(long, value_enum, default_value_t = Deliver::All, group = "start")]
        deliver: Deliver,
        /// Start at this stream sequence number
        #[clap(long, group = "start")]
        start_seq: Option<u64>,
        /// Start with messages stored since this time: a duration back from
        /// now (e.g., 1h) or an RFC 3339 time
        #[clap(long, value_parser = super::parse_since, group = "start")]
        since: Option<OffsetDateTime>,
        /// How messages are acknowledged: each one (explicit), each one and
        /// all before it (all), or not at all (none)
        #[clap(long, value_enum, default_value_t = AckPolicy::Explicit)]
        ack: AckPolicy,
        /// Deliver a message again if it is not acknowledged within this time
        #[clap(long, default_value = "30s")]
        ack_wait: SecondsOrHumanTime,
        /// Stop delivering a message after this many attempts (default: no limit)
        #[clap(long)]
        max_deliver: Option<i64>,
        /// Hand out at most this many unacknowledged messages at a time
        #[clap(long)]
        max_pending: Option<i64>,
    },

    /// List the consumers of a stream
    #[clap(alias = "list")]
    Ls {
        stream: String,
        /// Print the server's JSON
        #[clap(long)]
        json: bool,
    },

    /// Show a consumer's settings and progress
    Info {
        stream: String,
        name: String,
        /// Print the server's JSON
        #[clap(long)]
        json: bool,
    },

    /// Take the next messages from a consumer, print them and acknowledge them
    ///
    /// Without --follow, exits when the consumer has no more messages.
    Next {
        stream: String,
        name: String,
        /// How many messages to take (0 for all available)
        #[clap(long, short = 'C', default_value_t = 1)]
        count: u32,
        /// Keep waiting for new messages
        #[clap(long, short = 'f')]
        follow: bool,
        /// How to answer each message: ack (processed), nak (deliver it
        /// again now), term (never deliver it again) or none (deliver it
        /// again after the ack wait)
        #[clap(long, value_enum, default_value_t = Answer::Ack)]
        answer: Answer,
        /// Print each message's stream sequence number, time and delivery count
        #[clap(long)]
        show_seq: bool,
        #[command(flatten)]
        output: OutputArgs,
    },

    /// Delete a consumer; the stream's messages are kept
    #[clap(alias = "delete")]
    Rm { stream: String, name: String },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum Deliver {
    All,
    New,
    Last,
    LastPerSubject,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum AckPolicy {
    Explicit,
    All,
    None,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Ack,
    Nak,
    Term,
    None,
}

impl ConsumerCmd {
    pub fn description(&self) -> String {
        match self {
            ConsumerCmd::Add { stream, name, .. } => {
                format!("create the consumer {name} of the stream {stream}")
            }
            ConsumerCmd::Ls { stream, .. } => format!("list the consumers of the stream {stream}"),
            ConsumerCmd::Info { stream, name, .. } => {
                format!("show the consumer {name} of the stream {stream}")
            }
            ConsumerCmd::Next { stream, name, .. } => {
                format!("take messages from the consumer {name} of the stream {stream}")
            }
            ConsumerCmd::Rm { stream, name } => {
                format!("delete the consumer {name} of the stream {stream}")
            }
        }
    }

    pub async fn run(&self, client: &mut Client) -> anyhow::Result<()> {
        match self {
            ConsumerCmd::Add {
                stream,
                name,
                filters,
                deliver,
                start_seq,
                since,
                ack,
                ack_wait,
                max_deliver,
                max_pending,
            } => {
                let mut config = json!({
                    "durable_name": name,
                    "ack_policy": match ack {
                        AckPolicy::Explicit => "explicit",
                        AckPolicy::All => "all",
                        AckPolicy::None => "none",
                    },
                    "ack_wait": nanos(ack_wait.duration()),
                    "deliver_policy": match deliver {
                        Deliver::All => "all",
                        Deliver::New => "new",
                        Deliver::Last => "last",
                        Deliver::LastPerSubject => "last_per_subject",
                    },
                });
                match filters.as_slice() {
                    // It needs a filter to start with the last message of each subject
                    [] if matches!(deliver, Deliver::LastPerSubject) => {
                        config["filter_subject"] = json!(">")
                    }
                    [] => {}
                    [one] => config["filter_subject"] = json!(one),
                    many => config["filter_subjects"] = json!(many),
                }
                if let Some(seq) = start_seq {
                    config["deliver_policy"] = json!("by_start_sequence");
                    config["opt_start_seq"] = json!(seq);
                }
                if let Some(time) = since {
                    config["deliver_policy"] = json!("by_start_time");
                    config["opt_start_time"] = json!(time.format(&Rfc3339)?);
                }
                if let Some(n) = max_deliver {
                    config["max_deliver"] = json!(n);
                }
                if let Some(n) = max_pending {
                    config["max_ack_pending"] = json!(n);
                }
                let info = client
                    .jetstream_api(
                        &format!("CONSUMER.DURABLE.CREATE.{stream}.{name}"),
                        json!({"stream_name": stream, "config": config}),
                    )
                    .await
                    .with_context(|| format!("cannot create the consumer {name} of {stream}"))?;
                print_info(&info);
            }

            ConsumerCmd::Ls { stream, json } => {
                let consumers = list(client, stream).await?;
                if *json {
                    println!("{}", Value::Array(consumers));
                } else {
                    print_list(&consumers);
                }
            }

            ConsumerCmd::Info { stream, name, json } => {
                let info = client
                    .jetstream_api(&format!("CONSUMER.INFO.{stream}.{name}"), Value::Null)
                    .await
                    .with_context(|| format!("cannot read the consumer {name} of {stream}"))?;
                if *json {
                    println!("{info}");
                } else {
                    print_info(&info);
                }
            }

            ConsumerCmd::Next {
                stream,
                name,
                count,
                follow,
                answer,
                show_seq,
                output,
            } => {
                // Ask for no more than will be printed: messages handed out
                // and not answered are only delivered again after the ack wait.
                let batch = if *count == 0 {
                    u64::MAX
                } else {
                    u64::from(*count)
                };
                let mut pull = client
                    .consume(stream, name, batch, *follow)
                    .await
                    .with_context(|| format!("cannot read the consumer {name} of {stream}"))?;
                let mut signals = tedge_utils::signals::TermSignals::new(None);
                let mut taken = 0;
                let result = loop {
                    let msg = match signals.might_interrupt(client.replay_next(&mut pull)).await {
                        Ok(Ok(Some(msg))) => msg,
                        Ok(Ok(None)) => break Ok(()),
                        Ok(Err(e)) => break Err(e),
                        Err(signal) => {
                            info!(target: "NATS", "{signal:?}");
                            break Ok(());
                        }
                    };
                    let meta = show_seq.then(|| {
                        let time = msg.time.format(&Rfc3339).unwrap_or_default();
                        format!("#{} {time} delivery {} ", msg.seq, msg.delivered)
                    });
                    print(
                        output,
                        meta,
                        &msg.subject,
                        msg.headers.as_ref(),
                        &msg.payload,
                    )
                    .await;
                    let kind = match answer {
                        Answer::Ack => Some(AckKind::Ack),
                        Answer::Nak => Some(AckKind::Nak),
                        Answer::Term => Some(AckKind::Term),
                        Answer::None => None,
                    };
                    if let Some(kind) = kind {
                        if let Err(e) = client.ack(&msg, kind).await {
                            break Err(e);
                        }
                    }
                    taken += 1;
                    if *count > 0 && taken >= *count {
                        break Ok(());
                    }
                };
                // Sends the acknowledgements; the consumer is kept.
                client.end_replay(pull).await?;
                result.with_context(|| format!("cannot read the consumer {name} of {stream}"))?;
                if taken == 0 && !follow {
                    // Explains why, if the server says; a stalled consumer
                    // otherwise looks drained.
                    let info = client
                        .jetstream_api(&format!("CONSUMER.INFO.{stream}.{name}"), Value::Null)
                        .await
                        .ok();
                    eprintln!("{}", why_no_messages(name, info.as_ref()));
                }
            }

            ConsumerCmd::Rm { stream, name } => {
                client
                    .jetstream_api(&format!("CONSUMER.DELETE.{stream}.{name}"), Value::Null)
                    .await
                    .with_context(|| format!("cannot delete the consumer {name} of {stream}"))?;
                println!("Deleted the consumer {name} of {stream}");
            }
        }
        Ok(())
    }
}

/// Every consumer of a stream, following the server's pages
async fn list(client: &mut Client, stream: &str) -> anyhow::Result<Vec<Value>> {
    let mut consumers = Vec::new();
    loop {
        let page = client
            .jetstream_api(
                &format!("CONSUMER.LIST.{stream}"),
                json!({ "offset": consumers.len() }),
            )
            .await
            .with_context(|| format!("cannot list the consumers of {stream}"))?;
        let items = page["consumers"].as_array().cloned().unwrap_or_default();
        let total = page["total"].as_u64().unwrap_or(0) as usize;
        if items.is_empty() {
            return Ok(consumers);
        }
        consumers.extend(items);
        if consumers.len() >= total {
            return Ok(consumers);
        }
    }
}

fn print_list(consumers: &[Value]) {
    if consumers.is_empty() {
        println!("No consumers");
        return;
    }
    let rows: Vec<[String; 6]> = consumers
        .iter()
        .map(|c| {
            [
                c["name"].as_str().unwrap_or_default().to_string(),
                filters(&c["config"]),
                c["config"]["ack_policy"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                c["num_pending"].as_u64().unwrap_or(0).to_string(),
                c["num_ack_pending"].as_u64().unwrap_or(0).to_string(),
                c["num_redelivered"].as_u64().unwrap_or(0).to_string(),
            ]
        })
        .collect();
    let headers = ["NAME", "FILTER", "ACK", "WAITING", "UNACKED", "REDELIVERED"];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let line = |cells: [&str; 6]| {
        let out: Vec<String> = cells
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        println!("{}", out.join("  ").trim_end());
    };
    line(headers);
    for row in &rows {
        line(row.each_ref().map(String::as_str));
    }
}

fn print_info(info: &Value) {
    let config = &info["config"];
    let start = match config["deliver_policy"].as_str().unwrap_or("all") {
        "by_start_sequence" => format!(
            "from sequence {}",
            config["opt_start_seq"].as_u64().unwrap_or(0)
        ),
        "by_start_time" => format!(
            "from {}",
            config["opt_start_time"].as_str().unwrap_or_default()
        ),
        "last_per_subject" => "last message of each subject".to_string(),
        other => other.to_string(),
    };
    let rows = [
        (
            "Consumer",
            info["name"].as_str().unwrap_or_default().to_string(),
        ),
        (
            "Stream",
            info["stream_name"].as_str().unwrap_or_default().to_string(),
        ),
        ("Filter", filters(config)),
        ("Start", start),
        (
            "Ack",
            config["ack_policy"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        ),
        (
            "Ack wait",
            duration(config["ack_wait"].as_i64().unwrap_or(0)),
        ),
        (
            "Max deliveries",
            limit(config["max_deliver"].as_i64().unwrap_or(-1)),
        ),
        (
            "Max unacked",
            limit(config["max_ack_pending"].as_i64().unwrap_or(-1)),
        ),
        (
            "Waiting",
            format!(
                "{} message(s) not yet delivered",
                info["num_pending"].as_u64().unwrap_or(0)
            ),
        ),
        (
            "Unacked",
            format!(
                "{} message(s) delivered and not acknowledged",
                info["num_ack_pending"].as_u64().unwrap_or(0)
            ),
        ),
        (
            "Redelivered",
            info["num_redelivered"].as_u64().unwrap_or(0).to_string(),
        ),
        (
            "Last delivered",
            match info["delivered"]["stream_seq"].as_u64().unwrap_or(0) {
                0 => "-".to_string(),
                seq => format!("stream sequence {seq}"),
            },
        ),
        (
            "Acknowledged",
            match info["ack_floor"]["stream_seq"].as_u64().unwrap_or(0) {
                0 => "-".to_string(),
                seq => format!("everything up to stream sequence {seq}"),
            },
        ),
    ];
    for (label, value) in rows {
        println!("{label:>14}: {value}");
    }
}

/// Why a consumer handed out nothing, from its CONSUMER.INFO
fn why_no_messages(name: &str, info: Option<&Value>) -> String {
    let mut text = format!("No messages for {name}");
    let Some(info) = info else {
        return text;
    };
    let unacked = info["num_ack_pending"].as_u64().unwrap_or(0);
    if unacked == 0 {
        return text;
    }
    let config = &info["config"];
    text.push_str(&format!(
        ": {unacked} message(s) were delivered and are not acknowledged yet. \
Unless acknowledged, they are delivered again once the ack wait ({}) after their delivery has passed",
        duration(config["ack_wait"].as_i64().unwrap_or(0))
    ));
    let waiting = info["num_pending"].as_u64().unwrap_or(0);
    let max = config["max_ack_pending"].as_i64().unwrap_or(-1);
    if waiting > 0 && max > 0 && unacked >= max as u64 {
        text.push_str(&format!(
            "; {waiting} more message(s) wait until fewer than {max} are unacknowledged (max unacked)"
        ));
    }
    text
}

fn filters(config: &Value) -> String {
    let mut all: Vec<&str> = config["filter_subject"].as_str().into_iter().collect();
    if let Some(list) = config["filter_subjects"].as_array() {
        all.extend(list.iter().filter_map(Value::as_str));
    }
    if all.is_empty() {
        "(all subjects)".to_string()
    } else {
        all.join(", ")
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn duration(nanos: i64) -> String {
    if nanos <= 0 {
        return "-".to_string();
    }
    humantime::format_duration(Duration::from_nanos(nanos as u64)).to_string()
}

fn limit(value: i64) -> String {
    if value <= 0 {
        "unlimited".to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_why_there_are_no_messages() {
        assert_eq!(why_no_messages("c", None), "No messages for c");
        assert_eq!(
            why_no_messages("c", Some(&json!({"num_ack_pending": 0, "num_pending": 0}))),
            "No messages for c"
        );
        let info = json!({
            "num_ack_pending": 1,
            "num_pending": 4,
            "config": {"ack_wait": 30_000_000_000_i64, "max_ack_pending": 1},
        });
        assert_eq!(
            why_no_messages("c", Some(&info)),
            "No messages for c: 1 message(s) were delivered and are not acknowledged yet. \
Unless acknowledged, they are delivered again once the ack wait (30s) after their delivery has passed; \
4 more message(s) wait until fewer than 1 are unacknowledged (max unacked)"
        );
        let info = json!({
            "num_ack_pending": 2,
            "num_pending": 0,
            "config": {"ack_wait": 5_000_000_000_i64, "max_ack_pending": 1000},
        });
        assert!(why_no_messages("c", Some(&info)).ends_with("(5s) after their delivery has passed"));
    }

    #[test]
    fn shows_filters() {
        assert_eq!(filters(&json!({})), "(all subjects)");
        assert_eq!(filters(&json!({"filter_subject": "a.>"})), "a.>");
        assert_eq!(
            filters(&json!({"filter_subjects": ["a.>", "b.*"]})),
            "a.>, b.*"
        );
    }
}
