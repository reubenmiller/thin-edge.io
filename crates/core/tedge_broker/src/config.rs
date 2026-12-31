//! The subset of the nats-server configuration that the broker understands
//!
//! Read: `listen`, `host`, `port`, `server_name`, `max_payload`,
//! `max_pending`, `max_connections`, `no_auth_user`, and the blocks `jetstream` (`store_dir`, `sync_interval`),
//! `tls`, `authorization`, `accounts`, `system_account`, `websocket` (`listen`, `host`, `port`, `tls`,
//! `no_tls`, `same_origin`, `allowed_origins`, `handshake_timeout`) and `mqtt`
//! (`listen`, `host`, `port`, `tls`, `authorization`, `max_keepalive`, `max_queued_messages`, `max_queued_bytes`,
//! `max_total_queued_bytes`, and a `websocket` block as the top-level one). Other keys are reported back so the caller can warn
//! that they are ignored, but those that restrict who may connect, or what they
//! may do, are refused: ignoring them would leave the broker open.

use crate::auth::config::AccountConfig;
use crate::auth::config::ResponsePermission;
use crate::auth::jwt::OperatorConfig;
use crate::conf;
use crate::conf::SyntaxError;
use crate::conf::Value;
use camino::Utf8PathBuf;
use std::net::SocketAddr;
use std::time::Duration;

pub(crate) const DEFAULT_PORT: u16 = 4222;
pub(crate) const DEFAULT_MAX_PAYLOAD: usize = 1024 * 1024;
/// The largest MQTT packet (the maximum remaining length), as mosquitto and the
/// thin-edge.io MQTT clients allow
pub(crate) const MQTT_MAX_PAYLOAD: usize = 268_435_455;
pub(crate) const DEFAULT_MQTT_PORT: u16 = 1883;
/// nats-server's defaults for the TLS handshake and for CONNECT to arrive
pub(crate) const DEFAULT_TLS_TIMEOUT: Duration = Duration::from_secs(2);
/// nats-server's default for a websocket client to complete the HTTP upgrade
pub(crate) const DEFAULT_WEBSOCKET_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BrokerConfig {
    pub listen: SocketAddr,
    pub server_name: String,
    pub max_payload: usize,
    /// Bytes queued for a NATS client before it is disconnected as a slow
    /// consumer; one message always fits. `None` depends on the RAM ([crate::limits])
    pub max_pending: Option<usize>,
    /// Clients connected at a time, to all listeners; `None` leaves some of the
    /// file descriptors the process may open for the broker itself
    pub max_connections: Option<usize>,
    pub jetstream: Option<JetStreamConfig>,
    pub tls: Option<TlsConfig>,
    pub auth: Option<AuthConfig>,
    /// User for clients that present no credentials
    pub no_auth_user: Option<String>,
    /// MQTT is off without an `mqtt` block
    pub mqtt: Option<MqttConfig>,
    /// Accounts besides the global one (`$G`), each a subject namespace
    pub accounts: Vec<AccountConfig>,
    /// The account of the broker's own services, `$SYS` by default
    pub system_account: Option<String>,
    /// Operator mode: accounts and users from JWTs
    pub operator: Option<OperatorConfig>,
    /// NATS clients over websockets, and MQTT clients on paths ending in
    /// `/mqtt`, as nats-server's `websocket` block
    pub websocket: Option<WebsocketConfig>,
    /// Keys and blocks in the file that are not supported
    pub ignored: Vec<String>,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        BrokerConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
            server_name: "tedge-broker".to_string(),
            max_payload: DEFAULT_MAX_PAYLOAD,
            max_pending: None,
            max_connections: None,
            jetstream: None,
            tls: None,
            auth: None,
            no_auth_user: None,
            mqtt: None,
            accounts: Vec::new(),
            system_account: None,
            operator: None,
            websocket: None,
            ignored: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JetStreamConfig {
    pub store_dir: Utf8PathBuf,
    /// `None` means `fsync` before acknowledging every publish
    pub sync_interval: Option<Duration>,
    /// A directory in RAM (tmpfs) for records that need not reach the disk
    /// before the next sync
    pub runtime_dir: Option<Utf8PathBuf>,
}

/// As a compromise between flash wear and what a power cut can lose:
/// nats-server syncs every 2 minutes, mosquitto every 30
pub(crate) const DEFAULT_SYNC_INTERVAL: Duration = Duration::from_secs(60);

impl Default for JetStreamConfig {
    fn default() -> Self {
        JetStreamConfig {
            store_dir: std::env::temp_dir()
                .join("tedge-broker")
                .try_into()
                .unwrap_or_else(|_| Utf8PathBuf::from("/tmp/tedge-broker")),
            sync_interval: Some(DEFAULT_SYNC_INTERVAL),
            runtime_dir: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TlsConfig {
    pub cert_file: Utf8PathBuf,
    pub key_file: Utf8PathBuf,
    /// CA certificates that client certificates must be signed by
    pub ca_file: Option<Utf8PathBuf>,
    /// Require a client certificate
    pub verify: bool,
    /// Require a client certificate and use it to pick the user
    pub verify_and_map: bool,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthConfig {
    pub users: Vec<UserConfig>,
    /// In plain text, or a bcrypt hash
    pub token: Option<String>,
    pub timeout: Duration,
    /// A mosquitto password file with more users
    pub password_file: Option<Utf8PathBuf>,
    /// For the users of the password file; those in `users` have them already
    pub default_permissions: Permissions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserConfig {
    /// The user name, or the public key of an NKEY user
    pub name: String,
    /// In plain text, or a bcrypt hash; `None` for users that authenticate
    /// with a client certificate or an NKEY
    pub password: Option<String>,
    /// Set for users that authenticate by signing a nonce with this key
    pub nkey: Option<String>,
    pub permissions: Permissions,
}

/// What a user may publish and subscribe to; everything by default
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Permissions {
    pub publish: Rules,
    pub subscribe: Rules,
    /// `allow_responses`: may publish to the reply subjects of the requests
    /// it receives
    pub responses: Option<ResponsePermission>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rules {
    /// Subjects allowed; `None` allows all that are not denied
    pub allow: Option<Vec<String>>,
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MqttConfig {
    pub listen: SocketAddr,
    pub tls: Option<TlsConfig>,
    /// MQTT's own credentials; the broker's `authorization` applies otherwise
    pub auth: Option<AuthConfig>,
    /// A second listener, as mosquitto's for `mqtt.external.*` in tedge.toml
    pub external: Option<ExternalMqttConfig>,
    /// An extra listener for clients on the device, as a mosquitto `listener`
    /// block in conf.d (`broker.mqtt.listener.*` in tedge.toml)
    pub local_listener: Option<ExternalMqttConfig>,
    /// MQTT clients over websockets on any path, as a mosquitto listener with
    /// `protocol websockets`
    pub websocket: Option<WebsocketConfig>,
    /// The longest keep alive a client may use, as mosquitto's
    /// `max_keepalive`: MQTT 5 clients are told to use it instead,
    /// MQTT 3.1.1 clients asking for more (or for none) are refused
    pub max_keepalive: Option<u16>,
    /// Messages queued for a session, online or offline, before new ones are
    /// dropped, as mosquitto's `max_queued_messages`
    pub max_queued_messages: Option<usize>,
    /// Bytes queued for a session before new messages for it are dropped
    /// (mosquitto's `max_queued_bytes`); `usize::MAX` means no limit, and `None`
    /// that it depends on the RAM ([crate::limits])
    pub max_queued_bytes: Option<usize>,
    /// Bytes queued for all sessions together, likewise
    pub max_total_queued_bytes: Option<usize>,
    /// A directory to write a record of each received message to, in the format
    /// of mosquitto's message logger plugin (`broker.mqtt.message_log.path`)
    pub message_log: Option<Utf8PathBuf>,
}

/// A websocket listener
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WebsocketConfig {
    pub listen: SocketAddr,
    /// TLS for the HTTP upgrade (wss://); a client certificate is required
    /// when `verify` is set
    pub tls: Option<TlsConfig>,
    /// Refuse a browser whose `Origin` is not the host it connected to
    pub same_origin: bool,
    /// Origins (`scheme://host[:port]`) that may connect; empty allows any
    pub allowed_origins: Vec<String>,
    /// Time allowed for the TLS handshake and the HTTP upgrade request
    pub handshake_timeout: Duration,
}

impl WebsocketConfig {
    /// A listener without TLS or origin checks
    pub fn plain(listen: SocketAddr) -> Self {
        WebsocketConfig {
            listen,
            tls: None,
            same_origin: false,
            allowed_origins: Vec::new(),
            handshake_timeout: DEFAULT_WEBSOCKET_HANDSHAKE_TIMEOUT,
        }
    }
}

/// An MQTT listener for clients outside the device, such as child devices:
/// clients with a certificate signed by `tls.ca_file` when it is set,
/// any client otherwise
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalMqttConfig {
    pub listen: SocketAddr,
    pub tls: Option<TlsConfig>,
    /// Users that clients must log in as; any client without
    pub auth: Option<AuthConfig>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ConfigError {
    #[error("Invalid value for {key} on line {line}: {value}")]
    InvalidValue {
        key: String,
        line: usize,
        value: String,
    },

    #[error("{key} must be a block")]
    NotABlock { key: String },

    #[error("{block} needs {key}")]
    Missing { block: String, key: String },

    #[error("{key} on line {line} is not supported: {reason}")]
    Unsupported {
        key: String,
        line: usize,
        reason: &'static str,
    },

    #[error("Unbalanced braces in configuration")]
    UnbalancedBraces,

    #[error(transparent)]
    Syntax(SyntaxError),
}

impl From<SyntaxError> for ConfigError {
    fn from(e: SyntaxError) -> Self {
        match e {
            SyntaxError::UnbalancedBraces => ConfigError::UnbalancedBraces,
            e => ConfigError::Syntax(e),
        }
    }
}

impl std::str::FromStr for BrokerConfig {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut config = BrokerConfig::default();
        let mut host: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut mqtt: Option<&[(String, Value)]> = None;
        let mut operator = Vec::new();
        let mut websocket: Option<&[(String, Value)]> = None;
        let entries = conf::parse(text)?;

        for (key, value) in &entries {
            match key.as_str() {
                "jetstream" => match value {
                    Value::Map(js, _) => config.read_jetstream(js)?,
                    _ => match scalar(key, value)? {
                        "enabled" | "true" | "on" => {
                            config.jetstream.get_or_insert_with(Default::default);
                        }
                        "disabled" | "false" | "off" => config.jetstream = None,
                        _ => return Err(invalid(key, value)),
                    },
                },
                "tls" => config.tls = Some(read_tls(key, value, &mut config.ignored)?),
                "authorization" => config.auth = Some(read_auth(key, value)?),
                "accounts" => {
                    config.accounts =
                        crate::auth::config::read_accounts(key, value, &mut config.ignored)?
                }
                "system_account" | "system" => {
                    config.system_account = Some(scalar(key, value)?.to_string())
                }
                "operator" | "operators" | "trusted_operators" | "root" | "roots"
                | "root_operator" | "root_operators" | "resolver" | "account_resolver"
                | "accounts_resolver" | "resolver_preload" => operator.push((key.as_str(), value)),
                "mqtt" => mqtt = Some(map(key, value)?),
                "websocket" | "ws" => websocket = Some(map(key, value)?),
                "no_auth_user" => config.no_auth_user = Some(scalar(key, value)?.to_string()),
                "listen" => {
                    let (h, p) = host_port(key, value)?;
                    host = Some(h);
                    port = Some(p);
                }
                "host" | "net" => host = Some(scalar(key, value)?.to_string()),
                "port" => port = Some(parse(key, value)?),
                "server_name" => config.server_name = scalar(key, value)?.to_string(),
                "max_payload" => config.max_payload = size(key, value)?,
                "max_pending" => config.max_pending = Some(size(key, value)?),
                "max_connections" | "max_conn" => config.max_connections = Some(size(key, value)?),
                _ => ignore("", key, value, &mut config.ignored)?,
            }
        }

        config.operator = crate::auth::config::read_operator(&operator)?;
        if config.operator.is_some() {
            let users = config.auth.as_ref().is_some_and(|a| !a.users.is_empty());
            if users || !config.accounts.is_empty() {
                return Err(ConfigError::InvalidValue {
                    key: "operator".into(),
                    line: 0,
                    value: "users and accounts come from JWTs in operator mode; remove the users of authorization and the accounts block".into(),
                });
            }
        }
        let host = host.unwrap_or_else(|| config.listen.ip().to_string());
        let port = port.unwrap_or(config.listen.port());
        config.listen = socket_addr("listen", &host, port)?;
        if let Some(entries) = mqtt {
            config.mqtt = Some(read_mqtt(entries, &host, &mut config.ignored)?);
        }
        if let Some(entries) = websocket {
            config.websocket = Some(read_websocket(
                "websocket",
                entries,
                &host,
                &mut config.ignored,
            )?);
        }
        Ok(config)
    }
}

impl BrokerConfig {
    fn read_jetstream(&mut self, entries: &[(String, Value)]) -> Result<(), ConfigError> {
        let js = self.jetstream.get_or_insert_with(Default::default);
        for (key, value) in entries {
            match key.as_str() {
                "store_dir" => js.store_dir = scalar(key, value)?.into(),
                "runtime_dir" => js.runtime_dir = Some(scalar(key, value)?.into()),
                "sync_interval" | "sync" => {
                    js.sync_interval = parse_sync_interval(scalar(key, value)?)
                        .ok_or_else(|| invalid(key, value))?
                }
                _ => ignore("jetstream.", key, value, &mut self.ignored)?,
            }
        }
        Ok(())
    }
}

fn read_mqtt(
    entries: &[(String, Value)],
    nats_host: &str,
    ignored: &mut Vec<String>,
) -> Result<MqttConfig, ConfigError> {
    let mut host = None;
    let mut port = DEFAULT_MQTT_PORT;
    let mut tls = None;
    let mut auth = None;
    let mut websocket = None;
    let mut max_keepalive = None;
    let mut max_queued_messages = None;
    let mut max_queued_bytes = None;
    let mut max_total_queued_bytes = None;
    for (key, value) in entries {
        match key.as_str() {
            "listen" => {
                let (h, p) = host_port(key, value)?;
                host = Some(h);
                port = p;
            }
            "host" => host = Some(scalar(key, value)?.to_string()),
            "port" => port = parse(key, value)?,
            "tls" => tls = Some(read_tls("mqtt.tls", value, ignored)?),
            "authorization" | "authentication" => {
                auth = Some(read_auth("mqtt.authorization", value)?)
            }
            "websocket" | "ws" => websocket = Some(map(key, value)?),
            "max_keepalive" => match parse(key, value)? {
                0 => return Err(invalid(key, value)),
                max => max_keepalive = Some(max),
            },
            "max_queued_messages" => match parse(key, value)? {
                0 => return Err(invalid(key, value)),
                max => max_queued_messages = Some(max),
            },
            // As mosquitto, 0 means no limit
            "max_queued_bytes" => max_queued_bytes = Some(or_no_limit(parse(key, value)?)),
            "max_total_queued_bytes" => {
                max_total_queued_bytes = Some(or_no_limit(parse(key, value)?))
            }
            _ => ignore("mqtt.", key, value, ignored)?,
        }
    }
    let host = host.unwrap_or_else(|| nats_host.to_string());
    let websocket = match websocket {
        Some(entries) => Some(read_websocket("mqtt.websocket", entries, &host, ignored)?),
        None => None,
    };
    Ok(MqttConfig {
        listen: socket_addr("mqtt.listen", &host, port)?,
        tls,
        auth,
        external: None,
        local_listener: None,
        websocket,
        max_keepalive,
        max_queued_messages,
        max_queued_bytes,
        max_total_queued_bytes,
        message_log: None,
    })
}

/// A number of bytes where 0 means no limit
pub(crate) fn or_no_limit(max: u64) -> usize {
    match max {
        0 => usize::MAX,
        max => usize::try_from(max).unwrap_or(usize::MAX),
    }
}

/// A `websocket` block, as nats-server reads it: a port is required, and so
/// is TLS unless `no_tls` is set
fn read_websocket(
    block: &str,
    entries: &[(String, Value)],
    default_host: &str,
    ignored: &mut Vec<String>,
) -> Result<WebsocketConfig, ConfigError> {
    let mut host = None;
    let mut port: Option<u16> = None;
    let mut no_tls = false;
    let mut ws = WebsocketConfig::plain(SocketAddr::from(([127, 0, 0, 1], 0)));
    for (key, value) in entries {
        match key.as_str() {
            "listen" => {
                let (h, p) = host_port(key, value)?;
                host = Some(h);
                port = Some(p);
            }
            "host" | "net" => host = Some(scalar(key, value)?.to_string()),
            "port" => port = Some(parse(key, value)?),
            "tls" => {
                let tls = read_tls(&format!("{block}.tls"), value, ignored)?;
                if tls.verify_and_map {
                    return Err(ConfigError::Unsupported {
                        key: format!("{block}.tls.verify_and_map"),
                        line: value.line(),
                        reason: "use verify, and users with passwords or tokens",
                    });
                }
                ws.tls = Some(tls);
            }
            "no_tls" => no_tls = parse(key, value)?,
            "same_origin" => ws.same_origin = parse(key, value)?,
            "allowed_origins" => {
                ws.allowed_origins = subjects(key, value)?;
                for origin in &ws.allowed_origins {
                    if crate::websocket::Origin::parse(origin).is_none() {
                        return Err(ConfigError::InvalidValue {
                            key: format!("{block}.allowed_origins"),
                            line: value.line(),
                            value: origin.clone(),
                        });
                    }
                }
            }
            "handshake_timeout" => ws.handshake_timeout = seconds(key, value)?,
            // Websocket clients would get other credentials than the
            // configuration asks for: refuse rather than ignore them.
            "authorization" | "authentication" | "no_auth_user" => {
                return Err(ConfigError::Unsupported {
                    key: format!("{block}.{key}"),
                    line: value.line(),
                    reason: "websocket clients use the credentials of the listener's protocol",
                })
            }
            // Compression is negotiated per connection; refusing it is allowed.
            _ => ignore(&format!("{block}."), key, value, ignored)?,
        }
    }
    let port = port.ok_or_else(|| ConfigError::Missing {
        block: block.to_string(),
        key: "port".to_string(),
    })?;
    if ws.tls.is_none() && !no_tls {
        return Err(ConfigError::Missing {
            block: block.to_string(),
            key: "a tls block, or no_tls: true".to_string(),
        });
    }
    let host = host.unwrap_or_else(|| default_host.to_string());
    ws.listen = socket_addr(&format!("{block}.listen"), &host, port)?;
    Ok(ws)
}

fn read_tls(
    block: &str,
    value: &Value,
    ignored: &mut Vec<String>,
) -> Result<TlsConfig, ConfigError> {
    let mut cert_file = None;
    let mut key_file = None;
    let mut tls = TlsConfig {
        cert_file: Utf8PathBuf::new(),
        key_file: Utf8PathBuf::new(),
        ca_file: None,
        verify: false,
        verify_and_map: false,
        timeout: DEFAULT_TLS_TIMEOUT,
    };
    for (key, value) in map(block, value)? {
        match key.as_str() {
            "cert_file" => cert_file = Some(scalar(key, value)?.into()),
            "key_file" => key_file = Some(scalar(key, value)?.into()),
            "ca_file" => tls.ca_file = Some(scalar(key, value)?.into()),
            "verify" => tls.verify = parse(key, value)?,
            "verify_and_map" => tls.verify_and_map = parse(key, value)?,
            "timeout" => tls.timeout = seconds(key, value)?,
            "handshake_first" | "first" | "immediate" | "connection_rate_limit" => {
                ignored.push(format!("{block}.{key}"))
            }
            _ => return Err(restriction(block, key, value)),
        }
    }
    let missing = |key: &str| ConfigError::Missing {
        block: block.to_string(),
        key: key.to_string(),
    };
    tls.cert_file = cert_file.ok_or_else(|| missing("cert_file"))?;
    tls.key_file = key_file.ok_or_else(|| missing("key_file"))?;
    if (tls.verify || tls.verify_and_map) && tls.ca_file.is_none() {
        return Err(missing("ca_file to verify client certificates"));
    }
    Ok(tls)
}

fn read_auth(block: &str, value: &Value) -> Result<AuthConfig, ConfigError> {
    let mut auth = AuthConfig {
        users: Vec::new(),
        token: None,
        timeout: DEFAULT_AUTH_TIMEOUT,
        password_file: None,
        default_permissions: Permissions::default(),
    };
    let mut single = UserConfig {
        name: String::new(),
        password: None,
        nkey: None,
        permissions: Permissions::default(),
    };
    for (key, value) in map(block, value)? {
        match key.as_str() {
            "user" | "username" => single.name = scalar(key, value)?.to_string(),
            "password" | "pass" => single.password = Some(scalar(key, value)?.to_string()),
            "token" => auth.token = Some(scalar(key, value)?.to_string()),
            "timeout" => auth.timeout = seconds(key, value)?,
            "password_file" => auth.password_file = Some(scalar(key, value)?.into()),
            "permissions" | "default_permissions" | "default_permission" => {
                auth.default_permissions = read_permissions(key, value)?
            }
            "users" | "nkeys" => auth.users.extend(read_users(key, value)?),
            _ => return Err(restriction(block, key, value)),
        }
    }
    if !single.name.is_empty() {
        auth.users.insert(0, single);
    }
    apply_default_permissions(&mut auth.users, &auth.default_permissions);
    Ok(auth)
}

/// Gives `permissions` to the users without permissions of their own
pub(crate) fn apply_default_permissions(users: &mut [UserConfig], permissions: &Permissions) {
    for user in users {
        if user.permissions == Permissions::default() {
            user.permissions = permissions.clone();
        }
    }
}

/// Keys that restrict who may connect or what they may do, or that protect
/// what is stored, in blocks where the broker does not read them. Without them
/// it would do less than its configuration says
const RESTRICTIONS: &[&str] = &[
    "allow_anonymous",
    "auth_callout",
    "auth_hook",
    "authentication",
    "authorization",
    "cipher",
    "default_permission",
    "default_permissions",
    "ek",
    "encryption_key",
    "key",
    "nkeys",
    "no_auth_user",
    "ocsp_peer",
    "pass",
    "password",
    "password_file",
    "permissions",
    "proxy_required",
    "resolver_pinned_accounts",
    "token",
    "tpm",
    "trusted",
    "trusted_keys",
    "user",
    "username",
    "users",
];

/// Notes a key that is not read, to warn about it; `block` ends with a dot.
/// One of the [RESTRICTIONS] is an error.
fn ignore(
    block: &str,
    key: &str,
    value: &Value,
    ignored: &mut Vec<String>,
) -> Result<(), ConfigError> {
    if RESTRICTIONS.contains(&key) {
        return Err(restriction(block.trim_end_matches('.'), key, value));
    }
    ignored.push(format!("{block}{key}"));
    Ok(())
}

/// The error for a key that is not read, and that must not be ignored
pub(crate) fn restriction(block: &str, key: &str, value: &Value) -> ConfigError {
    ConfigError::Unsupported {
        key: match block {
            "" => key.to_string(),
            _ => format!("{block}.{key}"),
        },
        line: value.line(),
        reason: "ignoring it could give clients more access than intended, so remove it",
    }
}

/// A list of users, as in `authorization` and `accounts`
pub(crate) fn read_users(key: &str, value: &Value) -> Result<Vec<UserConfig>, ConfigError> {
    let Value::List(users, _) = value else {
        return Err(invalid(key, value));
    };
    users.iter().map(read_user).collect()
}

fn read_user(value: &Value) -> Result<UserConfig, ConfigError> {
    let mut user = UserConfig {
        name: String::new(),
        password: None,
        nkey: None,
        permissions: Permissions::default(),
    };
    for (key, value) in map("users", value)? {
        match key.as_str() {
            "user" | "username" => user.name = scalar(key, value)?.to_string(),
            "password" | "pass" => user.password = Some(scalar(key, value)?.to_string()),
            "nkey" => user.nkey = Some(scalar(key, value)?.to_string()),
            "permissions" | "permission" => user.permissions = read_permissions(key, value)?,
            _ => return Err(restriction("users", key, value)),
        }
    }
    if let Some(nkey) = &user.nkey {
        if !user.name.is_empty() || user.password.is_some() {
            return Err(ConfigError::InvalidValue {
                key: "nkey".into(),
                line: 0,
                value: format!("{nkey} (an NKEY user has no user name or password)"),
            });
        }
        user.name = nkey.clone();
    }
    if user.name.is_empty() {
        return Err(ConfigError::Missing {
            block: "authorization.users".into(),
            key: "user".into(),
        });
    }
    Ok(user)
}

pub(crate) fn read_permissions(key: &str, value: &Value) -> Result<Permissions, ConfigError> {
    let mut permissions = Permissions::default();
    for (key, value) in map(key, value)? {
        match key.as_str() {
            "publish" | "pub" => permissions.publish = read_rules(key, value)?,
            "subscribe" | "sub" => permissions.subscribe = read_rules(key, value)?,
            "allow_responses" | "allow_response" => {
                permissions.responses = crate::auth::config::read_responses(key, value)?
            }
            _ => return Err(restriction("permissions", key, value)),
        }
    }
    // As nats-server: with allow_responses, a user without publish
    // permissions may publish responses only
    if permissions.responses.is_some() && permissions.publish.allow.is_none() {
        permissions.publish.allow = Some(Vec::new());
    }
    Ok(permissions)
}

/// `"subject"`, `["a", "b"]`, or `{allow: ..., deny: ...}`
fn read_rules(key: &str, value: &Value) -> Result<Rules, ConfigError> {
    match value {
        Value::Map(entries, _) => {
            let mut rules = Rules::default();
            for (key, value) in entries {
                match key.as_str() {
                    "allow" => rules.allow = Some(permission_subjects(key, value)?),
                    "deny" => rules.deny = permission_subjects(key, value)?,
                    _ => return Err(invalid(key, value)),
                }
            }
            Ok(rules)
        }
        _ => Ok(Rules {
            allow: Some(permission_subjects(key, value)?),
            deny: Vec::new(),
        }),
    }
}

/// The subjects of a permission. Those of nats-server for a queue group only
/// (`"foo workers"`) are not supported: they would never match, so that a
/// denied one would be allowed.
fn permission_subjects(key: &str, value: &Value) -> Result<Vec<String>, ConfigError> {
    let subjects = subjects(key, value)?;
    let invalid = |s: &&String| !crate::protocol::is_valid_subscribe_subject(s.as_bytes());
    match subjects.iter().find(invalid) {
        Some(subject) => Err(ConfigError::InvalidValue {
            key: key.to_string(),
            line: value.line(),
            value: format!("{subject:?} (not a subject; queue groups are not supported here)"),
        }),
        None => Ok(subjects),
    }
}

pub(crate) fn subjects(key: &str, value: &Value) -> Result<Vec<String>, ConfigError> {
    match value {
        Value::Scalar(s, _) => Ok(vec![s.clone()]),
        Value::List(items, _) => items
            .iter()
            .map(|i| scalar(key, i).map(str::to_string))
            .collect(),
        Value::Map(_, _) => Err(invalid(key, value)),
    }
}

pub(crate) fn map<'a>(key: &str, value: &'a Value) -> Result<&'a [(String, Value)], ConfigError> {
    match value {
        Value::Map(entries, _) => Ok(entries),
        _ => Err(ConfigError::NotABlock {
            key: key.to_string(),
        }),
    }
}

pub(crate) fn scalar<'a>(key: &str, value: &'a Value) -> Result<&'a str, ConfigError> {
    match value {
        Value::Scalar(s, _) => Ok(s),
        _ => Err(invalid(key, value)),
    }
}

pub(crate) fn parse<T: std::str::FromStr>(key: &str, value: &Value) -> Result<T, ConfigError> {
    scalar(key, value)?.parse().map_err(|_| invalid(key, value))
}

/// A number above 0, which can have a unit as for nats-server (`64K`, `16MB`)
fn size(key: &str, value: &Value) -> Result<usize, ConfigError> {
    let text = scalar(key, value)?;
    let digits = text.find(|c: char| !c.is_ascii_digit());
    let (number, unit) = text.split_at(digits.unwrap_or(text.len()));
    let unit = match unit.trim().to_ascii_lowercase().as_str() {
        "" => Some(1),
        "k" => Some(1000),
        "m" => Some(1000 * 1000),
        "g" => Some(1000 * 1000 * 1000),
        "kb" | "ki" | "kib" => Some(1024),
        "mb" | "mi" | "mib" => Some(1024 * 1024),
        "gb" | "gi" | "gib" => Some(1024 * 1024 * 1024),
        _ => None,
    };
    number
        .parse::<usize>()
        .ok()
        .zip(unit)
        .and_then(|(n, unit)| n.checked_mul(unit))
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid(key, value))
}

/// A number of seconds (`2`, `0.5`) or a duration (`500ms`, `2s`)
pub(crate) fn seconds(key: &str, value: &Value) -> Result<Duration, ConfigError> {
    let text = scalar(key, value)?;
    if let Ok(n) = text.parse::<f64>() {
        // Refuses what is negative, not a number, or too large for a duration
        if let Ok(d) = Duration::try_from_secs_f64(n) {
            return Ok(d);
        }
    }
    parse_sync_interval(text)
        .flatten()
        .ok_or_else(|| invalid(key, value))
}

fn host_port(key: &str, value: &Value) -> Result<(String, u16), ConfigError> {
    let (h, p) = scalar(key, value)?
        .rsplit_once(':')
        .ok_or_else(|| invalid(key, value))?;
    Ok((h.to_string(), p.parse().map_err(|_| invalid(key, value))?))
}

pub(crate) fn invalid(key: &str, value: &Value) -> ConfigError {
    ConfigError::InvalidValue {
        key: key.to_string(),
        line: value.line(),
        value: match value {
            Value::Scalar(s, _) => s.clone(),
            Value::Map(_, _) => "{...}".to_string(),
            Value::List(_, _) => "[...]".to_string(),
        },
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

/// `always`, or a duration such as `500ms`, `2s` or `2m`; not zero, as the
/// interval drives timers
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
        "m" => Duration::from_secs(n.checked_mul(60)?),
        "h" => Duration::from_secs(n.checked_mul(3600)?),
        _ => return None,
    };
    (!d.is_zero()).then_some(Some(d))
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
                runtime_dir: None,
            })
        );
        assert_eq!(
            config.mqtt.map(|m| m.listen),
            Some("127.0.0.1:11883".parse().unwrap())
        );
        assert_eq!(
            config.ignored,
            vec!["jetstream.max_file_store", "leafnodes", "mqtt.ack_wait"]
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
                runtime_dir: None,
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
            Some(Some(DEFAULT_SYNC_INTERVAL))
        );
    }

    #[test]
    fn refuses_durations_that_are_zero_or_out_of_range() {
        // A zero sync interval made the MQTT autosave timer panic on start.
        for bad in ["0s", "0ms", "99999999999999999999h", "307445734561825861h"] {
            assert_eq!(parse_sync_interval(bad), None, "{bad}");
        }
        for bad in ["1e30", "-1", "NaN", "inf"] {
            let text = format!("tls {{ cert_file: a, key_file: b, timeout: {bad} }}");
            assert!(
                matches!(
                    text.parse::<BrokerConfig>(),
                    Err(ConfigError::InvalidValue { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn reads_sizes_with_units() {
        let config: BrokerConfig = "max_payload: 64K\nmax_pending: 32MB\nmax_connections: 100"
            .parse()
            .unwrap();
        assert_eq!(config.max_payload, 64_000);
        assert_eq!(config.max_pending, Some(32 * 1024 * 1024));
        assert_eq!(config.max_connections, Some(100));
        for bad in ["0", "-1", "K", "1X", "99999999999G"] {
            let text = format!("max_pending: {bad}");
            assert!(text.parse::<BrokerConfig>().is_err(), "{bad}");
        }
    }

    #[test]
    fn reads_max_queued_messages() {
        let config: BrokerConfig = "mqtt { listen: 127.0.0.1:1883, max_queued_messages: 500 }"
            .parse()
            .unwrap();
        assert_eq!(config.mqtt.unwrap().max_queued_messages, Some(500));
        assert!("mqtt { max_queued_messages: 0 }"
            .parse::<BrokerConfig>()
            .is_err());
    }

    #[test]
    fn reads_max_queued_bytes() {
        let read = |limits: &str| {
            let config: BrokerConfig = format!("mqtt {{ listen: 127.0.0.1:1883\n{limits} }}")
                .parse()
                .unwrap();
            let mqtt = config.mqtt.unwrap();
            (mqtt.max_queued_bytes, mqtt.max_total_queued_bytes)
        };
        assert_eq!(read(""), (None, None));
        assert_eq!(read("max_queued_bytes: 5000"), (Some(5000), None));
        assert_eq!(read("max_queued_bytes: 0"), (Some(usize::MAX), None));
        assert_eq!(read("max_total_queued_bytes: 5000"), (None, Some(5000)));
        assert_eq!(read("max_total_queued_bytes: 0"), (None, Some(usize::MAX)));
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
        assert_eq!(
            config.mqtt.map(|m| m.listen),
            Some("0.0.0.0:1883".parse().unwrap())
        );
        let config: BrokerConfig = "mqtt { port: 1884 }".parse().unwrap();
        assert_eq!(
            config.mqtt.map(|m| m.listen),
            Some("127.0.0.1:1884".parse().unwrap())
        );
        let config: BrokerConfig = "port: 4222".parse().unwrap();
        assert_eq!(config.mqtt, None);
    }

    #[test]
    fn reads_tls_users_tokens_and_permissions() {
        let text = r#"
            tls {
              cert_file: "/etc/tedge/server.pem"
              key_file: "/etc/tedge/server.key"
              ca_file: "/etc/tedge/ca.pem"
              verify_and_map: true
              timeout: 0.5
            }
            authorization {
              token: "t0ken"
              timeout: 3
              users = [
                {user: device, password: d, permissions: {
                  publish: {allow: ["te.>"], deny: "te.secret.>"}
                  subscribe: ["te", "te.>"]
                }}
                {user: "CN=mapper"}
              ]
            }
            no_auth_user: device
            mqtt {
              port: 8883
              tls { cert_file: /a.pem, key_file: /a.key }
            }
        "#;
        let config: BrokerConfig = text.parse().unwrap();
        assert_eq!(
            config.tls,
            Some(TlsConfig {
                cert_file: "/etc/tedge/server.pem".into(),
                key_file: "/etc/tedge/server.key".into(),
                ca_file: Some("/etc/tedge/ca.pem".into()),
                verify: false,
                verify_and_map: true,
                timeout: Duration::from_millis(500),
            })
        );
        assert_eq!(
            config.auth,
            Some(AuthConfig {
                users: vec![
                    UserConfig {
                        name: "device".into(),
                        password: Some("d".into()),
                        nkey: None,
                        permissions: Permissions {
                            publish: Rules {
                                allow: Some(vec!["te.>".into()]),
                                deny: vec!["te.secret.>".into()],
                            },
                            subscribe: Rules {
                                allow: Some(vec!["te".into(), "te.>".into()]),
                                deny: vec![],
                            },
                            responses: None,
                        },
                    },
                    UserConfig {
                        name: "CN=mapper".into(),
                        password: None,
                        nkey: None,
                        permissions: Permissions::default(),
                    },
                ],
                token: Some("t0ken".into()),
                timeout: Duration::from_secs(3),
                password_file: None,
                default_permissions: Permissions::default(),
            })
        );
        assert_eq!(config.no_auth_user.as_deref(), Some("device"));
        let mqtt = config.mqtt.unwrap();
        assert_eq!(mqtt.listen, "127.0.0.1:8883".parse().unwrap());
        assert_eq!(mqtt.tls.map(|t| t.cert_file), Some("/a.pem".into()));
        assert!(config.ignored.is_empty(), "{:?}", config.ignored);
    }

    #[test]
    fn client_verification_needs_a_ca() {
        let err = "tls { cert_file: a, key_file: b, verify: true }"
            .parse::<BrokerConfig>()
            .unwrap_err();
        assert!(matches!(err, ConfigError::Missing { .. }), "{err}");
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
    fn reads_websocket_blocks_as_nats_server() {
        let text = r#"
            listen: 0.0.0.0:4222
            websocket {
              port: 8080
              tls { cert_file: /a.pem, key_file: /a.key, ca_file: /ca.pem, verify: true }
              same_origin: true
              allowed_origins: ["http://a.example", "https://b.example:8443"]
              handshake_timeout: "5s"
              compression: true
              jwt_cookie: jwt
            }
            mqtt {
              port: 1883
              websocket { listen: 127.0.0.1:8081, no_tls: true }
            }
        "#;
        let config: BrokerConfig = text.parse().unwrap();
        let ws = config.websocket.unwrap();
        assert_eq!(ws.listen, "0.0.0.0:8080".parse().unwrap());
        let tls = ws.tls.unwrap();
        assert!(tls.verify);
        assert_eq!(tls.ca_file, Some("/ca.pem".into()));
        assert!(ws.same_origin);
        assert_eq!(
            ws.allowed_origins,
            vec!["http://a.example", "https://b.example:8443"]
        );
        assert_eq!(ws.handshake_timeout, Duration::from_secs(5));
        assert_eq!(
            config.mqtt.unwrap().websocket,
            Some(WebsocketConfig::plain("127.0.0.1:8081".parse().unwrap()))
        );
        // Compression is refused, and cookies are not read
        assert_eq!(
            config.ignored,
            vec!["websocket.compression", "websocket.jwt_cookie"]
        );
    }

    #[test]
    fn a_websocket_listener_needs_a_port_and_tls_or_no_tls() {
        for (text, missing) in [
            ("websocket { no_tls: true }", "port"),
            ("websocket { port: 8080 }", "a tls block, or no_tls: true"),
            (
                "mqtt { websocket { port: 8080 } }",
                "a tls block, or no_tls: true",
            ),
        ] {
            let err = text.parse::<BrokerConfig>().unwrap_err();
            assert!(
                matches!(&err, ConfigError::Missing { key, .. } if key == missing),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn refuses_websocket_settings_that_would_weaken_authentication() {
        for text in [
            "websocket { port: 8080, no_tls: true, authorization { token: t } }",
            "websocket { port: 8080, no_tls: true, no_auth_user: device }",
            "websocket { port: 8080, tls { cert_file: a, key_file: b, ca_file: c, verify_and_map: true } }",
        ] {
            let err = text.parse::<BrokerConfig>().unwrap_err();
            assert!(
                matches!(err, ConfigError::Unsupported { .. }),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn refuses_an_allowed_origin_that_is_not_an_origin() {
        let err = "websocket { port: 8080, no_tls: true, allowed_origins: [example.com] }"
            .parse::<BrokerConfig>()
            .unwrap_err();
        assert!(
            matches!(&err, ConfigError::InvalidValue { value, .. } if value == "example.com"),
            "{err}"
        );
    }

    #[test]
    fn refuses_settings_whose_absence_would_leave_the_broker_open() {
        for (text, unsupported, at) in [
            ("port: 4222\nauth_callout { issuer: A }", "auth_callout", 2),
            ("password_file: /etc/passwd", "password_file", 1),
            ("mqtt { allow_anonymous: false }", "mqtt.allow_anonymous", 1),
            ("mqtt { no_auth_user: x }", "mqtt.no_auth_user", 1),
            ("jetstream {\n key: s3cret }", "jetstream.key", 2),
            ("trusted_keys: [OABC]", "trusted_keys", 1),
            (
                "authorization {\n auth_callout { issuer: A } }",
                "authorization.auth_callout",
                2,
            ),
            // A typing mistake
            ("authorization {\n user: a\n pasword: b }", "authorization.pasword", 3),
            (
                "authorization { users: [\n {user: a, allowed_connection_types: [MQTT]}] }",
                "users.allowed_connection_types",
                2,
            ),
            (
                "tls { cert_file: a, key_file: b\n pinned_certs: [\"ab\"] }",
                "tls.pinned_certs",
                2,
            ),
            (
                "mqtt { tls { cert_file: a, key_file: b, verify_cert_and_check_known_urls: true } }",
                "mqtt.tls.verify_cert_and_check_known_urls",
                1,
            ),
            (
                "accounts { A { exports: [\n{service: a, account_token_position: 2}] } }",
                "exports.account_token_position",
                2,
            ),
        ] {
            match text.parse::<BrokerConfig>() {
                Err(ConfigError::Unsupported { key, line, .. }) => {
                    assert_eq!((key.as_str(), line), (unsupported, at), "{text}")
                }
                other => panic!("{text}: {other:?}"),
            }
        }
        let harmless = "http_port: 8222\ntls { cert_file: a, key_file: b, handshake_first: true }";
        let config: BrokerConfig = harmless.parse().unwrap();
        assert_eq!(config.ignored, vec!["http_port", "tls.handshake_first"]);
    }

    #[test]
    fn keys_are_read_whatever_their_case() {
        let text = r#"
            listen: 0.0.0.0:5000
            max_payload: 1K
            jetstream { store_dir: "/Data", sync_interval: always }
            tls { cert_file: "/A.pem", key_file: b, ca_file: c, verify: true }
            authorization {
              timeout: 3
              users: [{user: Alice, password: PW, permissions: {
                publish: {allow: "A.>", deny: "A.b"}, subscribe: "C", allow_responses: {max: 3}}}]
              default_permissions: {publish: "D"}
            }
            accounts {
              Acme {
                users: [{nkey: UABC}]
                exports: [{service: "Svc", accounts: [Other], response_type: stream}]
                jetstream: enabled
              }
              accounts { imports: [{service: {account: Acme, subject: "Svc"}, to: "Local"}] }
              Users {}
            }
            system_account: Acme
            mqtt {
              port: 5001
              tls { cert_file: a, key_file: b }
              authorization { token: T }
              websocket { port: 5002, no_tls: true, same_origin: true }
            }
            websocket { port: 5003, tls { cert_file: a, key_file: b }, same_origin: true }
            leafnodes { remotes: [] }
        "#;
        let config: BrokerConfig = text.parse().unwrap();
        // Upper case for the first letter of each key, and for all of it
        let keys = [
            "listen",
            "max_payload",
            "jetstream",
            "store_dir",
            "sync_interval",
            "tls",
            "cert_file",
            "key_file",
            "ca_file",
            "verify",
            "authorization",
            "timeout",
            "users",
            "user",
            "password",
            "permissions",
            "publish",
            "allow",
            "deny",
            "subscribe",
            "allow_responses",
            "max",
            "default_permissions",
            "nkey",
            "exports",
            "service",
            "response_type",
            "imports",
            "account",
            "subject",
            "to",
            "system_account",
            "mqtt",
            "port",
            "token",
            "websocket",
            "no_tls",
            "same_origin",
            "leafnodes",
            "remotes",
        ];
        for all in [false, true] {
            let mut other = text.to_string();
            for key in keys {
                let upper = key.to_ascii_uppercase();
                let written = if all {
                    upper
                } else {
                    format!("{}{}", &upper[..1], &key[1..])
                };
                for before in [" ", "{"] {
                    for after in [":", " {"] {
                        other = other.replace(
                            &format!("{before}{key}{after}"),
                            &format!("{before}{written}{after}"),
                        );
                    }
                }
            }
            // Not the account of that name
            let accounts = if all { "ACCOUNTS {\n" } else { "Accounts {\n" };
            other = other.replace("accounts {\n", accounts);
            assert_ne!(other, text);
            assert_eq!(other.parse::<BrokerConfig>().unwrap(), config, "{other}");
        }
        let names: Vec<_> = config.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Acme", "accounts", "Users"]);
        assert_eq!(config.auth.unwrap().users[0].name, "Alice");
    }

    #[test]
    fn refuses_restrictions_whatever_their_case() {
        for text in [
            "Auth_Callout { issuer: A }",
            "mqtt { Allow_Anonymous: false }",
            "JetStream { Key: s3cret }",
            "Authorization { users: [{user: a, Allowed_Connection_Types: [MQTT]}] }",
        ] {
            let result = text.parse::<BrokerConfig>();
            assert!(
                matches!(result, Err(ConfigError::Unsupported { .. })),
                "{text}: {result:?}"
            );
        }
        assert!("Include other.conf".parse::<BrokerConfig>().is_err());
    }

    #[test]
    fn operator_mode_is_read_whatever_the_case_of_its_keys() {
        let config: BrokerConfig =
            "Operator: eyJ.x.y\nResolver: MEMORY\nResolver_Preload { ACME: eyJ.a.b }"
                .parse()
                .unwrap();
        assert_eq!(
            config.operator,
            Some(OperatorConfig {
                operators: vec!["eyJ.x.y".into()],
                resolver: crate::auth::jwt::Resolver::Memory(vec![(
                    "ACME".into(),
                    "eyJ.a.b".into()
                )]),
            })
        );
    }

    #[test]
    fn default_permissions_apply_to_users_without_their_own() {
        let config: BrokerConfig = r#"
            authorization {
              default_permissions: { publish: "a.>" }
              users: [{user: a}, {user: b, permissions: {publish: "b.>"}}]
            }
            accounts { A {
              default_permissions: { subscribe: "c" }
              users: [{user: c}]
            } }
        "#
        .parse()
        .unwrap();
        let auth = config.auth.unwrap();
        let publish = |allow: &str| Rules {
            allow: Some(vec![allow.to_string()]),
            deny: vec![],
        };
        assert_eq!(auth.users[0].permissions.publish, publish("a.>"));
        assert_eq!(auth.users[1].permissions.publish, publish("b.>"));
        assert_eq!(auth.default_permissions.publish, publish("a.>"));
        let user = &config.accounts[0].users[0];
        assert_eq!(user.permissions.subscribe, publish("c"));
    }

    #[test]
    fn refuses_permissions_for_a_queue_group() {
        let err =
            "authorization { users: [{user: a, permissions: {\n subscribe: {deny: \"foo q\"}}}] }"
                .parse::<BrokerConfig>()
                .unwrap_err();
        assert!(
            matches!(&err, ConfigError::InvalidValue { key, line: 2, value } if key == "deny" && value.contains("foo q")),
            "{err}"
        );
    }

    #[test]
    fn rejects_an_unclosed_block() {
        let err = "jetstream {\n store_dir: x\n"
            .parse::<BrokerConfig>()
            .unwrap_err();
        assert_eq!(err, ConfigError::UnbalancedBraces);
    }
}
