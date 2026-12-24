//! `tedge nats stream`: manage JetStream streams, which keep the messages
//! published on their subjects for `tedge nats replay`

use anyhow::bail;
use anyhow::Context;
use serde_json::json;
use serde_json::Value;
use std::time::Duration;
use tedge_broker::client::Client;
use tedge_config::models::SecondsOrHumanTime;

#[derive(clap::Subcommand, Debug)]
pub enum StreamCmd {
    /// Create a stream that keeps the messages published on its subjects
    ///
    /// Example: tedge nats stream add APP --subject 'app.>' --max-age 1d --max-bytes 10MiB
    Add {
        /// Name of the stream (letters, digits, - and _)
        name: String,
        /// Subject to keep, which may hold the wildcards * and > (repeatable)
        #[clap(long = "subject", short = 'S', required = true, value_delimiter = ',')]
        subjects: Vec<String>,
        /// Where to keep the messages: only on disk (file) is supported
        #[clap(long, value_enum, default_value_t = Storage::File)]
        storage: Storage,
        #[command(flatten)]
        limits: Limits,
    },

    /// List the streams with their message counts and sizes
    #[clap(alias = "list")]
    Ls {
        /// Print the server's JSON
        #[clap(long)]
        json: bool,
    },

    /// Show a stream's settings and what it holds
    Info {
        name: String,
        /// Print the server's JSON
        #[clap(long)]
        json: bool,
    },

    /// Change some of a stream's settings and keep the others
    ///
    /// Example: tedge nats stream edit TEDGE --max-age 30d
    Edit {
        name: String,
        /// Replace the stream's subjects (repeatable)
        #[clap(long = "subject", short = 'S', value_delimiter = ',')]
        subjects: Vec<String>,
        #[command(flatten)]
        limits: Limits,
    },

    /// Delete the messages a stream holds, and keep the stream
    Purge {
        name: String,
        /// Only the messages on this subject (wildcards allowed)
        #[clap(long)]
        subject: Option<String>,
    },

    /// Delete a stream and all its messages
    #[clap(alias = "delete")]
    Rm { name: String },
}

#[derive(clap::Args, Debug, Default)]
pub struct Limits {
    /// Drop messages older than this (e.g., 1h, 7d); 0 keeps them forever
    #[clap(long)]
    max_age: Option<SecondsOrHumanTime>,
    /// Hold at most this many bytes (e.g., 64MiB, 500KB, 1048576, or unlimited)
    #[clap(long, value_parser = parse_size)]
    max_bytes: Option<i64>,
    /// Hold at most this many messages (or unlimited)
    #[clap(long, value_parser = parse_count)]
    max_msgs: Option<i64>,
    /// When full, drop the oldest messages (old) or refuse new ones (new)
    #[clap(long, value_enum)]
    discard: Option<Discard>,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum Storage {
    File,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum Discard {
    Old,
    New,
}

impl Limits {
    fn apply(&self, config: &mut Value) {
        if let Some(age) = &self.max_age {
            config["max_age"] = json!(u64::try_from(age.duration().as_nanos()).unwrap_or(u64::MAX));
        }
        if let Some(bytes) = self.max_bytes {
            config["max_bytes"] = json!(bytes);
        }
        if let Some(msgs) = self.max_msgs {
            config["max_msgs"] = json!(msgs);
        }
        if let Some(discard) = self.discard {
            config["discard"] = json!(match discard {
                Discard::Old => "old",
                Discard::New => "new",
            });
        }
    }

    fn is_empty(&self) -> bool {
        self.max_age.is_none()
            && self.max_bytes.is_none()
            && self.max_msgs.is_none()
            && self.discard.is_none()
    }
}

impl StreamCmd {
    pub fn description(&self) -> String {
        match self {
            StreamCmd::Add { name, .. } => format!("create the stream {name}"),
            StreamCmd::Ls { .. } => "list the streams".to_string(),
            StreamCmd::Info { name, .. } => format!("show the stream {name}"),
            StreamCmd::Edit { name, .. } => format!("change the stream {name}"),
            StreamCmd::Purge { name, .. } => format!("purge the stream {name}"),
            StreamCmd::Rm { name } => format!("delete the stream {name}"),
        }
    }

    pub async fn run(&self, client: &mut Client) -> anyhow::Result<()> {
        match self {
            StreamCmd::Add {
                name,
                subjects,
                storage,
                limits,
            } => {
                let mut config = json!({
                    "name": name,
                    "subjects": subjects,
                    "storage": match storage {
                        Storage::File => "file",
                    },
                });
                limits.apply(&mut config);
                let info = match client
                    .jetstream_api(&format!("STREAM.CREATE.{name}"), config)
                    .await
                {
                    Ok(info) => info,
                    Err(err) if err.to_string().contains("overlap") => {
                        return Err(anyhow::Error::new(err).context(format!(
                            "cannot create the stream {name}: another stream already keeps some of \
these subjects (see tedge nats stream ls). tedge-broker keeps everything under the topic root \
in the TEDGE stream; use other subjects, or set broker.stream.enable to false to manage those \
streams yourself"
                        )))
                    }
                    Err(err) => {
                        return Err(anyhow::Error::new(err)
                            .context(format!("cannot create the stream {name}")))
                    }
                };
                print_info(&info);
            }

            StreamCmd::Ls { json } => {
                let streams = list(client).await?;
                if *json {
                    println!("{}", Value::Array(streams));
                } else {
                    print_list(&streams);
                }
            }

            StreamCmd::Info { name, json } => {
                let info = client
                    .jetstream_api(&format!("STREAM.INFO.{name}"), Value::Null)
                    .await
                    .with_context(|| format!("cannot read the stream {name}"))?;
                if *json {
                    println!("{info}");
                } else {
                    print_info(&info);
                }
            }

            StreamCmd::Edit {
                name,
                subjects,
                limits,
            } => {
                if subjects.is_empty() && limits.is_empty() {
                    bail!("nothing to change: give --subject, --max-age, --max-bytes, --max-msgs or --discard");
                }
                // An update replaces the whole configuration, so start from the current one.
                let info = client
                    .jetstream_api(&format!("STREAM.INFO.{name}"), Value::Null)
                    .await
                    .with_context(|| format!("cannot read the stream {name}"))?;
                let mut config = info["config"].clone();
                if !subjects.is_empty() {
                    config["subjects"] = json!(subjects);
                }
                limits.apply(&mut config);
                let info = client
                    .jetstream_api(&format!("STREAM.UPDATE.{name}"), config)
                    .await
                    .with_context(|| format!("cannot change the stream {name}"))?;
                print_info(&info);
                if name == "TEDGE" {
                    eprintln!(
                        "Note: tedge-broker resets the TEDGE stream to broker.stream.max_age and \
broker.stream.max_bytes when it starts; set those to keep this change"
                    );
                }
            }

            StreamCmd::Purge { name, subject } => {
                let body = match subject {
                    Some(subject) => json!({ "filter": subject }),
                    None => Value::Null,
                };
                let reply = client
                    .jetstream_api(&format!("STREAM.PURGE.{name}"), body)
                    .await
                    .with_context(|| format!("cannot purge the stream {name}"))?;
                println!(
                    "Deleted {} message(s) from {name}",
                    reply["purged"].as_u64().unwrap_or(0)
                );
            }

            StreamCmd::Rm { name } => {
                client
                    .jetstream_api(&format!("STREAM.DELETE.{name}"), Value::Null)
                    .await
                    .with_context(|| format!("cannot delete the stream {name}"))?;
                println!("Deleted the stream {name}");
            }
        }
        Ok(())
    }
}

/// Every stream's info, following the server's pages
async fn list(client: &mut Client) -> anyhow::Result<Vec<Value>> {
    let mut streams = Vec::new();
    loop {
        let page = client
            .jetstream_api("STREAM.LIST", json!({ "offset": streams.len() }))
            .await
            .context("cannot list the streams")?;
        let items = page["streams"].as_array().cloned().unwrap_or_default();
        let total = page["total"].as_u64().unwrap_or(0) as usize;
        if items.is_empty() {
            return Ok(streams);
        }
        streams.extend(items);
        if streams.len() >= total {
            return Ok(streams);
        }
    }
}

fn print_list(streams: &[Value]) {
    if streams.is_empty() {
        println!("No streams");
        return;
    }
    let rows: Vec<[String; 5]> = streams
        .iter()
        .map(|s| {
            [
                s["config"]["name"].as_str().unwrap_or_default().to_string(),
                subjects(&s["config"]),
                s["state"]["messages"].as_u64().unwrap_or(0).to_string(),
                size(s["state"]["bytes"].as_i64().unwrap_or(0)),
                time(&s["state"]["last_ts"]),
            ]
        })
        .collect();
    let headers = ["NAME", "SUBJECTS", "MESSAGES", "SIZE", "LAST MESSAGE"];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let line = |cells: [&str; 5]| {
        let mut out = String::new();
        for (i, (cell, width)) in cells.iter().zip(widths).enumerate() {
            if i == 4 {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:width$}  "));
            }
        }
        println!("{}", out.trim_end());
    };
    line(headers);
    for row in &rows {
        line(row.each_ref().map(String::as_str));
    }
}

fn print_info(info: &Value) {
    let config = &info["config"];
    let state = &info["state"];
    let rows = [
        (
            "Stream",
            config["name"].as_str().unwrap_or_default().to_string(),
        ),
        ("Subjects", subjects(config)),
        (
            "Storage",
            config["storage"].as_str().unwrap_or("file").to_string(),
        ),
        ("Max age", age(config["max_age"].as_i64().unwrap_or(0))),
        (
            "Max size",
            limit(config["max_bytes"].as_i64().unwrap_or(-1), size),
        ),
        (
            "Max messages",
            limit(config["max_msgs"].as_i64().unwrap_or(-1), |n| n.to_string()),
        ),
        (
            "When full",
            match config["discard"].as_str() {
                Some("new") => "refuse new messages".to_string(),
                _ => "drop the oldest messages".to_string(),
            },
        ),
        (
            "Messages",
            state["messages"].as_u64().unwrap_or(0).to_string(),
        ),
        ("Size", size(state["bytes"].as_i64().unwrap_or(0))),
        (
            "Subjects held",
            state["num_subjects"].as_u64().unwrap_or(0).to_string(),
        ),
        ("First message", seq_time(state, "first")),
        ("Last message", seq_time(state, "last")),
        (
            "Consumers",
            state["consumer_count"].as_u64().unwrap_or(0).to_string(),
        ),
    ];
    for (label, value) in rows {
        println!("{label:>14}: {value}");
    }
}

fn subjects(config: &Value) -> String {
    config["subjects"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn seq_time(state: &Value, which: &str) -> String {
    if state["messages"].as_u64().unwrap_or(0) == 0 {
        return "-".to_string();
    }
    format!(
        "#{} at {}",
        state[format!("{which}_seq")].as_u64().unwrap_or(0),
        time(&state[format!("{which}_ts")])
    )
}

/// The server sends the epoch (or earlier) for a stream without messages
fn time(value: &Value) -> String {
    match value.as_str() {
        // Without a message: the zero time of nats-server, or the one of tedge-broker
        Some(t) if !["0001", "1677", "1970"].iter().any(|y| t.starts_with(y)) => t.to_string(),
        _ => "-".to_string(),
    }
}

fn age(nanos: i64) -> String {
    if nanos <= 0 {
        return "unlimited".to_string();
    }
    humantime::format_duration(Duration::from_nanos(nanos as u64)).to_string()
}

fn limit(value: i64, show: impl Fn(i64) -> String) -> String {
    if value <= 0 {
        "unlimited".to_string()
    } else {
        show(value)
    }
}

fn size(bytes: i64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for u in UNITS {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = u;
    }
    format!("{value:.1} {unit}")
}

/// Parses a size such as `1048576`, `64MiB`, `500KB` or `unlimited` (-1)
fn parse_size(src: &str) -> Result<i64, String> {
    let s = src.trim();
    if s.eq_ignore_ascii_case("unlimited") || s == "-1" {
        return Ok(-1);
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (number, unit) = s.split_at(split);
    let number: i64 = number
        .parse()
        .map_err(|_| format!("expected a size such as 64MiB or 1048576, got {src:?}"))?;
    let factor: i64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1 << 10,
        "m" | "mib" => 1 << 20,
        "g" | "gib" => 1 << 30,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        _ => {
            return Err(format!(
                "unknown size unit in {src:?}: use B, KiB, MiB, GiB, KB, MB or GB"
            ))
        }
    };
    number
        .checked_mul(factor)
        .ok_or_else(|| format!("size too large: {src:?}"))
}

fn parse_count(src: &str) -> Result<i64, String> {
    if src.eq_ignore_ascii_case("unlimited") {
        return Ok(-1);
    }
    src.parse()
        .map_err(|_| format!("expected a number or unlimited, got {src:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_stream_has_no_last_message() {
        for zero in ["0001-01-01T00:00:00Z", "1677-09-21T00:12:43.145224192Z"] {
            assert_eq!(time(&Value::from(zero)), "-");
        }
        let time_of_message = "2026-01-02T03:04:05Z";
        assert_eq!(time(&Value::from(time_of_message)), time_of_message);
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("1048576"), Ok(1_048_576));
        assert_eq!(parse_size("64MiB"), Ok(64 << 20));
        assert_eq!(parse_size("64M"), Ok(64 << 20));
        assert_eq!(parse_size("500KB"), Ok(500_000));
        assert_eq!(parse_size("unlimited"), Ok(-1));
        assert!(parse_size("ten").is_err());
        assert!(parse_size("5 parsecs").is_err());
    }

    #[test]
    fn shows_sizes_and_ages() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(64 << 20), "64.0 MiB");
        assert_eq!(age(0), "unlimited");
        assert_eq!(age(3_600_000_000_000), "1h");
    }

    #[test]
    fn edits_only_the_given_limits() {
        let mut config = json!({"name": "S", "max_bytes": 1024, "max_age": 5});
        Limits {
            max_age: Some("1h".parse().unwrap()),
            ..Limits::default()
        }
        .apply(&mut config);
        assert_eq!(config["max_bytes"], 1024);
        assert_eq!(config["max_age"], 3_600_000_000_000u64);
    }
}
