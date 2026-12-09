//! Experimental message broker speaking the NATS client protocol
//!
//! This is a feasibility spike: core NATS (publish/subscribe, wildcards,
//! queue groups, request/reply, headers, no-responders) and JetStream
//! (streams, consumers, key/value), and MQTT 3.1.1 on the same subjects.
//! TLS, users, tokens and permissions follow nats-server.

pub mod client;
mod conf;
mod config;
mod jetstream;
mod mqtt;
mod protocol;
mod security;
mod server;
pub mod store;
mod sublist;

use anyhow::Context;
use camino::Utf8PathBuf;
use config::BrokerConfig;
use std::net::SocketAddr;
use std::sync::Arc;
use tedge_config::cli::CommonArgs;
use tedge_config::log_init;
use tedge_config::TEdgeConfig;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[derive(Debug, clap::Parser)]
#[clap(
    name = "tedge-broker",
    version = clap::crate_version!(),
    about = "Experimental message broker speaking the NATS client protocol and MQTT 3.1.1"
)]
pub struct BrokerOpt {
    /// nats-server style configuration file (`listen`, `host`, `port`,
    /// `server_name`, `max_payload`, and `jetstream` and `mqtt` blocks)
    #[clap(short = 'c', long = "config")]
    pub config: Option<Utf8PathBuf>,

    /// Address to listen on for NATS clients, overriding the configuration file
    #[clap(long)]
    pub listen: Option<SocketAddr>,

    #[command(flatten)]
    pub common: CommonArgs,
}

/// The exit status when a port the broker needs is in use: systemd does not
/// restart the service on it (`RestartPreventExitStatus=255`), since a restart
/// cannot free the port
pub const EXIT_PORT_IN_USE: i32 = 255;

pub async fn run(opt: BrokerOpt) -> anyhow::Result<()> {
    log_init("tedge-broker", &opt.common.log_args, &opt.common.config_dir)?;

    let broker = match &opt.config {
        Some(path) => {
            let mut config = Config::from_file(path).await?;
            if let Some(listen) = opt.listen {
                config.0.listen = listen;
            }
            start(config).await
        }
        // Without a configuration file, the broker is configured by tedge.toml, as in `tedge run all`
        None => {
            let tedge_config = TEdgeConfig::load(&opt.common.config_dir).await?;
            start_with_tedge_config(&tedge_config, opt.listen).await
        }
    }
    .map_err(exit_if_port_in_use)?;
    wait_for_termination().await?;
    broker.stop().await
}

/// Starts the broker as configured in tedge.toml: by `broker.config_file`, or
/// else by the `broker.*` and `mqtt.bind.*` settings, creating the TEDGE stream.
/// `listen` overrides the address for NATS clients.
pub async fn start_with_tedge_config(
    config: &TEdgeConfig,
    listen: Option<SocketAddr>,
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
    if let Some(listen) = listen {
        broker_config.0.listen = listen;
    }
    let nats_address = broker_config.0.listen;
    tracing::info!("Starting tedge-broker");
    let broker = start(broker_config).await.map_err(|err| {
        let in_use = is_port_in_use(&err);
        let err = err.context("starting tedge-broker");
        if in_use {
            err.context(format!(
                "Another broker, such as mosquitto, is using the port. Stop it, or move tedge-broker \
to free ports with mqtt.bind.port (MQTT, now {}) and broker.nats.bind.port (NATS, now {}), \
or set broker.enable to false to use the other broker",
                config.mqtt.bind.port, config.broker.nats.bind.port
            ))
        } else {
            err
        }
    })?;
    // With a configuration file, its owner manages the streams.
    if local && config.broker.stream.enable {
        if let Err(err) = ensure_stream(config, nats_address).await {
            warn!("Cannot set up the TEDGE stream; tedge nats replay will not work: {err:#}");
        }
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
    if let Some(port) = config.mqtt.external.bind.port.or_none() {
        warn!(
            "mqtt.external.bind.port is set to {port}, but tedge-broker does not serve the external MQTT listener \
(mqtt.external.*): clients such as child devices cannot connect on that port. Use mosquitto (broker.enable false) \
if they need it"
        );
    }
}

/// Whether the broker failed to start because a port it needs is in use
pub fn is_port_in_use(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
    })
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

/// The broker's configuration
#[derive(Debug)]
pub struct Config(BrokerConfig);

impl Config {
    /// Reads a nats-server style configuration file
    pub async fn from_file(path: &camino::Utf8Path) -> anyhow::Result<Config> {
        let config = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read broker configuration {path}"))?
            .parse::<BrokerConfig>()
            .with_context(|| format!("Invalid broker configuration {path}"))?;
        Ok(Config(config))
    }

    /// A broker for the local thin-edge.io components: NATS and MQTT on the
    /// given addresses, without authentication, with JetStream and the MQTT
    /// state stored in `store_dir`, accepting messages as large as MQTT allows
    pub fn local(nats: SocketAddr, mqtt: SocketAddr, store_dir: Utf8PathBuf) -> Config {
        Config(BrokerConfig {
            listen: nats,
            max_payload: config::MQTT_MAX_PAYLOAD,
            jetstream: Some(config::JetStreamConfig {
                store_dir,
                ..config::JetStreamConfig::default()
            }),
            mqtt: Some(config::MqttConfig {
                listen: mqtt,
                tls: None,
                auth: None,
            }),
            ..BrokerConfig::default()
        })
    }
}

/// A running broker; see [start]
pub struct RunningBroker {
    shutdown: CancellationToken,
    broker: Arc<server::Broker>,
    serve: tokio::task::JoinHandle<()>,
    mqtt: Option<(Arc<mqtt::Mqtt>, tokio::task::JoinHandle<()>)>,
    engine: Option<std::thread::JoinHandle<()>>,
}

/// Binds the listeners and starts serving clients
pub async fn start(config: Config) -> anyhow::Result<RunningBroker> {
    let config = config.0;
    for key in &config.ignored {
        warn!("Ignoring unsupported configuration: {key}");
    }
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("Failed to listen on {}", config.listen))?;
    let mqtt_listener = match config.mqtt.as_ref().map(|m| m.listen) {
        Some(addr) => Some(
            TcpListener::bind(addr)
                .await
                .with_context(|| format!("Failed to listen for MQTT on {addr}"))?,
        ),
        None => None,
    };
    let shutdown = CancellationToken::new();
    let js_config = config.jetstream.clone();
    let tls = config
        .tls
        .as_ref()
        .map(security::Tls::load)
        .transpose()
        .context("Invalid tls configuration")?;
    let auth = security::Authenticator::new(
        config.auth.as_ref(),
        config.no_auth_user.as_deref(),
        tls.as_ref().is_some_and(|t| t.map_to_user),
    )
    .context("Invalid authorization configuration")?;
    let mqtt_security = match &config.mqtt {
        Some(mqtt) => {
            let tls = mqtt
                .tls
                .as_ref()
                .map(security::Tls::load)
                .transpose()
                .context("Invalid mqtt.tls configuration")?;
            let auth = security::Authenticator::new(
                mqtt.auth.as_ref().or(config.auth.as_ref()),
                config.no_auth_user.as_deref(),
                tls.as_ref().is_some_and(|t| t.map_to_user),
            )
            .context("Invalid mqtt.authorization configuration")?;
            Some((tls, auth))
        }
        None => None,
    };
    let broker = server::Broker::with_security(config, tls, auth);
    let engine = match js_config {
        Some(js_config) => {
            let router: Arc<dyn jetstream::Router> = broker.clone();
            let (js, thread) = jetstream::JetStream::start(js_config, router)
                .context("Failed to start JetStream")?;
            broker.set_jetstream(js);
            Some(thread)
        }
        None => None,
    };
    let serve = tokio::spawn(broker.clone().serve(listener, shutdown.clone()));
    // With JetStream, MQTT state is saved next to the streams, and synced as they are.
    let mqtt_state = js_store_dir(&broker).map(|dir| mqtt::Persistence {
        dir,
        sync_always: broker
            .config
            .jetstream
            .as_ref()
            .is_some_and(|js| js.sync_interval.is_none()),
    });
    let mqtt_autosave = broker
        .config
        .jetstream
        .as_ref()
        .and_then(|js| js.sync_interval)
        .unwrap_or(std::time::Duration::from_secs(1));
    let mqtt = mqtt_listener
        .zip(mqtt_security)
        .map(|(listener, (tls, auth))| {
            let mqtt = mqtt::Mqtt::new(broker.clone(), mqtt_state, mqtt_autosave, tls, auth);
            let task = tokio::spawn(mqtt.clone().serve(listener, shutdown.clone()));
            (mqtt, task)
        });

    Ok(RunningBroker {
        shutdown,
        broker,
        serve,
        mqtt,
        engine,
    })
}

impl RunningBroker {
    /// Stops serving clients and saves the broker's state
    pub async fn stop(self) -> anyhow::Result<()> {
        self.shutdown.cancel();
        self.serve.await.context("Broker task failed")?;
        if let Some((mqtt, task)) = self.mqtt {
            task.await.context("MQTT task failed")?;
            mqtt.shutdown().await;
        }
        if let (Some(js), Some(thread)) = (self.broker.jetstream(), self.engine) {
            js.shutdown();
            tokio::task::spawn_blocking(move || thread.join())
                .await
                .context("JetStream shutdown failed")?
                .map_err(|_| anyhow::anyhow!("JetStream engine panicked"))?;
        }
        Ok(())
    }
}

/// The JetStream store directory, created if needed
fn js_store_dir(broker: &server::Broker) -> Option<Utf8PathBuf> {
    let dir = broker.config.jetstream.as_ref()?.store_dir.clone();
    match std::fs::create_dir_all(&dir) {
        Ok(()) => Some(dir),
        Err(e) => {
            warn!("Cannot create {dir}; MQTT state will not be saved: {e}");
            None
        }
    }
}

async fn wait_for_termination() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::signal;
        use tokio::signal::unix::SignalKind;
        let mut term = signal(SignalKind::terminate()).context("Failed to listen for SIGTERM")?;
        let mut int = signal(SignalKind::interrupt()).context("Failed to listen for SIGINT")?;
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .context("Failed to listen for Ctrl-C")?;
    Ok(())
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
    fn nats_listens_on_the_loopback_interface_by_default() {
        let config = TEdgeConfig::load_toml_str("mqtt.bind.address = \"0.0.0.0\"");
        assert_eq!(
            config.broker.nats.bind.address,
            std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST)
        );
    }

    #[tokio::test]
    async fn the_broker_listens_on_the_ports_set_in_tedge_toml() {
        let state = tempfile::tempdir().unwrap();
        let (nats, mqtt) = (free_port(), free_port());
        let config = tedge_config(state.path(), nats, mqtt);

        let broker = start_with_tedge_config(&config, None).await.unwrap();

        tokio::net::TcpStream::connect(("127.0.0.1", nats))
            .await
            .unwrap();
        tokio::net::TcpStream::connect(("127.0.0.1", mqtt))
            .await
            .unwrap();
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_port_in_use_is_reported_as_such() {
        let state = tempfile::tempdir().unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mqtt = taken.local_addr().unwrap().port();
        let config = tedge_config(state.path(), free_port(), mqtt);

        let Err(err) = start_with_tedge_config(&config, None).await else {
            panic!("the broker started on a port in use");
        };

        assert!(is_port_in_use(&err), "unexpected error: {err:?}");
        assert!(
            format!("{err:#}").contains("Another broker"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn other_errors_are_not_reported_as_a_port_in_use() {
        let err = anyhow::anyhow!("Invalid broker configuration");
        assert!(!is_port_in_use(&err));
    }
}
