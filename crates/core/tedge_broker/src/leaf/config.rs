//! The leafnode settings: nats-server's `leafnodes { remotes: [...] }` block
//! and `jetstream { domain }`, or the `broker.leaf.*` settings of tedge.toml

use crate::conf;
use crate::conf::Value;
use anyhow::bail;
use anyhow::Context;
use camino::Utf8PathBuf;
use std::time::Duration;

/// nats-server's default for `leafnodes { reconnect }`
pub(crate) const DEFAULT_RECONNECT: Duration = Duration::from_secs(1);
/// nats-server's default for `tls { timeout }` of a remote
const DEFAULT_TLS_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafConfig {
    /// The JetStream domain, from `jetstream { domain }`: the hub reaches
    /// this broker's JetStream API as `$JS.<domain>.API`
    pub domain: Option<String>,
    /// The name the hubs know this broker by, from `server_name`: they keep one
    /// connection per name. By default, one derived from the store
    pub name: Option<String>,
    pub remotes: Vec<RemoteConfig>,
    /// Wait between attempts to (re)connect a remote
    pub reconnect: Duration,
    /// Settings that are read but not supported, to warn about
    pub ignored: Vec<String>,
}

impl Default for LeafConfig {
    fn default() -> Self {
        LeafConfig {
            domain: None,
            name: None,
            remotes: Vec::new(),
            reconnect: DEFAULT_RECONNECT,
            ignored: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    /// `nats://`, `tls://` or `nats-leaf://` URLs, tried in turn; they may
    /// carry `user:password@` or `token@`
    pub urls: Vec<String>,
    /// A `.creds` file with the user's JWT and nkey seed
    pub credentials: Option<Utf8PathBuf>,
    pub tls: Option<RemoteTls>,
    /// The only subjects received from the hub, besides replies and JetStream;
    /// `None` for all, as nats-server, which has no such setting
    pub imports: Option<Vec<String>>,
    /// Subjects not received from the hub
    pub deny_imports: Vec<String>,
    /// Subjects not sent to the hub
    pub deny_exports: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTls {
    /// CA certificates to verify the hub with; the system's roots without it
    pub ca_file: Option<Utf8PathBuf>,
    pub cert_file: Option<Utf8PathBuf>,
    pub key_file: Option<Utf8PathBuf>,
    pub timeout: Duration,
    /// Start TLS before the hub's INFO (`handshake_first`)
    pub handshake_first: bool,
}

impl Default for RemoteTls {
    fn default() -> Self {
        RemoteTls {
            ca_file: None,
            cert_file: None,
            key_file: None,
            timeout: DEFAULT_TLS_TIMEOUT,
            handshake_first: false,
        }
    }
}

impl LeafConfig {
    /// Whether there is anything for the leafnode support to do
    pub fn is_active(&self) -> bool {
        self.domain.is_some() || !self.remotes.is_empty()
    }

    /// Reads the `leafnodes` block and `jetstream.domain` of a nats-server
    /// style configuration
    pub fn from_conf(text: &str) -> anyhow::Result<LeafConfig> {
        let mut config = LeafConfig::default();
        for (key, value) in conf::parse(text)? {
            match key.as_str() {
                "leafnodes" | "leaf" => config.read_leafnodes(&value)?,
                "server_name" => config.name = Some(scalar(&key, &value)?.to_string()),
                "jetstream" => {
                    if let Value::Map(entries, _) = &value {
                        for (key, value) in entries {
                            if key == "domain" {
                                config.domain = Some(domain(scalar("jetstream.domain", value)?)?);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(config)
    }

    fn read_leafnodes(&mut self, value: &Value) -> anyhow::Result<()> {
        for (key, value) in map("leafnodes", value)? {
            match key.as_str() {
                "remotes" => {
                    let Value::List(remotes, _) = value else {
                        bail!("leafnodes.remotes must be a list");
                    };
                    for remote in remotes {
                        let remote = read_remote(remote, &mut self.ignored).with_context(|| {
                            format!("leafnodes.remotes[{}]", self.remotes.len())
                        })?;
                        self.remotes.push(remote);
                    }
                }
                "reconnect" | "reconnect_interval" => {
                    self.reconnect = duration(key, value)?;
                    if self.reconnect.is_zero() {
                        self.reconnect = DEFAULT_RECONNECT;
                    }
                }
                // Accepting leafnode connections (listen, port, authorization,
                // ...) is not supported.
                _ => self.ignored.push(format!("leafnodes.{key}")),
            }
        }
        Ok(())
    }
}

fn read_remote(value: &Value, ignored: &mut Vec<String>) -> anyhow::Result<RemoteConfig> {
    let mut remote = RemoteConfig {
        urls: Vec::new(),
        credentials: None,
        tls: None,
        imports: None,
        deny_imports: Vec::new(),
        deny_exports: Vec::new(),
    };
    let mut tls_url = false;
    for (key, value) in map("leafnodes.remotes", value)? {
        match key.as_str() {
            "url" | "urls" => remote.urls.extend(strings(key, value)?),
            "credentials" => remote.credentials = Some(scalar(key, value)?.into()),
            "tls" => remote.tls = Some(read_tls(value, ignored)?),
            "deny_imports" | "deny_import" => remote.deny_imports.extend(strings(key, value)?),
            "deny_exports" | "deny_export" => remote.deny_exports.extend(strings(key, value)?),
            // The broker has a single account, which is the one bridged.
            "account" | "local" => {
                let account = scalar(key, value)?;
                if account != "$G" {
                    ignored.push(format!(
                        "leafnodes.remotes.{key} ({account}: tedge-broker has only the global account)"
                    ));
                }
            }
            // Messages are sent uncompressed, as with `compression: off`.
            "compression" => {}
            _ => ignored.push(format!("leafnodes.remotes.{key}")),
        }
    }
    if remote.urls.is_empty() {
        bail!("a remote needs a url");
    }
    for url in &remote.urls {
        let parsed = RemoteUrl::parse(url)?;
        tls_url |= parsed.tls;
    }
    if tls_url && remote.tls.is_none() {
        remote.tls = Some(RemoteTls::default());
    }
    for subject in remote.deny_imports.iter().chain(&remote.deny_exports) {
        if !crate::protocol::is_valid_subscribe_subject(subject.as_bytes()) {
            bail!("invalid subject in deny_imports or deny_exports: {subject:?}");
        }
    }
    Ok(remote)
}

fn read_tls(value: &Value, ignored: &mut Vec<String>) -> anyhow::Result<RemoteTls> {
    let mut tls = RemoteTls::default();
    for (key, value) in map("leafnodes.remotes.tls", value)? {
        match key.as_str() {
            "ca_file" => tls.ca_file = Some(scalar(key, value)?.into()),
            "cert_file" => tls.cert_file = Some(scalar(key, value)?.into()),
            "key_file" => tls.key_file = Some(scalar(key, value)?.into()),
            "timeout" => tls.timeout = duration(key, value)?,
            "handshake_first" | "first" => {
                tls.handshake_first = matches!(scalar(key, value)?, "true" | "on" | "yes")
            }
            _ => ignored.push(format!("leafnodes.remotes.tls.{key}")),
        }
    }
    if tls.cert_file.is_some() != tls.key_file.is_some() {
        bail!("a client certificate needs both cert_file and key_file");
    }
    Ok(tls)
}

/// A remote URL, split into its parts
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUrl {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub password: Option<String>,
}

/// nats-server's default leafnode port
const DEFAULT_LEAF_PORT: u16 = 7422;

impl RemoteUrl {
    pub fn parse(url: &str) -> anyhow::Result<RemoteUrl> {
        let invalid = || anyhow::anyhow!("invalid leafnode remote URL {:?}", redact(url));
        let (scheme, rest) = url.split_once("://").unwrap_or(("nats", url));
        let tls = match scheme {
            "nats" | "nats-leaf" => false,
            "tls" => true,
            _ => return Err(invalid()),
        };
        let rest = rest.split(['/', '?']).next().unwrap_or_default();
        let (userinfo, hostport) = match rest.rsplit_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, rest),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => {
                (host, port.parse().map_err(|_| invalid())?)
            }
            _ => (hostport, DEFAULT_LEAF_PORT),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(invalid());
        }
        let (user, password) = match userinfo {
            Some(info) => match info.split_once(':') {
                Some((user, password)) => (Some(unescape(user)), Some(unescape(password))),
                None => (Some(unescape(info)), None),
            },
            None => (None, None),
        };
        Ok(RemoteUrl {
            tls,
            host: host.to_string(),
            port,
            user,
            password,
        })
    }
}

/// The URL without its password or token, for logs
pub(crate) fn redact(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(start), Some(at)) if at > start => {
            format!("{}://***@{}", &url[..start], &url[at + 1..])
        }
        (None, Some(at)) => format!("***@{}", &url[at + 1..]),
        _ => url.to_string(),
    }
}

/// Decodes `%XX` escapes, as URLs carry special characters in passwords
fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Checks a JetStream domain name as nats-server does: no spaces, dots or wildcards
pub(crate) fn domain(name: &str) -> anyhow::Result<String> {
    if name.is_empty()
        || name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '.' | '*' | '>'))
    {
        bail!("invalid JetStream domain {name:?}: it must not be empty or hold spaces, '.', '*' or '>'");
    }
    Ok(name.to_string())
}

fn map<'a>(key: &str, value: &'a Value) -> anyhow::Result<&'a [(String, Value)]> {
    match value {
        Value::Map(entries, _) => Ok(entries),
        _ => bail!("{key} must be a block"),
    }
}

fn scalar<'a>(key: &str, value: &'a Value) -> anyhow::Result<&'a str> {
    match value {
        Value::Scalar(s, _) => Ok(s),
        _ => bail!("{key} must be a single value"),
    }
}

fn strings(key: &str, value: &Value) -> anyhow::Result<Vec<String>> {
    match value {
        Value::Scalar(s, _) => Ok(vec![s.clone()]),
        Value::List(items, _) => items
            .iter()
            .map(|i| scalar(key, i).map(str::to_string))
            .collect(),
        Value::Map(_, _) => bail!("{key} must be a value or a list"),
    }
}

/// `"1s"`, `"500ms"`, `"2m"`, `"1h"` or a number of seconds
fn duration(key: &str, value: &Value) -> anyhow::Result<Duration> {
    let text = scalar(key, value)?.trim();
    parse_duration(text).with_context(|| format!("invalid duration for {key}: {text:?}"))
}

pub(crate) fn parse_duration(text: &str) -> anyhow::Result<Duration> {
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.parse()?;
    let seconds = match unit.trim() {
        "" | "s" => number,
        "ms" => number / 1000.0,
        "m" => number * 60.0,
        "h" => number * 3600.0,
        unit => bail!("unknown unit {unit:?}"),
    };
    Ok(Duration::try_from_secs_f64(seconds)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn reads_the_remotes_of_a_nats_server_configuration() {
        let config = LeafConfig::from_conf(
            r#"
            listen: 127.0.0.1:4222
            server_name: edge
            jetstream { store_dir: "/tmp/js", domain: dev1 }
            leafnodes {
              reconnect: "5s"
              remotes: [
                {
                  urls: ["tls://hub1:7422", "tls://hub2:7422"]
                  credentials: "/etc/tedge/leaf.creds"
                  tls: { ca_file: "/etc/ssl/hub.pem", handshake_first: true }
                  deny_imports: ["secret.>"]
                  deny_exports: ["local.>", "te.*.debug"]
                }
              ]
            }
            "#,
        )
        .unwrap();

        assert_eq!(
            config,
            LeafConfig {
                domain: Some("dev1".into()),
                name: Some("edge".into()),
                reconnect: Duration::from_secs(5),
                remotes: vec![RemoteConfig {
                    urls: vec!["tls://hub1:7422".into(), "tls://hub2:7422".into()],
                    credentials: Some("/etc/tedge/leaf.creds".into()),
                    tls: Some(RemoteTls {
                        ca_file: Some("/etc/ssl/hub.pem".into()),
                        handshake_first: true,
                        ..RemoteTls::default()
                    }),
                    imports: None,
                    deny_imports: vec!["secret.>".into()],
                    deny_exports: vec!["local.>".into(), "te.*.debug".into()],
                }],
                ignored: vec![],
            }
        );
    }

    #[test]
    fn keys_are_read_whatever_their_case() {
        let config = LeafConfig::from_conf(
            r#"
            Server_Name: Edge
            JetStream { Domain: Dev1 }
            LeafNodes {
              Reconnect: "5s"
              Remotes: [{
                URL: "nats://Hub:7422"
                Credentials: "/Leaf.creds"
                TLS { CA_File: "/CA.pem", Handshake_First: true }
                Deny_Imports: "Secret.>"
                Deny_Exports: ["Local.>"]
              }]
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            config,
            LeafConfig {
                domain: Some("Dev1".into()),
                name: Some("Edge".into()),
                reconnect: Duration::from_secs(5),
                remotes: vec![RemoteConfig {
                    urls: vec!["nats://Hub:7422".into()],
                    credentials: Some("/Leaf.creds".into()),
                    tls: Some(RemoteTls {
                        ca_file: Some("/CA.pem".into()),
                        handshake_first: true,
                        ..RemoteTls::default()
                    }),
                    imports: None,
                    deny_imports: vec!["Secret.>".into()],
                    deny_exports: vec!["Local.>".into()],
                }],
                ignored: vec![],
            }
        );
    }

    #[test]
    fn a_tls_url_turns_on_tls_and_hub_mode_settings_are_reported() {
        let config = LeafConfig::from_conf(
            r#"leafnodes { listen: 0.0.0.0:7422, remotes: [ { url: "tls://hub:7422", account: ACME } ] }"#,
        )
        .unwrap();

        assert_eq!(config.remotes[0].tls, Some(RemoteTls::default()));
        assert_eq!(
            config.ignored,
            vec![
                "leafnodes.listen".to_string(),
                "leafnodes.remotes.account (ACME: tedge-broker has only the global account)"
                    .to_string()
            ]
        );
        assert!(config.is_active());
        assert!(!LeafConfig::from_conf("listen: 4222").unwrap().is_active());
    }

    #[test]
    fn rejects_invalid_remotes() {
        for text in [
            "leafnodes { remotes: [ { credentials: a.creds } ] }",
            "leafnodes { remotes: [ { url: \"http://hub\" } ] }",
            "leafnodes { remotes: [ { url: hub, deny_imports: [\"a..b\"] } ] }",
            "leafnodes { remotes: [ { url: hub, tls: { cert_file: a.pem } } ] }",
            "leafnodes { remotes: { url: hub } }",
            "jetstream { domain: \"a.b\" }",
        ] {
            assert!(LeafConfig::from_conf(text).is_err(), "accepted {text}");
        }
    }

    #[test]
    fn parses_urls_with_credentials_and_default_port() {
        assert_eq!(
            RemoteUrl::parse("nats://leaf:p%40ss@hub.example.com:7422").unwrap(),
            RemoteUrl {
                tls: false,
                host: "hub.example.com".into(),
                port: 7422,
                user: Some("leaf".into()),
                password: Some("p@ss".into()),
            }
        );
        let url = RemoteUrl::parse("tls://token@[::1]").unwrap();
        assert_eq!((url.tls, url.host.as_str(), url.port), (true, "::1", 7422));
        assert_eq!(url.user.as_deref(), Some("token"));
        assert_eq!(RemoteUrl::parse("hub:1234").unwrap().port, 1234);
        assert_eq!(
            redact("nats://leaf:secret@hub:7422"),
            "nats://***@hub:7422".to_string()
        );
        assert_eq!(redact("nats://hub:7422"), "nats://hub:7422".to_string());
    }

    #[test]
    fn parses_durations_as_nats_server_does() {
        assert_eq!(parse_duration("1s").unwrap(), Duration::from_secs(1));
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("3").unwrap(), Duration::from_secs(3));
        assert!(parse_duration("soon").is_err());
    }
}
