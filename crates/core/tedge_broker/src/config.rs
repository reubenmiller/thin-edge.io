//! The subset of the nats-server configuration file format that the broker understands
//!
//! Only top-level `key: value` (or `key = value`) entries are read.
//! Blocks such as `jetstream { ... }` and unknown keys are reported back
//! so the caller can warn that they are ignored.

use std::net::SocketAddr;

pub(crate) const DEFAULT_PORT: u16 = 4222;
pub(crate) const DEFAULT_MAX_PAYLOAD: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BrokerConfig {
    pub listen: SocketAddr,
    pub server_name: String,
    pub max_payload: usize,
    /// Keys and blocks in the file that are not supported
    pub ignored: Vec<String>,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        BrokerConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
            server_name: "tedge-broker".to_string(),
            max_payload: DEFAULT_MAX_PAYLOAD,
            ignored: Vec::new(),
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

        for (index, raw) in text.lines().enumerate() {
            let line_no = index + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if depth > 0 {
                depth += line.matches('{').count();
                depth = depth
                    .checked_sub(line.matches('}').count())
                    .ok_or(ConfigError::UnbalancedBraces)?;
                continue;
            }
            let (key, value) = split_key_value(line);
            if value.starts_with('{') {
                config.ignored.push(key.to_string());
                depth = (line.matches('{').count())
                    .checked_sub(line.matches('}').count())
                    .ok_or(ConfigError::UnbalancedBraces)?;
                continue;
            }
            let value = value.trim_matches(|c| c == '"' || c == '\'');
            let invalid = || ConfigError::InvalidValue {
                key: key.to_string(),
                line: line_no,
                value: value.to_string(),
            };
            match key {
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
        config.listen =
            format!("{host}:{port}")
                .parse()
                .map_err(|_| ConfigError::InvalidValue {
                    key: "listen".to_string(),
                    line: 0,
                    value: format!("{host}:{port}"),
                })?;
        Ok(config)
    }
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
    fn reads_listen_address_and_reports_unsupported_blocks() {
        let text = r#"
            server_name: edge
            listen: 127.0.0.1:14222   # NATS clients
            jetstream {
              store_dir: "/tmp/js"
            }
            mqtt { listen: 127.0.0.1:1883 }
            max_payload = 65536
        "#;
        let config: BrokerConfig = text.parse().unwrap();
        assert_eq!(config.listen, "127.0.0.1:14222".parse().unwrap());
        assert_eq!(config.server_name, "edge");
        assert_eq!(config.max_payload, 65536);
        assert_eq!(config.ignored, vec!["jetstream", "mqtt"]);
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
