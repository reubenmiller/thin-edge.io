//! tedge-broker: the thin-edge.io message broker, usable in place of mosquitto
//!
//! It serves MQTT 3.1, 3.1.1 and 5, core NATS (publish/subscribe, wildcards,
//! queue groups, request/reply, headers, no-responders) and JetStream
//! (streams, consumers, key/value) on the same subjects.
//! TLS, users, tokens, NKEYs, accounts and permissions follow nats-server.
//!
//! The broker itself depends on nothing of thin-edge.io and runs on every
//! platform tokio supports, Windows included. What makes it a thin-edge.io
//! service (tedge.toml, the command line, the health status, the system user)
//! is in [service] and the modules only it uses, behind the `service` feature.

mod auth;
pub mod client;
mod conf;
mod config;
mod files;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;
#[cfg(feature = "service")]
pub mod health;
#[cfg(feature = "service")]
mod interface;
mod jetstream;
mod leaf;
mod mqtt;
mod pages;
pub use pages::release_startup_pages;
#[cfg(all(feature = "service", unix))]
mod privileges;
mod protocol;
mod runtime_dir;
mod security;
mod server;
#[cfg(feature = "service")]
mod service;
#[cfg(feature = "service")]
pub use service::*;
pub mod store;
mod sublist;
mod websocket;

use anyhow::Context;
use camino::Utf8PathBuf;
use config::BrokerConfig;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

/// Whether the broker failed to start because a port it needs is in use
pub fn is_port_in_use(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// The broker's configuration
#[derive(Debug)]
pub struct Config(BrokerConfig, leaf::LeafConfig);

impl Config {
    /// Reads a nats-server style configuration file
    pub async fn from_file(path: &camino::Utf8Path) -> anyhow::Result<Config> {
        let text = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read broker configuration {path}"))?;
        Config::parse(&text).with_context(|| format!("Invalid broker configuration {path}"))
    }

    fn parse(text: &str) -> anyhow::Result<Config> {
        let mut config = text.parse::<BrokerConfig>()?;
        let leaf = leaf::LeafConfig::from_conf(text)?;
        // Read here rather than by BrokerConfig
        config
            .ignored
            .retain(|key| key != "leafnodes" && key != "leaf" && key != "jetstream.domain");
        Ok(Config(config, leaf))
    }

    /// A broker for the local thin-edge.io components: NATS and MQTT on the
    /// given addresses, without authentication, with JetStream and the MQTT
    /// state stored in `store_dir`, accepting messages as large as MQTT allows
    pub fn local(nats: SocketAddr, mqtt: SocketAddr, store_dir: Utf8PathBuf) -> Config {
        Config(
            BrokerConfig {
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
                    external: None,
                    local_listener: None,
                    websocket: None,
                    max_keepalive: None,
                    max_queued_messages: None,
                    max_queued_bytes: None,
                    message_log: None,
                }),
                ..BrokerConfig::default()
            },
            leaf::LeafConfig::default(),
        )
    }
}

/// A running broker; see [start]
pub struct RunningBroker {
    shutdown: CancellationToken,
    broker: Arc<server::Broker>,
    serve: tokio::task::JoinHandle<()>,
    mqtt: Option<(Arc<mqtt::Mqtt>, Vec<tokio::task::JoinHandle<()>>)>,
    websockets: Vec<tokio::task::JoinHandle<()>>,
    engine: Option<std::thread::JoinHandle<()>>,
    leaf: Vec<tokio::task::JoinHandle<()>>,
    #[cfg(feature = "service")]
    health: Option<health::HealthResponder>,
}

/// Binds the listeners and starts serving clients
pub async fn start(config: Config) -> anyhow::Result<RunningBroker> {
    let Config(config, leaf_config) = config;
    for key in config.ignored.iter().chain(&leaf_config.ignored) {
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
    // As mosquitto's extra listeners: no credentials, only a client certificate
    // when a CA is configured. They share the sessions and retained messages of
    // the main listener
    let mut extra_listeners = Vec::new();
    if let Some(mqtt) = config.mqtt.as_ref() {
        for (listener, what) in [
            (&mqtt.external, "external MQTT clients (mqtt.external.*)"),
            (
                &mqtt.local_listener,
                "MQTT clients (broker.mqtt.listener.*)",
            ),
        ] {
            let Some(listener) = listener else { continue };
            let tls = listener
                .tls
                .as_ref()
                .map(security::Tls::load)
                .transpose()
                .with_context(|| format!("Invalid TLS configuration for {what}"))?;
            let bound = TcpListener::bind(listener.listen)
                .await
                .with_context(|| format!("Failed to listen for {what} on {}", listener.listen))?;
            extra_listeners.push((bound, tls, listener.auth.clone(), what));
        }
    }
    let bind_websocket = |ws: Option<&config::WebsocketConfig>, what: &'static str| {
        let ws = ws.cloned();
        async move {
            let Some(ws) = ws else {
                return anyhow::Ok(None);
            };
            let listener = TcpListener::bind(ws.listen).await.with_context(|| {
                format!(
                    "Failed to listen for {what} clients over websockets on {}",
                    ws.listen
                )
            })?;
            let tls = ws
                .tls
                .as_ref()
                .map(security::Tls::load)
                .transpose()
                .with_context(|| {
                    format!("Invalid TLS configuration of the {what} websocket listener")
                })?;
            Ok(Some((ws, listener, tls)))
        }
    };
    let nats_websocket = bind_websocket(config.websocket.as_ref(), "NATS").await?;
    let mqtt_websocket = bind_websocket(
        config.mqtt.as_ref().and_then(|m| m.websocket.as_ref()),
        "MQTT",
    )
    .await?;
    let shutdown = CancellationToken::new();
    let js_config = config.jetstream.clone();
    let tls = config
        .tls
        .as_ref()
        .map(security::Tls::load)
        .transpose()
        .context("Invalid tls configuration")?;
    let accounts =
        auth::account::Accounts::new(&config).context("Invalid accounts configuration")?;
    // As mosquitto's extra listeners: only the users of their password file, or anyone
    let extra_listeners = extra_listeners
        .into_iter()
        .map(|(bound, tls, auth, what)| {
            let auth = security::Authenticator::new(
                auth.as_ref(),
                None,
                false,
                &accounts,
                security::Scope::MqttOwn,
            )
            .with_context(|| format!("Invalid password file for {what}"))?;
            anyhow::Ok((bound, tls, auth, what))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let auth = security::Authenticator::new(
        config.auth.as_ref(),
        config.no_auth_user.as_deref(),
        tls.as_ref().is_some_and(|t| t.map_to_user),
        &accounts,
        security::Scope::Nats,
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
            let scope = match mqtt.auth {
                Some(_) => security::Scope::MqttOwn,
                None => security::Scope::Mqtt,
            };
            let auth = security::Authenticator::new(
                mqtt.auth.as_ref().or(config.auth.as_ref()),
                config.no_auth_user.as_deref(),
                tls.as_ref().is_some_and(|t| t.map_to_user),
                &accounts,
                scope,
            )
            .context("Invalid mqtt.authorization configuration")?;
            Some((tls, auth))
        }
        None => None,
    };
    let local_js = js_config.is_some();
    if leaf_config.domain.is_some() && !local_js {
        warn!("A JetStream domain is set, but JetStream is not enabled: the domain has no effect");
    }
    let broker = server::Broker::with_security(config, tls, auth);
    // Before any client connects, so every subscription is announced to the hubs
    let leaf = leaf_config.is_active().then(|| {
        let leaf = leaf::Leaf::new(leaf_config, local_js, || broker.next_client_id());
        broker.set_leaf(leaf.clone());
        leaf
    });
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
    match broker.config.jetstream.as_ref() {
        Some(js) => match js.sync_interval {
            None => info!(
                "Storing in {}, synced to disk before each acknowledgement",
                js.store_dir
            ),
            Some(interval) => info!(
                "Storing in {}, synced to disk every {interval:?}",
                js.store_dir
            ),
        },
        None => warn!("No JetStream: MQTT sessions and retained messages are kept in memory only"),
    }
    // With JetStream, MQTT state is saved next to the streams, and synced as they are.
    let mqtt_state = js_store_dir(&broker).map(|dir| mqtt::Persistence {
        recent: recent_dir(broker.config.jetstream.as_ref(), &dir),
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
        .unwrap_or(config::DEFAULT_SYNC_INTERVAL);
    let mqtt = mqtt_listener
        .zip(mqtt_security)
        .map(|(listener, (tls, auth))| {
            let mqtt = mqtt::Mqtt::new(broker.clone(), mqtt_state, mqtt_autosave, tls, auth);
            let mut tasks = vec![tokio::spawn(mqtt.clone().serve(listener, shutdown.clone()))];
            for (listener, tls, auth, _) in extra_listeners {
                tasks.push(tokio::spawn(mqtt.clone().serve_external(
                    listener,
                    tls,
                    auth,
                    shutdown.clone(),
                )));
            }
            (mqtt, tasks)
        });
    let mut websockets = Vec::new();
    let mqtt_front = mqtt.as_ref().map(|(mqtt, _)| mqtt.clone());
    if let Some((ws, listener, tls)) = nats_websocket {
        let protocols = websocket::Protocols::Nats {
            mqtt: mqtt_front.clone(),
        };
        let ws = websocket::Listener::new(ws, tls, broker.clone(), protocols)?;
        websockets.push(tokio::spawn(ws.serve(listener, shutdown.clone())));
    }
    if let (Some((ws, listener, tls)), Some(mqtt)) = (mqtt_websocket, mqtt_front) {
        let protocols = websocket::Protocols::Mqtt(mqtt);
        let ws = websocket::Listener::new(ws, tls, broker.clone(), protocols)?;
        websockets.push(tokio::spawn(ws.serve(listener, shutdown.clone())));
    }

    let leaf = leaf
        .map(|leaf| leaf.start(broker.clone(), shutdown.clone()))
        .unwrap_or_default();

    Ok(RunningBroker {
        shutdown,
        broker,
        serve,
        mqtt,
        websockets,
        engine,
        leaf,
        #[cfg(feature = "service")]
        health: None,
    })
}

impl RunningBroker {
    #[cfg(feature = "service")]
    /// Registers the broker as a service of the device, publishes its health
    /// status, and answers health checks until it is stopped, as the other
    /// thin-edge.io services do. Without MQTT, there is no status to keep.
    pub fn publish_health(&mut self, health: health::ServiceHealth) {
        let Some((mqtt, _)) = &self.mqtt else {
            return;
        };
        if self.health.is_some() {
            warn!("The health status of tedge-broker is already published");
            return;
        }
        self.health = Some(health::HealthResponder::start(mqtt.clone(), health));
    }

    /// Completes if the broker can do its work no longer, with the reason: the
    /// process should stop it and end with that error, so that the service
    /// manager starts it again
    pub async fn failed(&self) -> anyhow::Error {
        match self.broker.jetstream() {
            Some(js) => js.failed().cancelled().await,
            None => std::future::pending().await,
        }
        anyhow::anyhow!("tedge-broker cannot store messages any more: its JetStream engine failed")
    }

    /// Stops serving clients and saves the broker's state
    pub async fn stop(self) -> anyhow::Result<()> {
        // While the clients are still connected, to tell them
        #[cfg(feature = "service")]
        if let Some(health) = self.health {
            health.stop().await;
        }
        self.shutdown.cancel();
        self.serve.await.context("Broker task failed")?;
        for task in self.websockets {
            task.await.context("Websocket task failed")?;
        }
        for task in self.leaf {
            task.await.context("Leafnode task failed")?;
        }
        if let Some((mqtt, tasks)) = self.mqtt {
            for task in tasks {
                task.await.context("MQTT task failed")?;
            }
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

/// The directory in RAM for the MQTT records that need not reach the disk
/// before the next sync, if there is one
fn recent_dir(
    config: Option<&config::JetStreamConfig>,
    state: &camino::Utf8Path,
) -> Option<Utf8PathBuf> {
    let config = config.filter(|js| js.sync_interval.is_some())?;
    let runtime = config.runtime_dir.as_ref()?;
    match runtime_dir::open(runtime, state) {
        Ok(dir) => {
            info!("Keeping MQTT messages in {dir} until the next sync, to spare the disk");
            Some(dir)
        }
        Err(e) => {
            info!("Writing every queued and retained MQTT message to disk: {e:#}");
            None
        }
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
