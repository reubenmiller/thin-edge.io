//! The subset of the nats-server configuration file format that the broker understands
//!
//! Top-level `key: value` (or `key = value`) entries are read, plus
//! `store_dir` and `sync_interval` inside a `jetstream { ... }` block and
//! `listen`, `host` and `port` inside an `mqtt { ... }` block.
//! Other blocks and unknown keys are reported back so the caller can warn
//! that they are ignored.

use camino::Utf8PathBuf;
use std::net::SocketAddr;
use std::time::Duration;

pub(crate) const DEFAULT_PORT: u16 = 4222;
pub(crate) const DEFAULT_MAX_PAYLOAD: usize = 1024 * 1024;
pub(crate) const DEFAULT_MQTT_PORT: u16 = 1883;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BrokerConfig {
    pub listen: SocketAddr,
    pub server_name: String,
    pub max_payload: usize,
    pub jetstream: Option<JetStreamConfig>,
    /// Address for MQTT clients; MQTT is off without an `mqtt` block
    pub mqtt: Option<SocketAddr>,
    /// Keys and blocks in the file that are not supported
    pub ignored: Vec<String>,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        BrokerConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
            server_name: "tedge-broker".to_string(),
            max_payload: DEFAULT_MAX_PAYLOAD,
            jetstream: None,
            mqtt: None,
            ignored: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JetStreamConfig {
    pub store_dir: Utf8PathBuf,
    /// `None` means `fsync` before acknowledging every publish
    pub sync_interval: Option<Duration>,
}

impl Default for JetStreamConfig {
    fn default() -> Self {
        JetStreamConfig {
            store_dir: std::env::temp_dir()
                .join("tedge-broker")
                .try_into()
                .unwrap_or_else(|_| Utf8PathBuf::from("/tmp/tedge-broker")),
            sync_interval: Some(Duration::from_secs(1)),
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ConfigError {
    #[error("Invalid value for {key} on line {line}: {value}")]
    InvalidValue {
        key: String,
        line: usize,
        value: String,
    },

    #[error("Unbalanced braces in configuration")]
    UnbalancedBraces,
}

impl std::str::FromStr for BrokerConfig {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut config = BrokerConfig::default();
        let mut host: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut depth = 0usize;
        let mut block: Option<String> = None;
        let mut mqtt_host: Option<String> = None;
        let mut mqtt_port: Option<u16> = None;

        for (index, raw) in text.lines().enumerate() {
            let line_no = index + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if depth > 0 {
                if depth == 1 && !line.starts_with('}') {
                    if let Some(name) = &block {
                        config.read_block_entries(
                            name,
                            line,
                            line_no,
                            &mut mqtt_host,
                            &mut mqtt_port,
                        )?;
                    }
                }
                depth += line.matches('{').count();
                depth = depth
                    .checked_sub(line.matches('}').count())
                    .ok_or(ConfigError::UnbalancedBraces)?;
                if depth == 0 {
                    block = None;
                }
                continue;
            }
            let (key, value) = split_key_value(line);
            if value.starts_with('{') {
                if key == "jetstream" || key == "mqtt" {
                    if key == "jetstream" {
                        config.jetstream.get_or_insert_with(Default::default);
                    } else {
                        mqtt_port.get_or_insert(DEFAULT_MQTT_PORT);
                    }
                    // Entries on the same line: `jetstream { store_dir: "/x" }`
                    let inline = value
                        .strip_prefix('{')
                        .unwrap_or(value)
                        .split('}')
                        .next()
                        .unwrap_or_default();
                    config.read_block_entries(
                        key,
                        inline,
                        line_no,
                        &mut mqtt_host,
                        &mut mqtt_port,
                    )?;
                    block = Some(key.to_string());
                } else {
                    config.ignored.push(key.to_string());
                }
                depth = (line.matches('{').count())
                    .checked_sub(line.matches('}').count())
                    .ok_or(ConfigError::UnbalancedBraces)?;
                if depth == 0 {
                    block = None;
                }
                continue;
            }
            let value = value.trim_matches(|c| c == '"' || c == '\'');
            let invalid = || ConfigError::InvalidValue {
                key: key.to_string(),
                line: line_no,
                value: value.to_string(),
            };
            match key {
                "jetstream" => match value {
                    "enabled" | "true" | "on" => {
                        config.jetstream.get_or_insert_with(Default::default);
                    }
                    "disabled" | "false" | "off" => config.jetstream = None,
                    _ => return Err(invalid()),
                },
                "listen" => {
                    let (h, p) = value.rsplit_once(':').ok_or_else(invalid)?;
                    host = Some(h.to_string());
                    port = Some(p.parse().map_err(|_| invalid())?);
                }
                "host" | "net" => host = Some(value.to_string()),
                "port" => port = Some(value.parse().map_err(|_| invalid())?),
                "server_name" => config.server_name = value.to_string(),
                "max_payload" => config.max_payload = value.parse().map_err(|_| invalid())?,
                _ => config.ignored.push(key.to_string()),
            }
        }
        if depth != 0 {
            return Err(ConfigError::UnbalancedBraces);
        }

        let host = host.unwrap_or_else(|| config.listen.ip().to_string());
        let port = port.unwrap_or(config.listen.port());
        config.listen = socket_addr("listen", &host, port)?;
        if let Some(mqtt_port) = mqtt_port {
            let mqtt_host = mqtt_host.unwrap_or_else(|| host.clone());
            config.mqtt = Some(socket_addr("mqtt.listen", &mqtt_host, mqtt_port)?);
        }
        Ok(config)
    }
}

fn socket_addr(key: &str, host: &str, port: u16) -> Result<SocketAddr, ConfigError> {
    format!("{host}:{port}")
        .parse()
        .map_err(|_| ConfigError::InvalidValue {
            key: key.to_string(),
            line: 0,
            value: format!("{host}:{port}"),
        })
}

impl BrokerConfig {
    fn read_block_entries(
        &mut self,
        block: &str,
        text: &str,
        line_no: usize,
        mqtt_host: &mut Option<String>,
        mqtt_port: &mut Option<u16>,
    ) -> Result<(), ConfigError> {
        match block {
            "jetstream" => self.read_jetstream_entries(text, line_no),
            _ => self.read_mqtt_entries(text, line_no, mqtt_host, mqtt_port),
        }
    }

    /// Reads `listen`, `host` and `port` of an `mqtt` block
    fn read_mqtt_entries(
        &mut self,
        text: &str,
        line_no: usize,
        host: &mut Option<String>,
        port: &mut Option<u16>,
    ) -> Result<(), ConfigError> {
        for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (key, value) = split_key_value(entry);
            let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
            let invalid = || ConfigError::InvalidValue {
                key: format!("mqtt.{key}"),
                line: line_no,
                value: value.to_string(),
            };
            match key {
                "listen" => {
                    let (h, p) = value.rsplit_once(':').ok_or_else(invalid)?;
                    *host = Some(h.to_string());
                    *port = Some(p.parse().map_err(|_| invalid())?);
                }
                "host" => *host = Some(value.to_string()),
                "port" => *port = Some(value.parse().map_err(|_| invalid())?),
                _ => self.ignored.push(format!("mqtt.{key}")),
            }
        }
        Ok(())
    }

    /// Reads `key: value` entries of a `jetstream` block, separated by commas
    fn read_jetstream_entries(&mut self, text: &str, line_no: usize) -> Result<(), ConfigError> {
        for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (key, value) = split_key_value(entry);
            let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
            let js = self.jetstream.get_or_insert_with(Default::default);
            match key {
                "store_dir" => js.store_dir = value.into(),
                "sync_interval" | "sync" => {
                    js.sync_interval =
                        parse_sync_interval(value).ok_or_else(|| ConfigError::InvalidValue {
                            key: key.to_string(),
                            line: line_no,
                            value: value.to_string(),
                        })?
                }
                _ => self.ignored.push(format!("jetstream.{key}")),
            }
        }
        Ok(())
    }
}

/// `always`, or a duration such as `500ms`, `2s` or `2m`
fn parse_sync_interval(value: &str) -> Option<Option<Duration>> {
    if value == "always" {
        return Some(None);
    }
    let split = value.find(|c: char| !c.is_ascii_digit())?;
    let (n, unit) = value.split_at(split);
    let n: u64 = n.parse().ok()?;
    let d = match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n * 60),
        "h" => Duration::from_secs(n * 3600),
        _ => return None,
    };
    Some(Some(d))
}

fn strip_comment(line: &str) -> &str {
    let end = [line.find('#'), line.find("//")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(line.len());
    &line[..end]
}

fn split_key_value(line: &str) -> (&str, &str) {
    match line.find([':', '=', ' ', '\t', '{']) {
        Some(pos) => {
            let key = line[..pos].trim();
            let value = line[pos..].trim_start_matches([':', '=', ' ', '\t']).trim();
            (key, value)
        }
        None => (line, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn reads_listen_address_jetstream_and_reports_unsupported_blocks() {
        let text = r#"
            server_name: edge
            listen: 127.0.0.1:14222   # NATS clients
            jetstream {
              store_dir: "/tmp/js"
              sync_interval: always
              max_file_store: 1G
            }
            mqtt { listen: 127.0.0.1:11883, ack_wait: 30s }
            leafnodes { port: 7422 }
            max_payload = 65536
        "#;
        let config: BrokerConfig = text.parse().unwrap();
        assert_eq!(config.listen, "127.0.0.1:14222".parse().unwrap());
        assert_eq!(config.server_name, "edge");
        assert_eq!(config.max_payload, 65536);
        assert_eq!(
            config.jetstream,
            Some(JetStreamConfig {
                store_dir: "/tmp/js".into(),
                sync_interval: None,
            })
        );
        assert_eq!(config.mqtt, Some("127.0.0.1:11883".parse().unwrap()));
        assert_eq!(
            config.ignored,
            vec!["jetstream.max_file_store", "mqtt.ack_wait", "leafnodes"]
        );
    }

    #[test]
    fn reads_a_jetstream_block_written_on_one_line() {
        let config: BrokerConfig = r#"jetstream { store_dir: "/data/js", sync_interval: 2s }"#
            .parse()
            .unwrap();
        assert_eq!(
            config.jetstream,
            Some(JetStreamConfig {
                store_dir: "/data/js".into(),
                sync_interval: Some(Duration::from_secs(2)),
            })
        );
    }

    #[test]
    fn jetstream_is_off_unless_configured() {
        let config: BrokerConfig = "port: 5000".parse().unwrap();
        assert_eq!(config.jetstream, None);
        let config: BrokerConfig = "jetstream: enabled".parse().unwrap();
        assert_eq!(
            config.jetstream.map(|js| js.sync_interval),
            Some(Some(Duration::from_secs(1)))
        );
    }

    #[test]
    fn reads_sync_intervals() {
        assert_eq!(parse_sync_interval("always"), Some(None));
        assert_eq!(
            parse_sync_interval("250ms"),
            Some(Some(Duration::from_millis(250)))
        );
        assert_eq!(
            parse_sync_interval("2m"),
            Some(Some(Duration::from_secs(120)))
        );
        assert_eq!(parse_sync_interval("soon"), None);
    }

    #[test]
    fn mqtt_uses_the_default_port_and_the_nats_host() {
        let config: BrokerConfig = "listen: 0.0.0.0:4222\nmqtt {\n}".parse().unwrap();
        assert_eq!(config.mqtt, Some("0.0.0.0:1883".parse().unwrap()));
        let config: BrokerConfig = "mqtt { port: 1884 }".parse().unwrap();
        assert_eq!(config.mqtt, Some("127.0.0.1:1884".parse().unwrap()));
        let config: BrokerConfig = "port: 4222".parse().unwrap();
        assert_eq!(config.mqtt, None);
    }

    #[test]
    fn port_alone_keeps_the_default_host() {
        let config: BrokerConfig = "port: 5000".parse().unwrap();
        assert_eq!(config.listen, "127.0.0.1:5000".parse().unwrap());
    }

    #[test]
    fn rejects_a_port_that_is_not_a_number() {
        let err = "port: abc".parse::<BrokerConfig>().unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { line: 1, .. }));
    }

    #[test]
    fn rejects_an_unclosed_block() {
        let err = "jetstream {\n store_dir: x\n"
            .parse::<BrokerConfig>()
            .unwrap_err();
        assert_eq!(err, ConfigError::UnbalancedBraces);
    }
}
