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

pub async fn run(opt: BrokerOpt) -> anyhow::Result<()> {
    log_init("tedge-broker", &opt.common.log_args, &opt.common.config_dir)?;

    let mut config = match &opt.config {
        Some(path) => Config::from_file(path).await?,
        None => Config(BrokerConfig::default()),
    };
    if let Some(listen) = opt.listen {
        config.0.listen = listen;
    }
    let broker = start(config).await?;
    wait_for_termination().await?;
    broker.stop().await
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

    #[test]
    fn the_local_broker_accepts_messages_as_large_as_mqtt_allows() {
        let local = Config::local(
            "127.0.0.1:4222".parse().unwrap(),
            "127.0.0.1:1883".parse().unwrap(),
            "/tmp/broker".into(),
        );
        assert_eq!(local.0.max_payload, 268_435_455);
    }
}
