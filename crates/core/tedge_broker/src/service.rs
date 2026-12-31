//! tedge-broker as a thin-edge.io service: the command line, tedge.toml, the
//! system user, signals and the health status

#[cfg(unix)]
use crate::privileges;
use crate::*;
use camino::Utf8Path;
use tedge_config::cli::CommonArgs;
use tedge_config::log_init_reloadable_for_services;
use tedge_config::LogLevelReloadHandle;
use tedge_config::TEdgeConfig;

#[derive(Debug, clap::Parser)]
#[clap(
    name = "tedge-broker",
    version = clap::crate_version!(),
    about = "MQTT and NATS message broker for thin-edge.io, in place of mosquitto"
)]
pub struct BrokerOpt {
    /// nats-server style configuration file, such as /etc/tedge/tedge-broker.conf,
    /// used instead of the broker settings of tedge.toml (default: broker.config_file
    /// if set, otherwise tedge.toml)
    #[clap(short = 'c', long = "config")]
    pub config: Option<Utf8PathBuf>,

    /// Address (or port, on 127.0.0.1) for NATS clients, over broker.nats.bind.* or the
    /// configuration file
    #[clap(long, visible_alias = "nats", value_name = "ADDR", value_parser = parse_listen)]
    pub listen: Option<SocketAddr>,

    /// Address (or port, on 127.0.0.1) for MQTT clients, over mqtt.bind.* or the
    /// configuration file
    #[clap(long, value_name = "ADDR", value_parser = parse_listen)]
    pub mqtt: Option<SocketAddr>,

    /// Directory for the streams, MQTT sessions and retained messages, over
    /// broker.state.path or the configuration file's jetstream store_dir
    #[clap(long, value_name = "DIR")]
    pub state_dir: Option<Utf8PathBuf>,

    #[command(flatten)]
    pub common: CommonArgs,
}

/// Settings given on the command line, over those of tedge.toml or the
/// configuration file: to run a second broker next to the device's, for example
#[derive(Debug, Default, Clone)]
pub struct Overrides {
    pub nats: Option<SocketAddr>,
    pub mqtt: Option<SocketAddr>,
    pub state_dir: Option<Utf8PathBuf>,
}

impl Overrides {
    fn is_empty(&self) -> bool {
        self.nats.is_none() && self.mqtt.is_none() && self.state_dir.is_none()
    }

    fn apply(&self, config: &mut Config) -> anyhow::Result<()> {
        if let Some(nats) = self.nats {
            config.0.listen = nats;
        }
        if let Some(mqtt) = self.mqtt {
            match config.0.mqtt.as_mut() {
                Some(m) => m.listen = mqtt,
                None => anyhow::bail!(
                    "--mqtt: the configuration file has no mqtt block, so MQTT is off"
                ),
            }
        }
        if let Some(dir) = &self.state_dir {
            match config.0.jetstream.as_mut() {
                Some(js) => js.store_dir = dir.clone(),
                None => anyhow::bail!(
                    "--state-dir: the configuration file has no jetstream block, so nothing is stored"
                ),
            }
        }
        Ok(())
    }
}

/// An address to listen on, or a port on 127.0.0.1
fn parse_listen(value: &str) -> Result<SocketAddr, String> {
    if let Ok(port) = value.parse::<u16>() {
        return Ok(SocketAddr::from(([127, 0, 0, 1], port)));
    }
    value
        .parse()
        .map_err(|_| format!("{value:?} is neither an address such as 127.0.0.1:1883 nor a port"))
}

/// The exit status when a port the broker needs is in use: systemd does not
/// restart the service on it (`RestartPreventExitStatus=255`), since a restart
/// cannot free the port
pub const EXIT_PORT_IN_USE: i32 = 255;

pub async fn run(opt: BrokerOpt) -> anyhow::Result<()> {
    // Before opening anything, so that the files it creates are the user's
    #[cfg(unix)]
    let switched = privileges::switch_to_system_user(
        &opt.common.config_dir,
        &default_runtime_dir(STANDALONE_RUNTIME_DIR),
        state_dir(&opt).await.as_deref(),
    )?;
    let log_reload = log_init_reloadable_for_services(
        &["tedge-broker"],
        &opt.common.log_args,
        &opt.common.config_dir,
    )?;
    #[cfg(unix)]
    if let Some((to, not_given)) = switched {
        tracing::info!(
            "Running as the user {} and group {} of system.toml",
            to.user,
            to.group
        );
        for (dir, err) in not_given {
            warn!(
                "Cannot give {dir} to the user {}, so messages stored there may be missing: {err}",
                to.user
            );
        }
    }

    let overrides = Overrides {
        nats: opt.listen,
        mqtt: opt.mqtt,
        state_dir: opt.state_dir.clone(),
    };
    let broker = match &opt.config {
        Some(path) => {
            let mut config = Config::from_file(path).await?;
            overrides.apply(&mut config)?;
            start(config)
                .await
                .map_err(|err| port_in_use_hint(err, &overrides))
        }
        // Without a configuration file, the broker is configured by tedge.toml, as in `tedge run all`
        None => {
            let tedge_config = TEdgeConfig::load(&opt.common.config_dir).await?;
            start_as(STANDALONE_RUNTIME_DIR, &tedge_config, &overrides).await
        }
    }
    .map_err(exit_if_port_in_use)?;
    // Started: from now on, only the code the broker runs is mapped again
    if let Ok(Some((before, after))) =
        tokio::task::spawn_blocking(pages::release_startup_pages).await
    {
        tracing::debug!(
            "Released the pages of the binary that starting used: {before} KiB mapped, {after} KiB now"
        );
    }
    tokio::select! {
        _ = TerminationSignals::listen()?.wait(log_reload) => broker.stop().await,
        err = broker.failed() => {
            // Saves what it still can
            let _ = broker.stop().await;
            Err(err)
        }
    }
}

/// Where the broker started with these options stores its state, unless its
/// configuration cannot be read: that is reported when the broker is started
#[cfg(unix)]
async fn state_dir(opt: &BrokerOpt) -> Option<Utf8PathBuf> {
    if opt.state_dir.is_some() {
        return opt.state_dir.clone();
    }
    let file = match &opt.config {
        Some(file) => file.clone(),
        None => {
            let config = TEdgeConfig::load(&opt.common.config_dir).await.ok()?;
            match config.broker.config_file.or_none() {
                Some(file) => file.clone().into(),
                None => return Some(config.broker.state.path.clone().into()),
            }
        }
    };
    let config = Config::from_file(&file).await.ok()?;
    Some(config.0.jetstream?.store_dir)
}

/// Names the runtime directory of tedge-broker.service, and of the broker inside
/// `tedge run all` (tedge.service). They differ, as systemd gives the runtime
/// directory to the user of the unit that starts, and by default deletes it when
/// that stops, even if another service still uses it.
const STANDALONE_RUNTIME_DIR: &str = "tedge-broker";
const EMBEDDED_RUNTIME_DIR: &str = "tedge-run-broker";

/// Where systemd, an init script or, as root, the broker itself creates the
/// runtime directory `name`
fn default_runtime_dir(name: &str) -> Utf8PathBuf {
    systemd_runtime_dir(std::env::var("RUNTIME_DIRECTORY").ok().as_deref(), name)
        .unwrap_or_else(|| Utf8Path::new("/run").join(name))
}

/// The broker's directory among those of the unit's `RuntimeDirectory=`, which
/// has the standalone name in a tedge.service of an earlier version
fn systemd_runtime_dir(directories: Option<&str>, name: &str) -> Option<Utf8PathBuf> {
    let find = |name| {
        directories?
            .split(':')
            .map(Utf8PathBuf::from)
            .find(|dir| dir.file_name() == Some(name))
    };
    find(name).or_else(|| find(STANDALONE_RUNTIME_DIR))
}

/// The directory for records that need not reach the disk before the next
/// sync: the unit's, or `name` in `run.path`
fn runtime_dir(config: &TEdgeConfig, name: &str) -> Utf8PathBuf {
    let run = Utf8PathBuf::from(config.run.path.clone());
    if run == "/run" {
        return default_runtime_dir(name);
    }
    run.join(name)
}

/// Starts the broker inside `tedge run all`, as configured in tedge.toml
pub async fn start_with_tedge_config(
    config: &TEdgeConfig,
    overrides: &Overrides,
) -> anyhow::Result<RunningBroker> {
    start_as(EMBEDDED_RUNTIME_DIR, config, overrides).await
}

/// Starts the broker as configured in tedge.toml: by `broker.config_file`, or
/// else by the `broker.*` and `mqtt.bind.*` settings, creating the TEDGE stream.
/// `overrides` are the settings given on the command line.
async fn start_as(
    runtime_dir_name: &str,
    config: &TEdgeConfig,
    overrides: &Overrides,
) -> anyhow::Result<RunningBroker> {
    warn_about_unsupported_settings(config);
    let local = config.broker.config_file.or_none().is_none();
    let mut broker_config = match config.broker.config_file.or_none() {
        Some(path) => Config::from_file(path).await?,
        None => Config::local(
            SocketAddr::new(
                config.broker.nats.bind.address,
                config.broker.nats.bind.port.get(),
            ),
            SocketAddr::new(config.mqtt.bind.address, config.mqtt.bind.port.get()),
            config.broker.state.path.clone().into(),
        ),
    };
    if let Some(js) = broker_config.0.jetstream.as_mut() {
        js.runtime_dir
            .get_or_insert_with(|| runtime_dir(config, runtime_dir_name));
        if local {
            js.sync_interval = config.broker.state.sync_interval.interval();
        }
    }
    let mut late_external = None;
    if local {
        if let Some(mqtt) = broker_config.0.mqtt.as_mut() {
            match external_address(config) {
                Some((_, Ok(listen))) => {
                    let external = external_mqtt(config, listen);
                    // The network may not be up yet: the clients on the device do
                    // not have to wait for it
                    match TcpListener::bind(listen).await {
                        Ok(_) => mqtt.external = external,
                        Err(_) => late_external = external,
                    }
                }
                Some((port, Err(err))) => {
                    late_external = external_mqtt(config, SocketAddr::new(mqtt.listen.ip(), port));
                    if late_external.is_some() {
                        warn!(
                            "Not listening for external MQTT clients yet, until the network interface of \
mqtt.external.bind.interface has an address: {err}"
                        );
                    }
                }
                None => {}
            }
            mqtt.local_listener = local_listener_mqtt(config);
            mqtt.websocket = mqtt_websocket(config);
        }
        broker_config.0.max_payload = config
            .broker
            .mqtt
            .max_packet_size
            .or_none()
            .map_or_else(limits::max_packet_size, |max| {
                (*max).clamp(1024, config::MQTT_MAX_PAYLOAD as u32) as usize
            });
        let max_pending = config.broker.nats.max_pending.or_none();
        broker_config.0.max_pending =
            max_pending.map(|max| usize::try_from(*max).unwrap_or(usize::MAX));
        broker_config.0.websocket = nats_websocket(config);
        // A mistake in the leaf settings must not keep the local broker down.
        broker_config.1 = leaf_from_tedge_config(config).unwrap_or_else(|err| {
            tracing::error!(
                "Not connecting to a leafnode hub: invalid broker.leaf settings: {err:#}"
            );
            leaf::LeafConfig::default()
        });
    }
    if let Some(mqtt) = broker_config.0.mqtt.as_mut() {
        if local {
            let settings = &config.broker.mqtt;
            // As mosquitto, 0 means no limit
            mqtt.max_queued_messages = Some(match settings.max_queued_messages {
                0 => usize::MAX,
                max => max as usize,
            });
            let bytes = |max: Option<&u64>| max.map(|max| config::or_no_limit(*max));
            mqtt.max_queued_bytes = bytes(settings.max_queued_bytes.or_none());
            mqtt.max_total_queued_bytes = bytes(settings.max_total_queued_bytes.or_none());
        }
        mqtt.message_log = config
            .broker
            .mqtt
            .message_log
            .path
            .or_none()
            .map(|path| path.clone().into());
    }
    overrides.apply(&mut broker_config)?;
    let nats_address = broker_config.0.listen;
    tracing::info!("Starting tedge-broker");
    let mut broker = start(broker_config).await.map_err(|err| {
        let in_use = is_port_in_use(&err);
        let err = err.context("starting tedge-broker");
        if !in_use {
            err
        } else if overrides.is_empty() && config.broker.enable {
            // Inside `tedge run all`
            err.context(format!(
                "Another broker, such as mosquitto, is using the port. Stop it, or move tedge-broker \
to free ports with mqtt.bind.port (MQTT, now {}) and broker.nats.bind.port (NATS, now {}), \
or set broker.enable to false to use the other broker",
                config.mqtt.bind.port, config.broker.nats.bind.port
            ))
        } else {
            port_in_use_hint(err, overrides)
        }
    })?;
    if let Some(external) = late_external {
        let bind = &config.mqtt.external.bind;
        let (address, listen) = (bind.address.or_none().copied(), external.listen);
        let interface = bind.interface.or_none().cloned();
        broker.serve_external_later(external, move || match &interface {
            Some(interface) => interface::listen_address(interface, address, listen.port()).ok(),
            None => Some(listen),
        })?;
    }
    // With a configuration file, its owner manages the streams.
    if local && config.broker.stream.enable {
        if let Err(err) = ensure_stream(config, nats_address).await {
            warn!("Cannot set up the TEDGE stream; tedge nats replay will not work: {err:#}");
        }
    }
    // Up once ready, as the other services of the device
    if let Some(health) = health::ServiceHealth::from_tedge_config(config) {
        broker.publish_health(health);
    }
    Ok(broker)
}

/// Warns about the tedge.toml settings meant for mosquitto, which tedge-broker does not apply
fn warn_about_unsupported_settings(config: &TEdgeConfig) {
    if !config.mqtt.bridge.built_in {
        warn!(
            "mqtt.bridge.built_in is false, but tedge-broker does not support the mosquitto bridge: \
no messages are forwarded to or from the cloud. Set mqtt.bridge.built_in to true, then run tedge reconnect <cloud>"
        );
    }
    if let (Some(port), Some(file)) = (
        config.mqtt.external.bind.port.or_none(),
        config.broker.config_file.or_none(),
    ) {
        warn!(
            "mqtt.external.bind.port is set to {port}, but tedge-broker takes its listeners from broker.config_file \
({file}): add the external listener there if clients such as child devices need it"
        );
    }
    if let (Some(port), Some(file)) = (
        config.broker.mqtt.listener.bind.port.or_none(),
        config.broker.config_file.or_none(),
    ) {
        warn!(
            "broker.mqtt.listener.bind.port is set to {port}, but tedge-broker takes its listeners from broker.config_file \
({file}): add a tls block to the mqtt block there"
        );
    }
    if let Some(file) = config.broker.config_file.or_none() {
        for (key, port) in [
            (
                "broker.nats.websocket.bind.port",
                config.broker.nats.websocket.bind.port.or_none(),
            ),
            (
                "broker.mqtt.websocket.bind.port",
                config.broker.mqtt.websocket.bind.port.or_none(),
            ),
        ] {
            if let Some(port) = port {
                warn!(
                    "{key} is set to {port}, but tedge-broker takes its listeners from broker.config_file \
({file}): add a websocket block there"
                );
            }
        }
    }
}

/// Where to listen for clients outside the device, `mqtt.external.bind.*`: on all
/// interfaces unless `address` is set, or on an address of the network interface
/// `interface` (which has to be `address` when that is set), as mosquitto's
/// bind_interface. The port, and an error while the interface has no such address.
fn external_address(
    config: &TEdgeConfig,
) -> Option<(u16, Result<SocketAddr, interface::InterfaceError>)> {
    let bind = &config.mqtt.external.bind;
    let port = *bind.port.or_none()?;
    let address = bind.address.or_none().copied();
    let listen = match bind.interface.or_none() {
        Some(interface) => interface::listen_address(interface, address, port),
        None => Ok(SocketAddr::new(
            address.unwrap_or(std::net::Ipv4Addr::UNSPECIFIED.into()),
            port,
        )),
    };
    Some((port, listen))
}

/// How long to wait before trying to listen for external clients again: an address
/// may take a moment at boot, or come with a device plugged in days later
const INTERFACE_RETRY: std::ops::RangeInclusive<std::time::Duration> =
    std::time::Duration::from_secs(1)..=std::time::Duration::from_secs(30);

impl RunningBroker {
    /// Listens for external clients once there is an address, and it can be used
    fn serve_external_later(
        &mut self,
        external: config::ExternalMqttConfig,
        address: impl Fn() -> Option<SocketAddr> + Send + 'static,
    ) -> anyhow::Result<()> {
        let Some((mqtt, tasks)) = &mut self.mqtt else {
            return Ok(());
        };
        // Now, so that a mistake is reported when the broker starts, as usual
        let what = "external MQTT clients (mqtt.external.*)";
        let tls = external.tls.as_ref().map(security::Tls::load).transpose();
        let tls = tls.with_context(|| format!("Invalid TLS configuration for {what}"))?;
        let accounts = self.broker.auth().accounts();
        let scope = security::Scope::MqttOwn;
        let auth =
            security::Authenticator::new(external.auth.as_ref(), None, false, accounts, scope)?;
        let (mqtt, shutdown) = (mqtt.clone(), self.shutdown.clone());
        tasks.push(tokio::spawn(async move {
            let mut wait = *INTERFACE_RETRY.start();
            let mut failure = String::new();
            let listener = loop {
                if let Some(address) = address() {
                    match TcpListener::bind(address).await {
                        Ok(listener) => break listener,
                        Err(err) => {
                            let err = format!("Failed to listen for {what} on {address}: {err}");
                            if err != failure {
                                warn!("{err}");
                                failure = err;
                            }
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = shutdown.cancelled() => return,
                }
                wait = (wait * 2).min(*INTERFACE_RETRY.end());
            };
            mqtt.serve_external(listener, tls, auth, shutdown).await
        }));
        Ok(())
    }
}

/// The listener for clients outside the device, such as child devices, as
/// mosquitto serves it from `mqtt.external.*`: over TLS with `cert_file` and
/// `key_file`, and only for clients with a certificate signed by a CA in
/// `ca_path` when it is set. `None`, with a warning, for settings mosquitto
/// would apply but tedge-broker cannot.
fn external_mqtt(config: &TEdgeConfig, listen: SocketAddr) -> Option<config::ExternalMqttConfig> {
    let external = &config.mqtt.external;
    let port = external.bind.port.or_none()?;
    let ca_file = external
        .ca_path
        .or_none()
        .map(|p| Utf8PathBuf::from(p.clone()));
    let tls = match (external.cert_file.or_none(), external.key_file.or_none()) {
        (Some(cert_file), Some(key_file)) => Some(config::TlsConfig {
            cert_file: cert_file.clone().into(),
            key_file: key_file.clone().into(),
            verify: ca_file.is_some(),
            ca_file,
            verify_and_map: false,
            timeout: config::DEFAULT_TLS_TIMEOUT,
        }),
        (None, None) if ca_file.is_none() => None,
        _ => {
            warn!(
                "Not listening for external MQTT clients on port {port}: TLS needs both \
mqtt.external.cert_file and mqtt.external.key_file, and mqtt.external.ca_path needs TLS"
            );
            return None;
        }
    };
    Some(config::ExternalMqttConfig {
        listen,
        tls,
        auth: None,
    })
}

/// The extra listener for clients on the device, of `broker.mqtt.listener.*`, as
/// a mosquitto `listener` block in conf.d: over TLS with `cert_file` and
/// `key_file`, only for clients with a certificate signed by a CA in `ca_path`
/// when it is set, and only for the users of `password_file` when it is set.
/// `None`, with a warning, for incomplete settings, rather than a listener with
/// less protection than asked for
fn local_listener_mqtt(config: &TEdgeConfig) -> Option<config::ExternalMqttConfig> {
    let listener = &config.broker.mqtt.listener;
    let port = listener.bind.port.or_none()?.get();
    let ca_file = listener
        .ca_path
        .or_none()
        .map(|p| Utf8PathBuf::from(p.clone()));
    let tls = match (listener.cert_file.or_none(), listener.key_file.or_none()) {
        (Some(cert_file), Some(key_file)) => Some(config::TlsConfig {
            cert_file: cert_file.clone().into(),
            key_file: key_file.clone().into(),
            verify: ca_file.is_some(),
            ca_file,
            verify_and_map: false,
            timeout: config::DEFAULT_TLS_TIMEOUT,
        }),
        (None, None) if ca_file.is_none() => None,
        _ => {
            warn!(
                "Not listening for MQTT clients on port {port}: TLS needs both broker.mqtt.listener.cert_file \
and broker.mqtt.listener.key_file, and broker.mqtt.listener.ca_path needs TLS"
            );
            return None;
        }
    };
    let auth = listener
        .password_file
        .or_none()
        .map(|file| config::AuthConfig {
            users: Vec::new(),
            token: None,
            timeout: config::DEFAULT_AUTH_TIMEOUT,
            password_file: Some(file.clone().into()),
            default_permissions: Default::default(),
        });
    Some(config::ExternalMqttConfig {
        listen: SocketAddr::new(listener.bind.address, port),
        tls,
        auth,
    })
}

/// The NATS websocket listener of `broker.nats.websocket.*`
fn nats_websocket(config: &TEdgeConfig) -> Option<config::WebsocketConfig> {
    let ws = &config.broker.nats.websocket;
    websocket_listener(
        "broker.nats.websocket",
        ws.bind.port.or_none()?.get(),
        ws.bind.address,
        ws.cert_file.or_none(),
        ws.key_file.or_none(),
        ws.ca_path.or_none(),
        ws.allowed_origins.or_none().map_or(&[][..], |o| &o.0),
    )
}

/// The MQTT websocket listener of `broker.mqtt.websocket.*`
fn mqtt_websocket(config: &TEdgeConfig) -> Option<config::WebsocketConfig> {
    let ws = &config.broker.mqtt.websocket;
    websocket_listener(
        "broker.mqtt.websocket",
        ws.bind.port.or_none()?.get(),
        ws.bind.address,
        ws.cert_file.or_none(),
        ws.key_file.or_none(),
        ws.ca_path.or_none(),
        ws.allowed_origins.or_none().map_or(&[][..], |o| &o.0),
    )
}

/// A websocket listener from tedge.toml: over TLS with `cert_file` and
/// `key_file`, and only for clients with a certificate signed by a CA in
/// `ca_path` when it is set. `None`, with a warning, for incomplete or
/// invalid settings, rather than a listener less restricted than asked for
fn websocket_listener(
    prefix: &str,
    port: u16,
    address: std::net::IpAddr,
    cert_file: Option<&tedge_config::models::AbsolutePath>,
    key_file: Option<&tedge_config::models::AbsolutePath>,
    ca_path: Option<&tedge_config::models::AbsolutePath>,
    allowed_origins: &[String],
) -> Option<config::WebsocketConfig> {
    let ca_file = ca_path.map(|p| Utf8PathBuf::from(p.clone()));
    let tls = match (cert_file, key_file) {
        (Some(cert_file), Some(key_file)) => Some(config::TlsConfig {
            cert_file: cert_file.clone().into(),
            key_file: key_file.clone().into(),
            verify: ca_file.is_some(),
            ca_file,
            verify_and_map: false,
            timeout: config::DEFAULT_TLS_TIMEOUT,
        }),
        (None, None) if ca_file.is_none() => None,
        _ => {
            warn!(
                "Not listening for websocket clients on port {port}: TLS needs both \
{prefix}.cert_file and {prefix}.key_file, and {prefix}.ca_path needs TLS"
            );
            return None;
        }
    };
    if let Some(origin) = allowed_origins
        .iter()
        .find(|o| websocket::Origin::parse(o).is_none())
    {
        warn!(
            "Not listening for websocket clients on port {port}: {prefix}.allowed_origins has \
{origin:?}, which is not an origin such as https://example.com"
        );
        return None;
    }
    Some(config::WebsocketConfig {
        tls,
        allowed_origins: allowed_origins.to_vec(),
        ..config::WebsocketConfig::plain(SocketAddr::new(address, port))
    })
}

/// For a port in use when tedge-broker runs on its own: how to move it
fn port_in_use_hint(err: anyhow::Error, overrides: &Overrides) -> anyhow::Error {
    if !is_port_in_use(&err) {
        return err;
    }
    let hint = if overrides.is_empty() {
        "Another broker, such as mosquitto, is using the port. Stop it, or run tedge-broker on free ports, \
for example: tedge-broker --mqtt 31883 --nats 34222 --state-dir /tmp/tedge-broker"
    } else {
        "A port is in use. Choose free ones with --mqtt and --nats; listeners set up by tedge.toml \
(mqtt.external.*, broker.mqtt.listener.*, websockets) are opened too"
    };
    err.context(hint)
}

/// Exits the process with [EXIT_PORT_IN_USE] if a port the broker needs is in use;
/// returns the error otherwise
pub fn exit_if_port_in_use(err: anyhow::Error) -> anyhow::Error {
    if is_port_in_use(&err) {
        // As main would print it
        eprintln!("Error: {err:?}");
        std::process::exit(EXIT_PORT_IN_USE);
    }
    err
}

/// Creates or updates the TEDGE stream, which keeps the messages on the
/// thin-edge.io topics for `tedge nats replay`
async fn ensure_stream(config: &TEdgeConfig, address: SocketAddr) -> anyhow::Result<()> {
    use client::Client;
    use client::ClientOptions;
    // The broker may listen on every interface; connect over loopback then.
    let ip = match address.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    let mut client = Client::connect(&ClientOptions {
        url: format!("nats://{}", SocketAddr::new(ip, address.port())),
        name: "tedge-broker".to_string(),
        ..ClientOptions::default()
    })
    .await?;
    let subject = format!("{}.>", config.mqtt.topic_root);
    let max_age = config.broker.stream.max_age.duration();
    let stream = serde_json::json!({
        "name": "TEDGE",
        "subjects": [subject],
        "storage": "file",
        "discard": "old",
        "max_age": u64::try_from(max_age.as_nanos()).unwrap_or(u64::MAX),
        "max_bytes": config.broker.stream.max_bytes,
    });
    let created = client.ensure_stream(stream).await?;
    tracing::info!(
        "{} the TEDGE stream on {subject} (max age {max_age:?}, max {} bytes)",
        if created { "Created" } else { "Updated" },
        config.broker.stream.max_bytes
    );
    Ok(())
}

/// The leafnode settings of tedge.toml: one remote, `broker.leaf.*`
fn leaf_from_tedge_config(config: &TEdgeConfig) -> anyhow::Result<leaf::LeafConfig> {
    let settings = &config.broker.leaf;
    let mut leaf = leaf::LeafConfig::default();
    if let Some(domain) = settings.jetstream_domain.or_none() {
        leaf.domain = Some(leaf::config::domain(domain).context("broker.leaf.jetstream_domain")?);
    }
    let Some(url) = settings.url.or_none() else {
        return Ok(leaf);
    };
    // The hub keeps one connection per name
    leaf.name = match settings.name.or_none() {
        Some(name) if name.is_empty() || name.contains(char::is_whitespace) => {
            anyhow::bail!("broker.leaf.name must be a name without spaces, not {name:?}")
        }
        Some(name) => Some(name.clone()),
        None => config
            .device_id(None::<tedge_config::tedge_toml::Cloud>)
            .ok()
            .filter(|id| !id.contains(char::is_whitespace)),
    };
    let subjects = |key: &str, list: Option<&tedge_config::models::TemplatesSet>| {
        let list = list.map(|l| l.0.clone()).unwrap_or_default();
        for subject in &list {
            if !protocol::is_valid_subscribe_subject(subject.as_bytes())
                || subject.contains(['/', '#', '+'])
            {
                anyhow::bail!("{key}: {subject:?} is not a NATS subject such as te.device.main.>");
            }
        }
        anyhow::Ok(list)
    };
    let imports = subjects("broker.leaf.imports", settings.imports.or_none())?;
    let deny_exports = subjects("broker.leaf.deny_exports", settings.deny_exports.or_none())?;
    let parsed = leaf::config::RemoteUrl::parse(url).context("broker.leaf.url")?;
    let tls_settings = &settings.tls;
    let ca_file = tls_settings
        .ca_file
        .or_none()
        .map(|p| Utf8PathBuf::from(p.clone()));
    let cert_file = tls_settings
        .cert_file
        .or_none()
        .map(|p| Utf8PathBuf::from(p.clone()));
    let key_file = tls_settings
        .key_file
        .or_none()
        .map(|p| Utf8PathBuf::from(p.clone()));
    if cert_file.is_some() != key_file.is_some() {
        anyhow::bail!(
            "broker.leaf.tls.cert_file and broker.leaf.tls.key_file must be set together"
        );
    }
    let tls =
        (parsed.tls || ca_file.is_some() || cert_file.is_some()).then(|| leaf::config::RemoteTls {
            ca_file,
            cert_file,
            key_file,
            ..leaf::config::RemoteTls::default()
        });
    leaf.remotes.push(leaf::config::RemoteConfig {
        urls: vec![url.clone()],
        credentials: settings
            .credentials_file
            .or_none()
            .map(|p| Utf8PathBuf::from(p.clone())),
        tls,
        // Unlike nats-server: what the hub's other leaf nodes publish, such as the
        // commands and cloud messages of other devices, is not for this device
        imports: Some(imports),
        deny_imports: Vec::new(),
        deny_exports,
    });
    Ok(leaf)
}

/// The signals the standalone broker handles, as `tedge run all` does:
/// SIGTERM, SIGINT and SIGQUIT stop it, saving its state; SIGHUP reloads
/// the log levels from system.toml (and no longer kills it unsaved)
struct TerminationSignals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
    #[cfg(unix)]
    quit: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
}

impl TerminationSignals {
    fn listen() -> anyhow::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::signal;
            use tokio::signal::unix::SignalKind;
            Ok(TerminationSignals {
                term: signal(SignalKind::terminate()).context("Failed to listen for SIGTERM")?,
                int: signal(SignalKind::interrupt()).context("Failed to listen for SIGINT")?,
                quit: signal(SignalKind::quit()).context("Failed to listen for SIGQUIT")?,
                hangup: signal(SignalKind::hangup()).context("Failed to listen for SIGHUP")?,
            })
        }
        #[cfg(not(unix))]
        Ok(TerminationSignals {})
    }

    /// Waits for a signal to stop, reloading the log levels on SIGHUP
    async fn wait(mut self, log_reload: Option<LogLevelReloadHandle>) {
        #[cfg(unix)]
        loop {
            tokio::select! {
                _ = self.term.recv() => return,
                _ = self.int.recv() => return,
                _ = self.quit.recv() => return,
                _ = self.hangup.recv() => reload_log_levels(log_reload.as_ref()),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = log_reload;
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

fn reload_log_levels(log_reload: Option<&LogLevelReloadHandle>) {
    let Some(handle) = log_reload else {
        warn!("SIGHUP: log levels are fixed by --log-level/--debug/RUST_LOG; ignoring");
        return;
    };
    tracing::info!("SIGHUP: reloading log levels from system.toml");
    match handle.reload() {
        Ok(()) => tracing::info!("log levels reloaded"),
        Err(err) => warn!("failed to reload log levels; keeping current levels: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A port that is free now
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn tedge_config(state: &std::path::Path, nats: u16, mqtt: u16) -> TEdgeConfig {
        TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {nats}\n\
             broker.state.path = \"{}\"\n\
             broker.stream.enable = false\n\
             mqtt.bind.port = {mqtt}\n",
            state.display()
        ))
    }

    #[test]
    fn the_local_broker_accepts_messages_as_large_as_mqtt_allows() {
        let local = Config::local(
            "127.0.0.1:4222".parse().unwrap(),
            "127.0.0.1:1883".parse().unwrap(),
            "/tmp/broker".into(),
        );
        assert_eq!(local.0.max_payload, 268_435_455);
    }

    #[test]
    fn the_runtime_directory_is_the_one_of_the_unit() {
        use EMBEDDED_RUNTIME_DIR as EMBEDDED;
        use STANDALONE_RUNTIME_DIR as STANDALONE;
        for (env, name, want) in [
            (None, STANDALONE, None),
            (Some("/run/tedge-agent"), EMBEDDED, None),
            (
                Some("/run/tedge-agent:/run/tedge-run-broker"),
                EMBEDDED,
                Some("/run/tedge-run-broker"),
            ),
            // tedge.service of an earlier version
            (
                Some("/run/tedge-agent:/run/tedge-broker"),
                EMBEDDED,
                Some("/run/tedge-broker"),
            ),
            (
                Some("/run/user/0/tedge-broker"),
                STANDALONE,
                Some("/run/user/0/tedge-broker"),
            ),
        ] {
            assert_eq!(systemd_runtime_dir(env, name), want.map(Utf8PathBuf::from));
        }
        let config = TEdgeConfig::load_toml_str("run.path = \"/tmp/run\"");
        assert_eq!(runtime_dir(&config, STANDALONE), "/tmp/run/tedge-broker");
        assert_eq!(runtime_dir(&config, EMBEDDED), "/tmp/run/tedge-run-broker");
    }

    /// systemd deletes the `RuntimeDirectory=` of a unit that stops
    #[test]
    fn no_other_unit_has_the_runtime_directory_of_the_broker() {
        let units =
            Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../configuration/init/systemd");
        let mut owners = std::collections::BTreeMap::<String, Vec<String>>::new();
        for unit in std::fs::read_dir(units).unwrap() {
            let unit = unit.unwrap();
            let text = std::fs::read_to_string(unit.path()).unwrap_or_default();
            for dirs in text
                .lines()
                .filter_map(|l| l.strip_prefix("RuntimeDirectory="))
            {
                for dir in dirs.split_whitespace() {
                    let unit = unit.file_name().into_string().unwrap();
                    owners.entry(dir.into()).or_default().push(unit);
                }
            }
        }
        assert_eq!(owners[STANDALONE_RUNTIME_DIR], ["tedge-broker.service"]);
        assert_eq!(owners[EMBEDDED_RUNTIME_DIR], ["tedge.service"]);
    }

    #[test]
    fn nats_listens_on_the_loopback_interface_by_default() {
        let config = TEdgeConfig::load_toml_str("mqtt.bind.address = \"0.0.0.0\"");
        assert_eq!(
            config.broker.nats.bind.address,
            std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST)
        );
    }

    /// Subscribes to `topic` with a new MQTT 3.1.1 connection, and returns
    /// the payload of the first message received, if any within a second
    async fn first_message(mqtt: u16, topic: &str) -> Option<serde_json::Value> {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", mqtt))
            .await
            .unwrap();
        // CONNECT, MQTT 3.1.1, clean session, client id "c"
        client
            .write_all(&[
                0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 4, 2, 0, 60, 0, 1, b'c',
            ])
            .await
            .unwrap();
        let mut connack = [0; 4];
        client.read_exact(&mut connack).await.unwrap();
        assert_eq!(connack, [0x20, 2, 0, 0]);
        let mut subscribe = vec![0x82, (topic.len() + 5) as u8, 0, 1];
        subscribe.extend_from_slice(&(topic.len() as u16).to_be_bytes());
        subscribe.extend_from_slice(topic.as_bytes());
        subscribe.push(1);
        client.write_all(&subscribe).await.unwrap();
        let mut suback = [0; 5];
        client.read_exact(&mut suback).await.unwrap();
        assert_eq!(suback[0], 0x90);

        let read = async {
            let mut header = [0; 1];
            client.read_exact(&mut header).await.unwrap();
            let (mut len, mut shift) = (0usize, 0);
            loop {
                let mut byte = [0; 1];
                client.read_exact(&mut byte).await.unwrap();
                len |= usize::from(byte[0] & 0x7f) << shift;
                shift += 7;
                if byte[0] & 0x80 == 0 {
                    break;
                }
            }
            let mut body = vec![0; len];
            client.read_exact(&mut body).await.unwrap();
            (header[0], body)
        };
        let (header, body) = tokio::time::timeout(std::time::Duration::from_secs(1), read)
            .await
            .ok()?;
        assert_eq!(header & 0xf0, 0x30, "a PUBLISH");
        let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
        assert_eq!(&body[2..2 + topic_len], topic.as_bytes());
        let qos = (header >> 1) & 3;
        let payload = &body[2 + topic_len + if qos > 0 { 2 } else { 0 }..];
        Some(serde_json::from_slice(payload).unwrap())
    }

    #[tokio::test]
    async fn the_broker_keeps_its_health_status_as_the_other_services() {
        let state = tempfile::tempdir().unwrap();
        let (nats, mqtt) = (free_port(), free_port());
        let config = tedge_config(state.path(), nats, mqtt);
        let health = "te/device/main/service/tedge-broker/status/health";

        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        let registration = first_message(mqtt, "te/device/main/service/tedge-broker")
            .await
            .expect("the service is registered");
        assert_eq!(registration["@type"], "service");
        let status = first_message(mqtt, health).await.expect("a status");
        assert_eq!(status["status"], "up");
        assert_eq!(status["pid"], std::process::id());
        broker.stop().await.unwrap();

        // The last status is kept: started without tedge.toml, the broker publishes no status
        let local = Config::local(
            SocketAddr::from(([127, 0, 0, 1], nats)),
            SocketAddr::from(([127, 0, 0, 1], mqtt)),
            Utf8PathBuf::from_path_buf(state.path().to_owned()).unwrap(),
        );
        let broker = start(local).await.unwrap();
        let status = first_message(mqtt, health).await.expect("a status");
        assert_eq!(status["status"], "down");
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn the_broker_listens_on_the_ports_set_in_tedge_toml() {
        let state = tempfile::tempdir().unwrap();
        let (nats, mqtt) = (free_port(), free_port());
        let config = tedge_config(state.path(), nats, mqtt);

        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();

        tokio::net::TcpStream::connect(("127.0.0.1", nats))
            .await
            .unwrap();
        tokio::net::TcpStream::connect(("127.0.0.1", mqtt))
            .await
            .unwrap();
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn max_pending_is_set_in_tedge_toml() {
        let state = tempfile::tempdir().unwrap();
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.nats.max_pending = 1000000\n\
             broker.state.path = \"{}\"\n\
             broker.stream.enable = false\n\
             mqtt.bind.port = {}\n",
            free_port(),
            state.path().display(),
            free_port(),
        ));
        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        assert_eq!(broker.broker.limits.pending, 1_000_000);
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn max_queued_messages_is_set_in_tedge_toml() {
        let state = tempfile::tempdir().unwrap();
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.state.path = \"{}\"\n\
             broker.stream.enable = false\n\
             broker.mqtt.max_queued_messages = 42\n\
             mqtt.bind.port = {}\n",
            free_port(),
            state.path().display(),
            free_port(),
        ));
        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        assert_eq!(
            broker
                .broker
                .config
                .mqtt
                .as_ref()
                .and_then(|m| m.max_queued_messages),
            Some(42)
        );
        broker.stop().await.unwrap();
    }

    /// The answer to a CONNECT, MQTT 3.1.1, with a persistent session
    async fn connack(mqtt: u16) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", mqtt))
            .await
            .unwrap();
        let connect = b"\x10\x0d\x00\x04MQTT\x04\x00\x00\x3c\x00\x01v";
        client.write_all(connect).await.unwrap();
        let mut answer = vec![0; 4];
        let read = client.read(&mut answer);
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .expect("an answer")
            .unwrap_or(0);
        answer.truncate(n);
        answer
    }

    #[tokio::test]
    async fn no_or_a_huge_limit_of_queued_messages_does_not_lock_out_the_clients() {
        let (zero, max) = (
            "broker.mqtt.max_queued_messages = 0\n",
            "broker.mqtt.max_queued_messages = 4294967295\n",
        );
        // Without saved sessions, then with one to restore
        for settings in [&[zero][..], &["", zero, max][..]] {
            let state = tempfile::tempdir().unwrap();
            for more in settings {
                let mqtt = free_port();
                let config = TEdgeConfig::load_toml_str(&format!(
                    "broker.nats.bind.port = {}\n\
                     broker.state.path = \"{}\"\n\
                     mqtt.bind.port = {mqtt}\n{more}",
                    free_port(),
                    state.path().display(),
                ));
                let broker = start_with_tedge_config(&config, &Overrides::default())
                    .await
                    .unwrap();
                assert_eq!(connack(mqtt).await.first(), Some(&0x20), "a CONNACK");
                broker.stop().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_huge_limit_in_the_configuration_file_does_not_lock_out_the_clients() {
        let dir = tempfile::tempdir().unwrap();
        let (file, mqtt) = (dir.path().join("broker.conf"), free_port());
        let limit = usize::MAX;
        let text = format!(
            "listen: 127.0.0.1:{}\n\
             mqtt {{ listen: 127.0.0.1:{mqtt}, max_queued_messages: {limit} }}\n",
            free_port()
        );
        std::fs::write(&file, text).unwrap();
        let toml = format!("broker.config_file = {file:?}\n");
        let config = TEdgeConfig::load_toml_str(&toml);
        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        assert_eq!(connack(mqtt).await.first(), Some(&0x20), "a CONNACK");
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn an_external_address_that_cannot_be_used_yet_keeps_the_local_broker_up() {
        let state = tempfile::tempdir().unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken_port = taken.local_addr().unwrap().port();
        for (address, port) in [("192.0.2.1", free_port()), ("127.0.0.1", taken_port)] {
            let mqtt = free_port();
            let config = TEdgeConfig::load_toml_str(&format!(
                "broker.nats.bind.port = {}\n\
                 broker.state.path = \"{}\"\n\
                 mqtt.bind.port = {mqtt}\n\
                 mqtt.external.bind.address = \"{address}\"\n\
                 mqtt.external.bind.port = {port}\n",
                free_port(),
                state.path().display(),
            ));
            let broker = start_with_tedge_config(&config, &Overrides::default())
                .await
                .unwrap();
            assert_eq!(connack(mqtt).await.first(), Some(&0x20), "a CONNACK");
            broker.stop().await.unwrap();
        }

        // It is served once that is possible
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.state.path = \"{}\"\n\
             mqtt.bind.port = {}\n\
             mqtt.external.bind.address = \"127.0.0.1\"\n\
             mqtt.external.bind.port = {taken_port}\n",
            free_port(),
            state.path().display(),
            free_port(),
        ));
        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        drop(taken);
        let served = async {
            while tokio::net::TcpStream::connect(("127.0.0.1", taken_port))
                .await
                .is_err()
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), served)
            .await
            .expect("the external listener is opened");
        assert_eq!(connack(taken_port).await.first(), Some(&0x20), "a CONNACK");
        broker.stop().await.unwrap();
    }

    #[test]
    fn the_sync_interval_is_set_in_tedge_toml() {
        let config = TEdgeConfig::load_toml_str("broker.state.sync_interval = \"always\"");
        assert_eq!(config.broker.state.sync_interval.interval(), None);
        let config = TEdgeConfig::load_toml_str("");
        assert_eq!(
            config.broker.state.sync_interval.interval(),
            Some(std::time::Duration::from_secs(60))
        );
    }

    #[tokio::test]
    async fn a_port_in_use_is_reported_as_such() {
        let state = tempfile::tempdir().unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mqtt = taken.local_addr().unwrap().port();
        let config = tedge_config(state.path(), free_port(), mqtt);

        let Err(err) = start_with_tedge_config(&config, &Overrides::default()).await else {
            panic!("the broker started on a port in use");
        };

        assert!(is_port_in_use(&err), "unexpected error: {err:?}");
        assert!(
            format!("{err:#}").contains("Another broker"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn child_devices_can_connect_on_the_external_mqtt_port() {
        let state = tempfile::tempdir().unwrap();
        let external = free_port();
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.state.path = \"{}\"\n\
             broker.stream.enable = false\n\
             mqtt.bind.port = {}\n\
             mqtt.external.bind.address = \"127.0.0.1\"\n\
             mqtt.external.bind.port = {external}\n",
            free_port(),
            state.path().display(),
            free_port(),
        ));

        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();

        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::net::TcpStream::connect(("127.0.0.1", external))
            .await
            .unwrap();
        // CONNECT, MQTT 3.1.1, clean session, client id "c"
        child
            .write_all(&[
                0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 4, 2, 0, 60, 0, 1, b'c',
            ])
            .await
            .unwrap();
        let mut connack = [0; 4];
        child.read_exact(&mut connack).await.unwrap();
        assert_eq!(connack, [0x20, 2, 0, 0]);
        broker.stop().await.unwrap();
    }

    #[test]
    fn a_listen_address_can_be_a_port_on_the_loopback_interface() {
        assert_eq!(
            parse_listen("30100"),
            Ok("127.0.0.1:30100".parse().unwrap())
        );
        assert_eq!(
            parse_listen("0.0.0.0:1883"),
            Ok("0.0.0.0:1883".parse().unwrap())
        );
        assert_eq!(
            parse_listen("[::1]:1883"),
            Ok("[::1]:1883".parse().unwrap())
        );
        assert!(parse_listen("localhost:1883").is_err());
    }

    #[tokio::test]
    async fn the_command_line_moves_a_broker_away_from_the_devices_ports() {
        // The ports and state of tedge.toml are taken, as by the device's own broker
        let devices = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = devices.local_addr().unwrap().port();
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {taken}\n\
             mqtt.bind.port = {taken}\n\
             broker.state.path = \"/nonexistent/tedge-broker\"\n"
        ));
        let state = tempfile::tempdir().unwrap();
        let (nats, mqtt) = (free_port(), free_port());
        let overrides = Overrides {
            nats: Some(SocketAddr::from(([127, 0, 0, 1], nats))),
            mqtt: Some(SocketAddr::from(([127, 0, 0, 1], mqtt))),
            state_dir: Some(Utf8PathBuf::from_path_buf(state.path().to_owned()).unwrap()),
        };

        let broker = start_with_tedge_config(&config, &overrides).await.unwrap();

        tokio::net::TcpStream::connect(("127.0.0.1", mqtt))
            .await
            .unwrap();
        tokio::net::TcpStream::connect(("127.0.0.1", nats))
            .await
            .unwrap();
        broker.stop().await.unwrap();
        assert!(
            state.path().read_dir().unwrap().next().is_some(),
            "nothing stored"
        );
    }

    #[tokio::test]
    async fn a_port_in_use_names_the_command_line_options() {
        let devices = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = devices.local_addr().unwrap().port();
        let state = tempfile::tempdir().unwrap();
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             mqtt.bind.port = {taken}\n\
             broker.state.path = \"{}\"\n",
            free_port(),
            state.path().display(),
        ));

        let Err(err) = start_with_tedge_config(&config, &Overrides::default()).await else {
            panic!("started on a port in use");
        };
        let err = format!("{err:#}");
        assert!(
            err.contains("--mqtt") && err.contains("--state-dir"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn clients_on_the_device_can_connect_over_tls() {
        let state = tempfile::tempdir().unwrap();
        let dir = camino::Utf8Path::from_path(state.path()).unwrap();
        let server = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        std::fs::write(dir.join("server.pem"), server.cert.pem()).unwrap();
        std::fs::write(dir.join("server.key"), server.signing_key.serialize_pem()).unwrap();
        let tls_port = free_port();
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.state.path = \"{dir}/state\"\n\
             broker.stream.enable = false\n\
             mqtt.bind.port = {}\n\
             broker.mqtt.listener.bind.port = {tls_port}\n\
             broker.mqtt.listener.cert_file = \"{dir}/server.pem\"\n\
             broker.mqtt.listener.key_file = \"{dir}/server.key\"\n",
            free_port(),
            free_port(),
        ));

        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();

        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;
        let mut roots = rustls::RootCertStore::empty();
        roots.add(server.cert.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", tls_port))
            .await
            .unwrap();
        let mut client = tokio_rustls::TlsConnector::from(Arc::new(tls))
            .connect("localhost".try_into().unwrap(), tcp)
            .await
            .unwrap();
        // CONNECT, MQTT 3.1.1, clean session, client id "c"
        client
            .write_all(&[
                0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 4, 2, 0, 60, 0, 1, b'c',
            ])
            .await
            .unwrap();
        let mut connack = [0; 4];
        client.read_exact(&mut connack).await.unwrap();
        assert_eq!(connack, [0x20, 2, 0, 0]);
        broker.stop().await.unwrap();
    }

    /// CONNECT, MQTT 3.1.1, clean session, client id "c", and a user name and password if given
    fn connect_packet(login: Option<(&str, &str)>) -> Vec<u8> {
        let mut body = vec![0, 4, b'M', b'Q', b'T', b'T', 4, 0x02, 0, 60, 0, 1, b'c'];
        if let Some((user, password)) = login {
            body[7] |= 0xC0;
            for field in [user, password] {
                body.extend_from_slice(&(field.len() as u16).to_be_bytes());
                body.extend_from_slice(field.as_bytes());
            }
        }
        let mut packet = vec![0x10, body.len() as u8];
        packet.extend(body);
        packet
    }

    #[tokio::test]
    async fn the_extra_listener_takes_the_users_of_a_mosquitto_password_file() {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;
        let state = tempfile::tempdir().unwrap();
        let dir = camino::Utf8Path::from_path(state.path()).unwrap();
        // alice/s3cret, written by mosquitto_passwd
        std::fs::write(
            dir.join("passwords"),
            "alice:$7$1000$GdU8u3V78y393U9iH9s06pn3qIHTdu1AZ2c1J9qFCJCvBkXNp55YwK6BY/BRoCiTGpEexPUWBUdu64nmgxOyNg==$QNgBD9YfFVZue6KQfLBxx1rLsIa/toxPEdgjQH4oVykxaJAcXbzwWjHQ0HcVkz6ERGR2x0sqQxBlG4wchzTgug==\n",
        )
        .unwrap();
        let (local, extra) = (free_port(), free_port());
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.state.path = \"{dir}/state\"\n\
             broker.stream.enable = false\n\
             mqtt.bind.port = {local}\n\
             broker.mqtt.listener.bind.port = {extra}\n\
             broker.mqtt.listener.password_file = \"{dir}/passwords\"\n",
            free_port(),
        ));
        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();

        // The return code of the CONNACK, or None if the broker closed the connection
        let connack = |port: u16, login: Option<(&'static str, &'static str)>| async move {
            let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            client.write_all(&connect_packet(login)).await.unwrap();
            let mut connack = [0; 4];
            match client.read_exact(&mut connack).await {
                Ok(_) => Some(connack[3]),
                Err(_) => None,
            }
        };
        assert_eq!(connack(extra, Some(("alice", "s3cret"))).await, Some(0));
        assert_ne!(connack(extra, Some(("alice", "wrong"))).await, Some(0));
        assert_ne!(connack(extra, None).await, Some(0));
        // The main listener stays open to anyone, as mosquitto's does
        assert_eq!(connack(local, None).await, Some(0));
        broker.stop().await.unwrap();
    }

    #[test]
    fn the_extra_listener_is_served_as_a_mosquitto_listener() {
        let config = TEdgeConfig::load_toml_str("broker.mqtt.listener.bind.port = 1884");
        assert_eq!(
            local_listener_mqtt(&config),
            Some(config::ExternalMqttConfig {
                listen: "127.0.0.1:1884".parse().unwrap(),
                tls: None,
                auth: None,
            })
        );

        // A key without its certificate: no listener, rather than one without TLS
        let config = TEdgeConfig::load_toml_str(
            "broker.mqtt.listener.bind.port = 8883\n\
             broker.mqtt.listener.key_file = \"/etc/tedge/a.key\"\n",
        );
        assert_eq!(local_listener_mqtt(&config), None);

        let config = TEdgeConfig::load_toml_str(
            "broker.mqtt.listener.bind.port = 8883\n\
             broker.mqtt.listener.cert_file = \"/etc/tedge/a.pem\"\n\
             broker.mqtt.listener.key_file = \"/etc/tedge/a.key\"\n\
             broker.mqtt.listener.ca_path = \"/etc/tedge/ca.pem\"\n",
        );
        assert_eq!(
            local_listener_mqtt(&config),
            Some(config::ExternalMqttConfig {
                listen: "127.0.0.1:8883".parse().unwrap(),
                tls: Some(config::TlsConfig {
                    cert_file: "/etc/tedge/a.pem".into(),
                    key_file: "/etc/tedge/a.key".into(),
                    ca_file: Some("/etc/tedge/ca.pem".into()),
                    verify: true,
                    verify_and_map: false,
                    timeout: config::DEFAULT_TLS_TIMEOUT,
                }),
                auth: None,
            })
        );
    }

    /// The external listener opened when the broker starts
    fn external_listener(config: &TEdgeConfig) -> Option<config::ExternalMqttConfig> {
        external_mqtt(config, external_address(config)?.1.ok()?)
    }

    #[tokio::test]
    async fn the_external_listener_is_opened_once_its_interface_has_an_address() {
        let state = tempfile::tempdir().unwrap();
        let external = SocketAddr::from(([127, 0, 0, 1], free_port()));
        let config = tedge_config(state.path(), free_port(), free_port());
        let mut broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let is_up = up.clone();
        let listener = config::ExternalMqttConfig {
            listen: external,
            tls: None,
            auth: None,
        };
        broker
            .serve_external_later(listener, move || {
                is_up
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .then_some(external)
            })
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(tokio::net::TcpStream::connect(external).await.is_err());

        up.store(true, std::sync::atomic::Ordering::Relaxed);
        let connected = async {
            while tokio::net::TcpStream::connect(external).await.is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), connected)
            .await
            .expect("the listener is opened");
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn clients_of_a_late_external_listener_may_not_administrate_the_broker() {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;
        let state = tempfile::tempdir().unwrap();
        let (early, late, nats) = (free_port(), free_port(), free_port());
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {nats}\n\
             broker.state.path = \"{}\"\n\
             broker.stream.enable = true\n\
             mqtt.bind.port = {}\n\
             mqtt.external.bind.address = \"127.0.0.1\"\n\
             mqtt.external.bind.port = {early}\n",
            state.path().display(),
            free_port(),
        ));
        let mut broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        let address = SocketAddr::from(([127, 0, 0, 1], late));
        let listener = config::ExternalMqttConfig {
            listen: address,
            tls: None,
            auth: None,
        };
        broker
            .serve_external_later(listener, move || Some(address))
            .unwrap();
        let mut codes = Vec::new();
        for port in [early, late] {
            let mut client = loop {
                match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    Ok(client) => break client,
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                }
            };
            // CONNECT with MQTT 5, a clean start and the client id c
            client
                .write_all(b"\x10\x0e\x00\x04MQTT\x05\x02\x00\x3c\x00\x00\x01c")
                .await
                .unwrap();
            let mut head = [0; 2];
            client.read_exact(&mut head).await.unwrap();
            assert_eq!(head[0], 0x20);
            client
                .read_exact(&mut vec![0; usize::from(head[1])])
                .await
                .unwrap();
            // PUBLISH with QoS 1, the packet id 7 and the response topic r
            let topic = b"$JS/API/STREAM/DELETE/TEDGE";
            let mut body = vec![0, topic.len() as u8];
            body.extend_from_slice(topic);
            body.extend_from_slice(&[0, 7, 4, 0x08, 0, 1, b'r']);
            let mut packet = vec![0x32, body.len() as u8];
            packet.extend(body);
            client.write_all(&packet).await.unwrap();
            client.read_exact(&mut head).await.unwrap();
            assert_eq!(head[0], 0x40);
            let mut ack = vec![0; usize::from(head[1])];
            client.read_exact(&mut ack).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let mut nats = crate::client::Client::connect(&crate::client::ClientOptions {
                url: format!("nats://127.0.0.1:{nats}"),
                ..Default::default()
            })
            .await
            .unwrap();
            let info = nats
                .request(
                    "$JS.API.STREAM.INFO.TEDGE",
                    None,
                    b"",
                    std::time::Duration::from_secs(2),
                )
                .await
                .unwrap();
            let exists = !String::from_utf8_lossy(&info.payload).contains("stream not found");
            codes.push((ack.get(2).copied().unwrap_or(0), exists));
        }
        broker.stop().await.unwrap();
        // 0x87: not authorized
        assert_eq!(codes, [(0x87, true), (0x87, true)]);
    }

    #[tokio::test]
    async fn a_broker_that_waits_for_an_interface_starts_and_stops() {
        let state = tempfile::tempdir().unwrap();
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.state.path = \"{}\"\n\
             broker.stream.enable = false\n\
             mqtt.bind.port = {}\n\
             mqtt.external.bind.port = {}\n\
             mqtt.external.bind.interface = \"no-such-interface0\"\n",
            free_port(),
            state.path().display(),
            free_port(),
            free_port(),
        ));
        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();
        let tasks = broker.mqtt.as_ref().unwrap().1.len();
        assert_eq!(tasks, 2, "the main listener, and the one that waits");
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(10), broker.stop());
        stopped.await.expect("it does not wait forever").unwrap();
    }

    #[test]
    fn the_external_listener_is_served_as_mosquitto_serves_it() {
        let config = TEdgeConfig::load_toml_str("mqtt.external.bind.port = 8883");
        assert_eq!(
            external_listener(&config),
            Some(config::ExternalMqttConfig {
                listen: "0.0.0.0:8883".parse().unwrap(),
                tls: None,
                auth: None,
            })
        );

        let config = TEdgeConfig::load_toml_str(
            "mqtt.external.bind.port = 8883\n\
             mqtt.external.bind.address = \"192.168.1.2\"\n\
             mqtt.external.cert_file = \"/etc/tedge/a.pem\"\n\
             mqtt.external.key_file = \"/etc/tedge/a.key\"\n\
             mqtt.external.ca_path = \"/etc/ssl/certs\"\n",
        );
        assert_eq!(
            external_listener(&config),
            Some(config::ExternalMqttConfig {
                listen: "192.168.1.2:8883".parse().unwrap(),
                tls: Some(config::TlsConfig {
                    cert_file: "/etc/tedge/a.pem".into(),
                    key_file: "/etc/tedge/a.key".into(),
                    ca_file: Some("/etc/ssl/certs".into()),
                    verify: true,
                    verify_and_map: false,
                    timeout: config::DEFAULT_TLS_TIMEOUT,
                }),
                auth: None,
            })
        );
    }

    #[tokio::test]
    async fn mqtt_and_nats_clients_can_connect_over_websockets_set_in_tedge_toml() {
        use futures_util::SinkExt;
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;
        let state = tempfile::tempdir().unwrap();
        let (mqtt_ws, nats_ws) = (free_port(), free_port());
        let config = TEdgeConfig::load_toml_str(&format!(
            "broker.nats.bind.port = {}\n\
             broker.state.path = \"{}\"\n\
             broker.stream.enable = false\n\
             mqtt.bind.port = {}\n\
             broker.mqtt.websocket.bind.port = {mqtt_ws}\n\
             broker.nats.websocket.bind.port = {nats_ws}\n",
            free_port(),
            state.path().display(),
            free_port(),
        ));

        let broker = start_with_tedge_config(&config, &Overrides::default())
            .await
            .unwrap();

        // MQTT, as with mosquitto: any path, subprotocol mqtt
        let mut request = format!("ws://127.0.0.1:{mqtt_ws}/")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
        let (mut ws, response) = tokio_tungstenite::connect_async(request).await.unwrap();
        assert_eq!(
            response.headers().get("Sec-WebSocket-Protocol").unwrap(),
            "mqtt"
        );
        // CONNECT, MQTT 3.1.1, clean session, client id "c"
        let connect = vec![
            0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 4, 2, 0, 60, 0, 1, b'c',
        ];
        ws.send(Message::binary(connect)).await.unwrap();
        let connack = ws.next().await.unwrap().unwrap();
        assert_eq!(connack.into_data().as_ref(), &[0x20, 2, 0, 0]);

        // NATS, with INFO first
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{nats_ws}"))
            .await
            .unwrap();
        let info = ws.next().await.unwrap().unwrap().into_data();
        let info = std::str::from_utf8(&info).unwrap();
        assert!(info.starts_with("INFO {"), "{info}");
        assert!(info.contains(&format!("\"port\":{nats_ws}")), "{info}");
        ws.send(Message::binary(b"CONNECT {}\r\nPING\r\n".to_vec()))
            .await
            .unwrap();
        let pong = ws.next().await.unwrap().unwrap().into_data();
        assert_eq!(pong.as_ref(), b"PONG\r\n");

        broker.stop().await.unwrap();
    }

    #[test]
    fn websocket_listeners_are_off_unless_a_port_is_set() {
        let config = TEdgeConfig::load_toml_str("broker.nats.websocket.cert_file = \"/a.pem\"");
        assert_eq!(nats_websocket(&config), None);
        assert_eq!(mqtt_websocket(&config), None);
    }

    #[test]
    fn websocket_listeners_are_configured_as_the_external_listener() {
        let config = TEdgeConfig::load_toml_str(
            "mqtt.bind.address = \"0.0.0.0\"\n\
             broker.mqtt.websocket.bind.port = 8081\n\
             broker.nats.websocket.bind.port = 8080\n\
             broker.nats.websocket.cert_file = \"/etc/tedge/a.pem\"\n\
             broker.nats.websocket.key_file = \"/etc/tedge/a.key\"\n\
             broker.nats.websocket.ca_path = \"/etc/ssl/certs\"\n\
             broker.nats.websocket.allowed_origins = \"https://example.com\"\n",
        );
        assert_eq!(
            mqtt_websocket(&config),
            Some(config::WebsocketConfig::plain(
                "0.0.0.0:8081".parse().unwrap()
            ))
        );
        assert_eq!(
            nats_websocket(&config),
            Some(config::WebsocketConfig {
                tls: Some(config::TlsConfig {
                    cert_file: "/etc/tedge/a.pem".into(),
                    key_file: "/etc/tedge/a.key".into(),
                    ca_file: Some("/etc/ssl/certs".into()),
                    verify: true,
                    verify_and_map: false,
                    timeout: config::DEFAULT_TLS_TIMEOUT,
                }),
                allowed_origins: vec!["https://example.com".into()],
                ..config::WebsocketConfig::plain("127.0.0.1:8080".parse().unwrap())
            })
        );
    }

    #[test]
    fn websocket_listeners_with_incomplete_settings_are_not_served() {
        for settings in [
            "broker.nats.websocket.bind.port = 8080\nbroker.nats.websocket.cert_file = \"/a.pem\"",
            "broker.nats.websocket.bind.port = 8080\nbroker.nats.websocket.ca_path = \"/etc/ssl/certs\"",
            "broker.nats.websocket.bind.port = 8080\nbroker.nats.websocket.allowed_origins = \"example.com\"",
        ] {
            let config = TEdgeConfig::load_toml_str(settings);
            assert_eq!(nats_websocket(&config), None, "{settings}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_external_listener_is_bound_to_the_address_of_its_interface() {
        let loopback = nix::ifaddrs::getifaddrs()
            .unwrap()
            .find(|i| {
                i.address
                    .and_then(|a| a.as_sockaddr_in().map(|v4| v4.ip().is_loopback()))
                    .unwrap_or(false)
            })
            .expect("a loopback interface")
            .interface_name;
        let config = TEdgeConfig::load_toml_str(&format!(
            "mqtt.external.bind.port = 8883\n\
             mqtt.external.bind.interface = \"{loopback}\"\n"
        ));
        let listen = external_listener(&config).unwrap().listen;

        assert!(listen.ip().is_loopback(), "{listen}");
        assert_eq!(listen.port(), 8883);

        // As mosquitto, an address that is not the interface's is refused
        for (address, expected) in [("127.0.0.1", Some("127.0.0.1:8883")), ("0.0.0.0", None)] {
            let config = TEdgeConfig::load_toml_str(&format!(
                "mqtt.external.bind.port = 8883\n\
                 mqtt.external.bind.address = \"{address}\"\n\
                 mqtt.external.bind.interface = \"{loopback}\"\n"
            ));
            assert_eq!(
                external_listener(&config).map(|external| external.listen),
                expected.map(|e| e.parse().unwrap())
            );
        }
    }

    #[test]
    fn the_external_listener_is_not_served_when_it_would_be_less_restricted_than_with_mosquitto() {
        let no_external = TEdgeConfig::load_toml_str("mqtt.external.bind.address = \"0.0.0.0\"");
        let interface = TEdgeConfig::load_toml_str(
            "mqtt.external.bind.port = 8883\nmqtt.external.bind.interface = \"no-such-interface0\"",
        );
        let ca_without_tls = TEdgeConfig::load_toml_str(
            "mqtt.external.bind.port = 8883\nmqtt.external.ca_path = \"/etc/ssl/certs\"",
        );
        let cert_without_key = TEdgeConfig::load_toml_str(
            "mqtt.external.bind.port = 8883\nmqtt.external.cert_file = \"/etc/tedge/a.pem\"",
        );

        for config in [no_external, interface, ca_without_tls, cert_without_key] {
            assert_eq!(external_listener(&config), None);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_broker_stops_on_sigquit_but_not_on_sighup() {
        let signals = TerminationSignals::listen().unwrap();
        let mut stopped = tokio::spawn(signals.wait(None));
        let kill = |signal: &str| {
            std::process::Command::new("kill")
                .args([signal, &std::process::id().to_string()])
                .status()
                .unwrap()
        };

        assert!(kill("-HUP").success());
        let hangup =
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut stopped).await;
        assert!(hangup.is_err(), "the broker stopped on SIGHUP");

        assert!(kill("-QUIT").success());
        tokio::time::timeout(std::time::Duration::from_secs(5), stopped)
            .await
            .expect("the broker did not stop on SIGQUIT")
            .unwrap();
    }

    #[test]
    fn tedge_toml_configures_one_leafnode_remote() {
        let config = TEdgeConfig::load_toml_str(
            "broker.leaf.url = \"tls://hub.example.com:7422\"\n\
             broker.leaf.credentials_file = \"/etc/tedge/leaf.creds\"\n\
             broker.leaf.jetstream_domain = \"device01\"\n\
             broker.leaf.tls.ca_file = \"/etc/ssl/hub.pem\"\n\
             broker.leaf.name = \"device01-broker\"\n\
             broker.leaf.imports = [\"te.device.main.>\"]\n\
             broker.leaf.deny_exports = [\"c8y.>\"]\n",
        );

        let leaf = leaf_from_tedge_config(&config).unwrap();

        assert_eq!(leaf.domain.as_deref(), Some("device01"));
        assert_eq!(leaf.name.as_deref(), Some("device01-broker"));
        assert_eq!(
            leaf.remotes,
            vec![leaf::config::RemoteConfig {
                urls: vec!["tls://hub.example.com:7422".into()],
                credentials: Some("/etc/tedge/leaf.creds".into()),
                tls: Some(leaf::config::RemoteTls {
                    ca_file: Some("/etc/ssl/hub.pem".into()),
                    ..leaf::config::RemoteTls::default()
                }),
                imports: Some(vec!["te.device.main.>".into()]),
                deny_imports: vec![],
                deny_exports: vec!["c8y.>".into()],
            }]
        );
    }

    #[test]
    fn a_leaf_has_the_name_of_the_device_and_imports_nothing_by_default() {
        let config = TEdgeConfig::load_toml_str(
            "device.id = \"device01\"\nbroker.leaf.url = \"nats://hub:7422\"",
        );
        let leaf = leaf_from_tedge_config(&config).unwrap();
        assert_eq!(leaf.name.as_deref(), Some("device01"));
        assert_eq!(leaf.remotes[0].imports, Some(vec![]));

        // Without a certificate or with an odd device id: named after its store
        for id in ["", "device.id = \"device 01\"\n"] {
            let config = format!("{id}broker.leaf.url = \"nats://hub:7422\"");
            let config = TEdgeConfig::load_toml_str(&config);
            assert_eq!(leaf_from_tedge_config(&config).unwrap().name, None);
        }
    }

    #[test]
    fn without_a_leaf_url_there_is_no_remote() {
        let config = TEdgeConfig::load_toml_str("broker.enable = true");
        assert!(!leaf_from_tedge_config(&config).unwrap().is_active());

        let plain = TEdgeConfig::load_toml_str("broker.leaf.url = \"nats://hub:7422\"");
        assert_eq!(leaf_from_tedge_config(&plain).unwrap().remotes[0].tls, None);

        for invalid in [
            "broker.leaf.url = \"http://hub\"",
            "broker.leaf.jetstream_domain = \"a.b\"",
            "broker.leaf.url = \"nats://hub\"\nbroker.leaf.tls.cert_file = \"/a.pem\"",
            "broker.leaf.url = \"nats://hub\"\nbroker.leaf.name = \"a b\"",
            "broker.leaf.url = \"nats://hub\"\nbroker.leaf.imports = [\"te/#\"]",
            "broker.leaf.url = \"nats://hub\"\nbroker.leaf.deny_exports = [\"a..b\"]",
        ] {
            let config = TEdgeConfig::load_toml_str(invalid);
            assert!(
                leaf_from_tedge_config(&config).is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[test]
    fn a_configuration_file_with_leafnodes_does_not_warn_about_them() {
        let config = Config::parse(
            "jetstream { store_dir: /tmp/js, domain: dev1 }\n\
             leafnodes { remotes: [ { url: \"nats://hub:7422\" } ] }\n\
             cluster { name: c }\n",
        )
        .unwrap();
        assert_eq!(config.0.ignored, vec!["cluster".to_string()]);
        assert_eq!(config.1.domain.as_deref(), Some("dev1"));
        assert_eq!(config.1.remotes.len(), 1);
    }

    #[test]
    fn other_errors_are_not_reported_as_a_port_in_use() {
        let err = anyhow::anyhow!("Invalid broker configuration");
        assert!(!is_port_in_use(&err));
    }
}
