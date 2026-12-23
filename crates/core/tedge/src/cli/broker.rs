//! `tedge broker`: which MQTT broker serves the device, and switching between
//! mosquitto and tedge-broker without losing the retained messages.
//!
//! The retained messages are the device's state: entity registrations, twin
//! data, capabilities, health. Child devices and other external clients
//! publish them once, so a switch that starts the new broker empty would lose
//! them. `tedge broker use` reads them from the current broker, saves them to a
//! file, switches the services, and publishes them again on the new broker.

mod listener;

use crate::cli::common::is_run_all_active;
use crate::cli::common::is_service_in_use;
use crate::cli::common::mqtt_broker_service;
use crate::cli::common::RUN_ALL_SERVICE;
use crate::cli::common::TEDGE_BROKER_SERVICE;
use crate::cli::log::MaybeFancy;
use crate::command::BuildCommand;
use crate::command::Command;
use anyhow::bail;
use anyhow::Context;
use base64::prelude::*;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use mqtt_channel::MqttMessage;
use mqtt_channel::QoS;
use mqtt_channel::SinkExt;
use mqtt_channel::Topic;
use mqtt_channel::TopicFilter;
use serde::Deserialize;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tedge_config::models::SecondsOrHumanTime;
use tedge_config::TEdgeConfig;
use tedge_system_services::service_manager;
use tedge_system_services::SystemService;
use tedge_system_services::SystemServiceManager;

const MOSQUITTO_SERVICE: &str = "mosquitto";

/// Services of thin-edge.io components that connect to the local broker,
/// restarted after a switch when they are running. Mappers of cloud profiles
/// are added from tedge.toml.
const CLIENT_SERVICES: &[&str] = &[
    "tedge-agent",
    "tedge-mapper-c8y",
    "tedge-mapper-az",
    "tedge-mapper-aws",
    "tedge-mapper-collectd",
    "tedge-mapper-local",
    "c8y-firmware-plugin",
    "tedge-watchdog",
];

#[derive(clap::Subcommand, Debug)]
pub enum TEdgeBrokerCli {
    /// Show which MQTT broker serves this device
    Status,

    /// Switch the local MQTT broker between mosquitto and tedge-broker
    ///
    /// The retained messages of the current broker (entity registrations,
    /// twin data, capabilities, ...) are saved to a file and published again
    /// on the new broker, then the running thin-edge.io services are restarted.
    /// Persistent sessions (messages queued for offline clients) are not moved.
    Use {
        /// The broker to use
        broker: BrokerName,

        /// Where to save the retained messages of the current broker
        /// [default: <data.path>/broker-retained-<time>.jsonl]
        #[clap(long)]
        backup: Option<Utf8PathBuf>,

        /// The longest time to wait for the retained messages of the current broker
        #[clap(long, default_value = "30s")]
        timeout: SecondsOrHumanTime,
    },

    /// Publish retained messages saved by `tedge broker use` on the current broker
    RestoreRetained {
        /// The file written by `tedge broker use`
        file: Utf8PathBuf,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrokerName {
    TedgeBroker,
    Mosquitto,
}

impl BrokerName {
    fn service(self) -> &'static str {
        match self {
            BrokerName::TedgeBroker => TEDGE_BROKER_SERVICE,
            BrokerName::Mosquitto => MOSQUITTO_SERVICE,
        }
    }

    fn other(self) -> BrokerName {
        match self {
            BrokerName::TedgeBroker => BrokerName::Mosquitto,
            BrokerName::Mosquitto => BrokerName::TedgeBroker,
        }
    }
}

#[async_trait::async_trait]
impl BuildCommand for TEdgeBrokerCli {
    async fn build_command(
        self,
        config: &TEdgeConfig,
    ) -> Result<Box<dyn Command>, crate::ConfigError> {
        let service_manager = service_manager(config.root_dir())?;
        let mqtt = MqttTarget::from_config(config);
        Ok(match self {
            TEdgeBrokerCli::Status => BrokerStatusCmd { service_manager }.into_boxed(),
            TEdgeBrokerCli::Use {
                broker,
                backup,
                timeout,
            } => BrokerUseCmd {
                service_manager,
                mqtt,
                broker,
                backup: backup.unwrap_or_else(|| default_backup_path(config.data.path.as_ref())),
                timeout: timeout.duration(),
            }
            .into_boxed(),
            TEdgeBrokerCli::RestoreRetained { file } => {
                RestoreRetainedCmd { mqtt, file }.into_boxed()
            }
        })
    }
}

fn default_backup_path(data_dir: &Utf8Path) -> Utf8PathBuf {
    let now = time::OffsetDateTime::now_utc();
    data_dir.join(format!(
        "broker-retained-{:04}{:02}{:02}T{:02}{:02}{:02}Z.jsonl",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    ))
}

/// How to reach the local broker, as `tedge mqtt` does
#[derive(Clone)]
struct MqttTarget {
    host: String,
    port: u16,
    auth: tedge_config::TEdgeMqttClientAuthConfig,
}

impl MqttTarget {
    fn from_config(config: &TEdgeConfig) -> Self {
        MqttTarget {
            host: config.mqtt.client.host.clone(),
            port: config.mqtt.client.port.into(),
            auth: config.mqtt_client_auth_config(),
        }
    }

    fn config(&self, client: &str) -> anyhow::Result<mqtt_channel::Config> {
        let mut config = mqtt_channel::Config::default()
            .with_host(self.host.clone())
            .with_port(self.port)
            .with_session_prefix(format!("tedge-broker-{client}-{}", std::process::id()))
            .with_clean_session(true)
            .with_max_packet_size(super::mqtt::MAX_PACKET_SIZE)
            .with_connection_timeout(Some(Duration::from_secs(10)));
        config.with_client_auth(self.auth.clone().try_into()?)?;
        Ok(config)
    }
}

// --- tedge broker status

struct BrokerStatusCmd {
    service_manager: Arc<dyn SystemServiceManager>,
}

#[async_trait::async_trait]
impl Command for BrokerStatusCmd {
    fn description(&self) -> String {
        "show which MQTT broker serves this device".into()
    }

    async fn execute(&self, config: TEdgeConfig) -> Result<(), MaybeFancy<anyhow::Error>> {
        let manager = &*self.service_manager;
        let broker = match mqtt_broker_service(manager, &config).await {
            None => format!(
                "tedge-broker, inside `tedge run all` ({RUN_ALL_SERVICE} service, broker.enable)"
            ),
            Some(service) => format!("{service} ({} service)", service),
        };
        println!("MQTT broker: {broker}");
        for service in [MOSQUITTO_SERVICE, TEDGE_BROKER_SERVICE, RUN_ALL_SERVICE] {
            println!("  {service:<14} {}", service_state(manager, service).await);
        }
        println!(
            "MQTT: {}:{} (mqtt.bind.*), bridge: {}",
            config.mqtt.bind.address,
            config.mqtt.bind.port,
            if config.mqtt.bridge.built_in {
                "built-in"
            } else {
                "mosquitto"
            }
        );
        Ok(())
    }
}

async fn service_state(manager: &dyn SystemServiceManager, name: &str) -> String {
    let service = SystemService::new(name);
    let active = match manager.is_service_running(service).await {
        Ok(true) => "active",
        Ok(false) => "inactive",
        Err(_) => "unknown",
    };
    let enabled = match manager.is_service_enabled(service).await {
        Ok(true) => "enabled",
        Ok(false) => "disabled",
        Err(_) => "unknown",
    };
    format!("{active}, {enabled}")
}

// --- tedge broker use

struct BrokerUseCmd {
    service_manager: Arc<dyn SystemServiceManager>,
    mqtt: MqttTarget,
    broker: BrokerName,
    backup: Utf8PathBuf,
    timeout: Duration,
}

#[async_trait::async_trait]
impl Command for BrokerUseCmd {
    fn description(&self) -> String {
        format!("switch the MQTT broker to {}", self.broker.service())
    }

    async fn execute(&self, config: TEdgeConfig) -> Result<(), MaybeFancy<anyhow::Error>> {
        Ok(self.run(&config).await?)
    }
}

impl BrokerUseCmd {
    async fn run(&self, config: &TEdgeConfig) -> anyhow::Result<()> {
        let manager = &*self.service_manager;
        let target = self.broker;
        let previous = target.other();
        let Some(current) = mqtt_broker_service(manager, config).await else {
            bail!(
                "The broker runs inside `tedge run all` (broker.enable). \
                To use a broker service instead: tedge config set broker.enable false"
            );
        };

        check_can_use(manager, config, target).await?;

        let target_service = SystemService::new(target.service());
        if current == target.service() {
            // mosquitto's configuration may have changed since the switch, as on a
            // device where tedge-broker replaced mosquitto under its name
            let changed = match target {
                BrokerName::TedgeBroker => take_over_client_port(config).await?,
                BrokerName::Mosquitto => false,
            };
            let running = manager.is_service_running(target_service).await?;
            match (running, changed) {
                (true, false) => {
                    eprintln!("{} is already the MQTT broker", target.service());
                    return Ok(());
                }
                (true, true) => {
                    eprintln!("Restarting {}", target.service());
                    manager.restart_service(target_service).await?;
                }
                (false, _) => {
                    eprintln!("Starting {}", target.service());
                    manager.enable_service(target_service).await?;
                    manager.start_service(target_service).await?;
                }
            }
            return wait_until_reachable(&self.mqtt, BROKER_START_TIMEOUT)
                .await
                .with_context(|| {
                    format!(
                        "{} does not accept connections from thin-edge.io's clients. See its logs: journalctl -u {}",
                        target.service(),
                        target.service()
                    )
                });
        }

        // 0. tedge-broker serves the port the clients connect to, taking over
        //    mosquitto's listener for them if needed. Before anything stops.
        if target == BrokerName::TedgeBroker {
            take_over_client_port(config).await?;
        }

        // 1. The retained messages of the current broker
        let retained = match read_retained(&self.mqtt, self.timeout).await {
            Ok(retained) => retained,
            Err(err) => {
                eprintln!(
                    "Warning: could not read the retained messages of {current}, so none are carried over: {err:#}"
                );
                Vec::new()
            }
        };
        save_retained(&self.backup, &retained).await?;
        eprintln!(
            "Saved {} retained messages of {current} to {}",
            retained.len(),
            self.backup
        );

        // 2. The services, switched back if the clients cannot reach the new broker
        switch_services(manager, previous, target).await?;
        if let Err(err) = wait_until_reachable(&self.mqtt, BROKER_START_TIMEOUT).await {
            eprintln!(
                "{} does not accept connections from thin-edge.io's clients ({}:{}); \
                switching back to {}",
                target.service(),
                self.mqtt.host,
                self.mqtt.port,
                previous.service()
            );
            let _ = switch_services(manager, target, previous).await;
            return Err(err.context(format!(
                "{} is still the MQTT broker. See the logs of {}: journalctl -u {}",
                previous.service(),
                target.service(),
                target.service()
            )));
        }
        eprintln!("{} is now the MQTT broker", target.service());

        // 3. The retained messages, on the new broker
        publish_retained(&self.mqtt, &retained)
            .await
            .with_context(|| {
                format!(
                    "Failed to publish the retained messages on {}. They are saved in {}: \
                    publish them with `tedge broker restore-retained {}`",
                    target.service(),
                    self.backup,
                    self.backup
                )
            })?;
        eprintln!(
            "Published the {} retained messages on {}",
            retained.len(),
            target.service()
        );

        // 4. The clients, so that they reconnect and subscribe on the new broker
        restart_clients(manager, config).await;
        Ok(())
    }
}

/// The longest time a broker may take to accept connections after it was started
const BROKER_START_TIMEOUT: Duration = Duration::from_secs(20);

/// Makes tedge-broker serve the port thin-edge.io's clients connect to: as it is,
/// or by taking over mosquitto's listener on that port, from copies of its
/// certificate, key and password file that the user of system.toml can read.
/// Fails, with what to set, if neither works. Whether tedge.toml was changed.
async fn take_over_client_port(config: &TEdgeConfig) -> anyhow::Result<bool> {
    let config_dir = config.root_dir().to_owned();
    let dir = config_dir.join("device-local-certs").join("tedge-broker");
    let mosquitto = listener::read_mosquitto_listeners(&config_dir);
    let listener = match listener::check_client_port(config, &mosquitto, &dir)
        .context("tedge-broker would not serve thin-edge.io's MQTT clients")?
    {
        listener::ClientPort::Served => return Ok(false),
        listener::ClientPort::Import(listener) => listener,
    };
    let plan = listener::import_plan(&listener, &dir);
    eprintln!(
        "Serving mosquitto's listener on port {} ({}) from tedge.toml, with copies of its files in {dir}",
        listener.port, listener.file
    );
    let system = tedge_config::SystemConfig::try_new(&config_dir)
        .with_context(|| format!("reading the user and group in {config_dir}/system.toml"))?;
    let owner = match (
        nix::unistd::User::from_name(&system.user)?,
        nix::unistd::Group::from_name(&system.group)?,
    ) {
        (Some(user), Some(group)) => Some((user.uid, group.gid)),
        _ => bail!(
            "the user {:?} or group {:?} of system.toml does not exist",
            system.user,
            system.group
        ),
    };
    listener::copy_listener_files(&plan, &dir, owner)
        .context("copying the files of mosquitto's listener (run as root)")?;
    let settings = plan
        .settings
        .iter()
        .map(|(key, value)| {
            let key: tedge_config::tedge_toml::WritableKey = key.parse()?;
            anyhow::Ok((key, value.clone()))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    TEdgeConfig::load(&config_dir)
        .await?
        .update_toml(&|dto, _| {
            for (key, value) in &settings {
                match value {
                    Some(value) => dto.try_update_str(key, value)?,
                    None => dto.try_unset_key(key)?,
                }
            }
            Ok(())
        })
        .await?;
    for (key, value) in &plan.settings {
        if let Some(value) = value {
            eprintln!("  {key} = {value}");
        }
    }
    Ok(true)
}

/// Waits until the broker accepts a connection, as thin-edge.io's clients connect
async fn wait_until_reachable(mqtt: &MqttTarget, timeout: Duration) -> anyhow::Result<()> {
    let config = mqtt.config("check")?.with_connection_timeout(Some(timeout));
    let connection = mqtt_channel::Connection::new(&config)
        .await
        .with_context(|| format!("connecting to {}:{}", mqtt.host, mqtt.port))?;
    connection.close().await;
    Ok(())
}

async fn check_can_use(
    manager: &dyn SystemServiceManager,
    config: &TEdgeConfig,
    target: BrokerName,
) -> anyhow::Result<()> {
    match target {
        BrokerName::TedgeBroker => {
            if !config.mqtt.bridge.built_in {
                bail!(
                    "tedge-broker does not support the mosquitto bridge (mqtt.bridge.built_in = false).\n\
                    Use the built-in bridge first: tedge config set mqtt.bridge.built_in true && tedge reconnect <cloud>"
                );
            }
        }
        BrokerName::Mosquitto => {
            if !manager.has_executable("mosquitto").await {
                bail!("mosquitto is not installed");
            }
        }
    }
    Ok(())
}

/// Stops and disables the previous broker, and enables and starts the new one.
/// If the new one fails to start, the previous one is started again.
async fn switch_services(
    manager: &dyn SystemServiceManager,
    previous: BrokerName,
    target: BrokerName,
) -> anyhow::Result<()> {
    let previous_service = SystemService::new(previous.service());
    let target_service = SystemService::new(target.service());
    let previous_was_in_use = is_service_in_use(manager, previous_service).await;
    if previous_was_in_use {
        eprintln!("Stopping {}", previous.service());
        manager.stop_service(previous_service).await?;
        manager.disable_service(previous_service).await?;
    }
    eprintln!("Starting {}", target.service());
    let started = async {
        manager.enable_service(target_service).await?;
        manager.start_service(target_service).await
    }
    .await;
    if let Err(err) = started {
        if previous_was_in_use {
            eprintln!(
                "{} failed to start; starting {} again",
                target.service(),
                previous.service()
            );
            let _ = manager.disable_service(target_service).await;
            let _ = manager.stop_service(target_service).await;
            let _ = manager.enable_service(previous_service).await;
            let _ = manager.start_service(previous_service).await;
        }
        return Err(
            anyhow::Error::new(err).context(format!("Failed to start {}", target.service()))
        );
    }
    Ok(())
}

/// Restarts the running thin-edge.io services that use the broker
async fn restart_clients(manager: &dyn SystemServiceManager, config: &TEdgeConfig) {
    let mut services: Vec<SystemService<'_>> = Vec::new();
    if is_run_all_active(manager).await {
        services.push(SystemService::new(RUN_ALL_SERVICE));
    } else {
        services.extend(CLIENT_SERVICES.iter().map(|name| SystemService::new(name)));
        for profile in config.c8y_keys().flatten() {
            services.push(SystemService {
                name: "tedge-mapper-c8y",
                profile: Some(profile),
            });
        }
        for profile in config.az_keys().flatten() {
            services.push(SystemService {
                name: "tedge-mapper-az",
                profile: Some(profile),
            });
        }
        for profile in config.aws_keys().flatten() {
            services.push(SystemService {
                name: "tedge-mapper-aws",
                profile: Some(profile),
            });
        }
    }
    for service in services {
        if matches!(manager.is_service_running(service).await, Ok(true)) {
            eprintln!("Restarting {service}");
            if let Err(err) = manager.restart_service(service).await {
                eprintln!("Warning: failed to restart {service}: {err}");
            }
        }
    }
}

/// A retained message, as saved in the backup file (one JSON object per line)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RetainedMessage {
    topic: String,
    /// The payload, base64 encoded
    payload: String,
    qos: u8,
}

impl RetainedMessage {
    fn from_mqtt(message: &MqttMessage) -> Self {
        RetainedMessage {
            topic: message.topic.name.clone(),
            payload: BASE64_STANDARD.encode(message.payload_bytes()),
            qos: message.qos as u8,
        }
    }

    fn to_mqtt(&self) -> anyhow::Result<MqttMessage> {
        let topic =
            Topic::new(&self.topic).with_context(|| format!("invalid topic {:?}", self.topic))?;
        let payload = BASE64_STANDARD
            .decode(&self.payload)
            .with_context(|| format!("invalid payload for {:?}", self.topic))?;
        let qos = match self.qos {
            0 => QoS::AtMostOnce,
            2 => QoS::ExactlyOnce,
            _ => QoS::AtLeastOnce,
        };
        Ok(MqttMessage::new(&topic, payload)
            .with_qos(qos)
            .with_retain())
    }
}

/// Reads every retained message of the broker: they are delivered with the
/// retain flag when subscribing, and the broker has sent them all once none
/// has arrived for a moment (live messages, without the flag, are ignored)
async fn read_retained(
    mqtt: &MqttTarget,
    timeout: Duration,
) -> anyhow::Result<Vec<RetainedMessage>> {
    const QUIET: Duration = Duration::from_millis(1500);
    let config = mqtt
        .config("read")?
        .with_subscriptions(TopicFilter::with_qos("#", QoS::AtLeastOnce)?)
        // The client drops QoS 0 messages when its queue is full, and a broker
        // sends all its retained messages at once: none may be lost here
        .with_queue_capacity(1_000_000);
    let mut connection = mqtt_channel::Connection::new(&config)
        .await
        .context("connecting to the current broker")?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut retained = std::collections::BTreeMap::new();
    let mut complete = false;
    loop {
        let wait = QUIET.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        match tokio::time::timeout(wait, connection.received.next()).await {
            Ok(Some(message)) if message.retain => {
                let message = RetainedMessage::from_mqtt(&message);
                // An empty retained message clears the topic: nothing to keep
                if message.payload.is_empty() {
                    retained.remove(&message.topic);
                } else {
                    retained.insert(message.topic.clone(), message);
                }
            }
            Ok(Some(_live)) => {}
            Ok(None) => bail!("the current broker closed the connection"),
            Err(_elapsed) => {
                complete = tokio::time::Instant::now() < deadline;
                break;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
    }
    connection.close().await;
    if !complete {
        bail!(
            "retained messages kept arriving for {}s; raise --timeout",
            timeout.as_secs()
        );
    }
    Ok(retained.into_values().collect())
}

async fn publish_retained(mqtt: &MqttTarget, messages: &[RetainedMessage]) -> anyhow::Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let mqtt_messages = messages
        .iter()
        .map(RetainedMessage::to_mqtt)
        .collect::<anyhow::Result<Vec<_>>>()?;
    // The new broker has just started: give it time to accept connections
    let config = mqtt
        .config("restore")?
        .with_connection_timeout(Some(Duration::from_secs(30)));
    let mut connection = mqtt_channel::Connection::new(&config)
        .await
        .context("connecting to the new broker")?;
    for message in mqtt_messages {
        connection.published.send(message).await?;
    }
    // Waits until every message is acknowledged (QoS 1 and 2) or sent (QoS 0)
    connection.close().await;
    Ok(())
}

async fn save_retained(path: &Utf8Path, messages: &[RetainedMessage]) -> anyhow::Result<()> {
    let mut text = String::new();
    for message in messages {
        text.push_str(&serde_json::to_string(message)?);
        text.push('\n');
    }
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("creating {dir}"))?;
    }
    tokio::fs::write(path, text)
        .await
        .with_context(|| format!("saving the retained messages to {path}"))
}

async fn load_retained(path: &Utf8Path) -> anyhow::Result<Vec<RetainedMessage>> {
    let text = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("reading {path}"))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(n, line)| {
            serde_json::from_str(line).with_context(|| format!("{path}, line {}", n + 1))
        })
        .collect()
}

// --- tedge broker restore-retained

struct RestoreRetainedCmd {
    mqtt: MqttTarget,
    file: Utf8PathBuf,
}

#[async_trait::async_trait]
impl Command for RestoreRetainedCmd {
    fn description(&self) -> String {
        format!("publish the retained messages saved in {}", self.file)
    }

    async fn execute(&self, _: TEdgeConfig) -> Result<(), MaybeFancy<anyhow::Error>> {
        let messages = load_retained(&self.file).await?;
        publish_retained(&self.mqtt, &messages).await?;
        eprintln!("Published {} retained messages", messages.len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::common::test_service_manager::RecordingServiceManager;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    async fn broker(dir: &Utf8Path) -> (tedge_broker::RunningBroker, MqttTarget) {
        let mqtt_port = free_port();
        std::fs::create_dir_all(dir).unwrap();
        let conf = dir.join("broker.conf");
        std::fs::write(
            &conf,
            format!(
                "listen: 127.0.0.1:{}\nmqtt {{\n  listen: 127.0.0.1:{mqtt_port}\n}}\n",
                free_port()
            ),
        )
        .unwrap();
        let config = tedge_broker::Config::from_file(&conf).await.unwrap();
        let running = tedge_broker::start(config).await.unwrap();
        let target = MqttTarget {
            host: "127.0.0.1".into(),
            port: mqtt_port,
            auth: Default::default(),
        };
        (running, target)
    }

    fn message(topic: &str, payload: &[u8], qos: u8) -> RetainedMessage {
        RetainedMessage {
            topic: topic.into(),
            payload: BASE64_STANDARD.encode(payload),
            qos,
        }
    }

    #[tokio::test]
    async fn retained_messages_move_from_one_broker_to_another() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (old, old_mqtt) = broker(&dir.join("old")).await;
        let (new, new_mqtt) = broker(&dir.join("new")).await;

        let state = vec![
            message("te/device/child1//", br#"{"@type":"child-device"}"#, 1),
            message("te/device/child1///twin/name", b"\"Child 1\"", 1),
            message("te/device/main///cmd/restart", b"{}", 0),
            // not valid UTF-8: kept as is
            message("te/device/child1///twin/raw", &[0xff, 0x00, 0x01], 1),
        ];
        publish_retained(&old_mqtt, &state).await.unwrap();

        let read = read_retained(&old_mqtt, Duration::from_secs(10))
            .await
            .unwrap();
        let mut expected = state.clone();
        expected.sort_by(|a, b| a.topic.cmp(&b.topic));
        assert_eq!(read, expected);

        let backup = dir.join("backup.jsonl");
        save_retained(&backup, &read).await.unwrap();
        let loaded = load_retained(&backup).await.unwrap();
        assert_eq!(loaded, read);

        publish_retained(&new_mqtt, &loaded).await.unwrap();
        assert_eq!(
            read_retained(&new_mqtt, Duration::from_secs(10))
                .await
                .unwrap(),
            expected
        );

        old.stop().await.unwrap();
        new.stop().await.unwrap();
    }

    #[tokio::test]
    async fn an_empty_broker_has_no_retained_messages() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (running, mqtt) = broker(dir).await;
        assert_eq!(
            read_retained(&mqtt, Duration::from_secs(10)).await.unwrap(),
            vec![]
        );
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn reading_retained_messages_of_a_broker_that_is_not_there_fails() {
        let mqtt = MqttTarget {
            host: "127.0.0.1".into(),
            port: free_port(),
            auth: Default::default(),
        };
        assert!(read_retained(&mqtt, Duration::from_secs(2)).await.is_err());
    }

    #[tokio::test]
    async fn switching_stops_the_previous_broker_and_starts_the_new_one() {
        let manager = RecordingServiceManager::with_active(&["mosquitto"]);
        switch_services(&manager, BrokerName::Mosquitto, BrokerName::TedgeBroker)
            .await
            .unwrap();
        assert_eq!(
            manager.actions(),
            [
                "stop mosquitto",
                "disable mosquitto",
                "enable tedge-broker",
                "start tedge-broker"
            ]
        );
    }

    #[tokio::test]
    async fn a_previous_broker_that_is_not_in_use_is_left_alone() {
        let manager = RecordingServiceManager::with_active(&[]);
        switch_services(&manager, BrokerName::TedgeBroker, BrokerName::Mosquitto)
            .await
            .unwrap();
        assert_eq!(manager.actions(), ["enable mosquitto", "start mosquitto"]);
    }

    #[test]
    fn a_backup_line_is_json_with_a_base64_payload() {
        let line = serde_json::to_string(&message("a/b", b"hi", 1)).unwrap();
        assert_eq!(line, r#"{"topic":"a/b","payload":"aGk=","qos":1}"#);
    }
}
