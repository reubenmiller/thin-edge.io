//! `tedge broker`: which MQTT broker serves the device, and switching between
//! mosquitto and tedge-broker without losing the retained messages.
//!
//! The retained messages are the device's state: entity registrations, twin
//! data, capabilities, health. Child devices and other external clients
//! publish them once, so a switch that starts the new broker empty would lose
//! them. `tedge broker use` reads them from the current broker, saves them to a
//! file, switches the services, and publishes them again on the new broker.

mod access;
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
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tedge_config::models::SecondsOrHumanTime;
use tedge_config::TEdgeConfig;
use tedge_system_services::service_manager;
use tedge_system_services::SystemService;
use tedge_system_services::SystemServiceManager;
use tokio::signal::unix::SignalKind;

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

        /// Switch to tedge-broker even if clients can then do more than with mosquitto,
        /// as some of its restrictions (passwords, ACLs, plugins, ...) are not carried over
        #[clap(long)]
        allow_wider_access: bool,

        /// Switch even if the current broker has retained messages that it does not send,
        /// which are not carried over then
        #[clap(long)]
        allow_missing_retained: bool,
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
                allow_wider_access,
                allow_missing_retained,
            } => BrokerUseCmd {
                service_manager,
                mqtt,
                broker,
                backup: backup.unwrap_or_else(|| default_backup_path(config.data.path.as_ref())),
                data_dir: config.data.path.clone().into(),
                timeout: timeout.duration(),
                start_timeout: Duration::from_secs(20),
                allow_wider_access,
                allow_missing_retained,
                mosquitto_conf: "/etc/mosquitto/mosquitto.conf".into(),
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
#[derive(Debug, Clone)]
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
    data_dir: Utf8PathBuf,
    timeout: Duration,
    /// The longest time a broker may take to accept connections after it was started
    start_timeout: Duration,
    allow_wider_access: bool,
    allow_missing_retained: bool,
    mosquitto_conf: Utf8PathBuf,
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

/// Prints a message, also when the terminal is gone, where `eprintln!` panics
fn say(message: impl std::fmt::Display) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{message}");
}

impl BrokerUseCmd {
    async fn run(&self, config: &TEdgeConfig) -> anyhow::Result<()> {
        let manager = &*self.service_manager;
        let target = self.broker;
        let Some(current) = mqtt_broker_service(manager, config).await else {
            bail!(
                "The broker runs inside `tedge run all` (broker.enable). \
                To use a broker service instead: tedge config set broker.enable false"
            );
        };

        check_can_use(manager, config, target).await?;
        // tedge-broker serves the port the clients connect to, taking over mosquitto's
        // listener for them if needed, and restricts them as mosquitto does
        let listener = match target {
            BrokerName::TedgeBroker => self.plan_listener(config)?,
            BrokerName::Mosquitto => None,
        };
        if current == target.service() {
            return self.use_again(config, listener).await;
        }

        // 1. The retained messages of the current broker
        let running = manager
            .is_service_running(SystemService::new(current))
            .await;
        let mut known = true;
        let retained = match read_retained(&self.mqtt, self.timeout).await {
            Ok(Retained { messages, missing }) => {
                if missing > 0 {
                    let lost = missing_messages(current, messages.len(), missing);
                    if !self.allow_missing_retained {
                        bail!("Nothing was changed: {lost}\nTo switch without them: --allow-missing-retained");
                    }
                    say(format!("Warning: {lost}"));
                    known = false;
                }
                messages
            }
            Err(err) if !matches!(running, Ok(false)) => {
                return Err(err.context(format!(
                "Nothing was changed: the retained messages of {current} would be lost, as they \
                    cannot be read. To switch without them, stop {current} first"
            )))
            }
            Err(err) => {
                say(format!(
                    "Warning: {current} is not running, so its retained messages are not carried over: {err:#}"
                ));
                known = false;
                Vec::new()
            }
        };
        save_retained(&self.backup, &retained).await?;
        say(format!(
            "Saved {} retained messages of {current} to {}",
            retained.len(),
            self.backup
        ));
        // For the switch back: see [Self::had]
        let last = self.last_retained(current);
        if known {
            save_retained(&last, &retained).await?;
        } else if last.exists() {
            std::fs::remove_file(&last).with_context(|| format!("removing the outdated {last}"))?;
        }
        let had = self.had(config).await;

        // 2. The settings, the services and the retained messages: all of it, or the
        //    device is as before. Ctrl-C, or a terminal that goes away, must not leave it
        //    without a broker: these signals are ignored from here on.
        for signal in [
            SignalKind::interrupt(),
            SignalKind::terminate(),
            SignalKind::hangup(),
        ] {
            let _ = tokio::signal::unix::signal(signal);
        }
        let result = match &listener {
            Some(plan) => apply_listener(config, plan).await,
            None => Ok(()),
        };
        if let Err(err) = result {
            self.restore_listener(config).await;
            return Err(err.context(format!("{current} is still the MQTT broker")));
        }
        let switched = async {
            self.switch(&retained, known, had).await?;
            self.start_at_boot().await
        };
        if let Err(err) = switched.await {
            say(format!("Error: {err:#}"));
            if listener.is_some() {
                self.restore_listener(config).await;
            }
            return Err(err.context(self.switch_back(&retained).await));
        }
        say(format!(
            "{} is now the MQTT broker, with {} retained messages",
            target.service(),
            retained.len()
        ));

        // 3. The clients, so that they reconnect and subscribe on the new broker
        restart_clients(manager, config).await;
        Ok(())
    }

    /// What to change so that tedge-broker serves the clients: see [listener::check_client_port].
    /// Fails if clients could then do more than with mosquitto.
    fn plan_listener(
        &self,
        config: &TEdgeConfig,
    ) -> anyhow::Result<Option<listener::ImportedListener>> {
        let files = access::read_files(&self.mosquitto_conf, config.root_dir())?;
        let current = listener::current_listener(config);
        if let Some(file) = config.broker.config_file.or_none() {
            // The listeners and the users are those of the file: the choice of its author
            let lost = access::lost_restrictions(&files, &listener::served(config, &current));
            if !lost.is_empty() {
                say(format!(
                    "Warning: mosquitto restricts access with the settings below. Check that {file} \
                    (broker.config_file) does too:\n{}",
                    lines(&lost)
                ));
            }
            return Ok(None);
        }
        let dir = managed_dir(config);
        let listeners = listener::mosquitto_listeners(&files);
        let plan = match listener::check_client_port(config, &listeners, &dir)
            .context("tedge-broker would not serve thin-edge.io's MQTT clients")?
        {
            listener::ClientPort::Served => None,
            listener::ClientPort::Import(listener) => {
                say(format!(
                    "Serving mosquitto's listener on port {} ({}) from tedge.toml, with copies of its files in {dir}",
                    listener.port, listener.file
                ));
                Some(listener::import_plan(&listener, &dir))
            }
        };
        let served = listener::served(config, plan.as_ref().map_or(&current, |p| &p.settings));
        let lost = access::lost_restrictions(&files, &served);
        if !lost.is_empty() {
            let refuse = !self.allow_wider_access && lost.iter().any(|l| !l.asked_for);
            let lost = format!(
                "Clients could do more with tedge-broker than with mosquitto, which restricts them with:\n{}",
                lines(&lost)
            );
            if refuse {
                bail!("{lost}\nNothing was changed. To go on regardless: --allow-wider-access");
            }
            say(format!("Warning: {lost}"));
        }
        for line in access::dropped_listeners(&files, &served) {
            say(format!(
                "Warning: tedge-broker does not serve this listener of mosquitto: {line}"
            ));
        }
        Ok(plan)
    }

    /// For the broker in use already: mosquitto's configuration may have changed
    /// since the switch, as on a device where tedge-broker replaced mosquitto under
    /// its name
    async fn use_again(
        &self,
        config: &TEdgeConfig,
        listener: Option<listener::ImportedListener>,
    ) -> anyhow::Result<()> {
        let manager = &*self.service_manager;
        let name = self.broker.service();
        let service = SystemService::new(name);
        let running = manager.is_service_running(service).await?;
        if running && listener.is_none() {
            say(format!("{name} is already the MQTT broker"));
            return self.start_at_boot_too().await;
        }
        let start = async {
            if let Some(plan) = &listener {
                apply_listener(config, plan).await?;
            }
            if running {
                say(format!("Restarting {name}"));
                manager.restart_service(service).await?;
            } else {
                say(format!("Starting {name}"));
                manager.start_service(service).await?;
            }
            wait_until_reachable(&self.mqtt, self.start_timeout).await
        };
        let result = start.await;
        if result.is_err() && listener.is_some() {
            self.restore_listener(config).await;
            if running {
                manager.restart_service(service).await?;
            }
        }
        result.with_context(|| not_serving(name))?;
        self.start_at_boot_too().await
    }

    /// The broker in use may have been started by hand only
    async fn start_at_boot_too(&self) -> anyhow::Result<()> {
        let manager = &*self.service_manager;
        let (target, previous) = (self.broker.service(), self.broker.other().service());
        let enabled = |name| manager.is_service_enabled(SystemService::new(name));
        if matches!(
            (enabled(target).await, enabled(previous).await),
            (Ok(true), Ok(false))
        ) {
            return Ok(());
        }
        if self.start_at_boot().await? {
            say(format!("{target}, not {previous}, is started at boot"));
        }
        Ok(())
    }

    /// Stops the previous broker, starts the new one, and publishes the retained
    /// messages on it. If they are `known` to be all that the previous one had, the
    /// new one is not to have others of those it `had` when it was last used.
    async fn switch(
        &self,
        retained: &[RetainedMessage],
        known: bool,
        had: Option<Vec<RetainedMessage>>,
    ) -> anyhow::Result<()> {
        let manager = &*self.service_manager;
        let (target, previous) = (self.broker.service(), self.broker.other().service());
        let target_service = SystemService::new(target);
        let previous_service = SystemService::new(previous);
        if is_service_in_use(manager, previous_service).await {
            say(format!("Stopping {previous}"));
            let stopped = manager.stop_service(previous_service).await;
            // Some init systems fail to stop a service that is not running
            if !matches!(
                manager.is_service_running(previous_service).await,
                Ok(false)
            ) {
                stopped.with_context(|| format!("Failed to stop {previous}"))?;
            }
        }
        // Otherwise the new broker cannot start, and the other one would pass for it
        wait_until_free(&self.mqtt).await?;
        say(format!("Starting {target}"));
        manager
            .start_service(target_service)
            .await
            .with_context(|| format!("Failed to start {target}"))?;
        wait_until_reachable(&self.mqtt, self.start_timeout)
            .await
            .with_context(|| not_serving(target))?;
        // It keeps these from now on, even if this switch fails
        let mut last = had.clone().unwrap_or_default();
        last.extend(
            retained
                .iter()
                .filter(|m| !last.contains(m))
                .cloned()
                .collect::<Vec<_>>(),
        );
        save_retained(&self.last_retained(target), &last).await?;
        if let Some(had) = had.as_ref().filter(|_| known) {
            self.clear_outdated(retained, had)
                .await
                .with_context(|| format!("Failed to clear old retained messages on {target}"))?;
        }
        let newer = changed_by_clients(&self.mqtt, retained, had.as_deref())
            .await
            .with_context(|| format!("Failed to read the retained messages of {target}"))?;
        if !newer.is_empty() {
            say(format!(
                "Kept {} retained messages that clients changed on {target} already",
                newer.len()
            ));
        }
        let retained: Vec<_> = retained
            .iter()
            .filter(|m| !newer.contains(&m.topic))
            .cloned()
            .collect();
        publish_retained(&self.mqtt, &retained)
            .await
            .with_context(|| format!("Failed to publish the retained messages on {target}"))
    }

    /// Where to keep what a broker had when this command last switched away from it, and
    /// what this command published on it since
    fn last_retained(&self, broker: &str) -> Utf8PathBuf {
        self.data_dir.join(format!("last-retained-{broker}.jsonl"))
    }

    /// The retained messages that the new broker has before it is started, maybe several
    /// for a topic. None if they are not known.
    async fn had(&self, config: &TEdgeConfig) -> Option<Vec<RetainedMessage>> {
        let target = self.broker.service();
        let last = self.last_retained(target);
        if last.exists() {
            let had = load_retained(&last).await;
            return had
                .inspect_err(|err| {
                    say(format!(
                        "Warning: {target} may still have retained messages of when it was last used: {err:#}"
                    ))
                })
                .ok();
        }
        // It has none if it was never used
        let state: &Utf8Path = config.broker.state.path.as_ref();
        let never_used = self.broker == BrokerName::TedgeBroker
            && config.broker.config_file.or_none().is_none()
            && match std::fs::read_dir(state) {
                Ok(mut files) => files.next().is_none(),
                Err(err) => err.kind() == std::io::ErrorKind::NotFound,
            };
        never_used.then(Vec::new)
    }

    /// Clears the retained messages that the new broker `had` already when it was last
    /// used, and the previous one has no more: cleared alarms and removed child devices
    /// would come back otherwise. Others are of clients that are quicker to connect to
    /// the new broker than this command: these stay
    async fn clear_outdated(
        &self,
        retained: &[RetainedMessage],
        had: &[RetainedMessage],
    ) -> anyhow::Result<()> {
        let target = self.broker.service();
        let topics: HashSet<_> = retained.iter().map(|m| &m.topic).collect();
        let mut old = payloads(had.iter().filter(|m| !topics.contains(&m.topic)));
        if old.is_empty() {
            return Ok(());
        }
        let connection = mqtt_channel::Connection::new(&self.mqtt.config("clear")?).await?;
        let mut cleared = 0;
        let topics: Vec<_> = old.keys().copied().collect();
        // Each one as soon as it is read, as a client may publish a new one any time
        let mut clear = |message: &MqttMessage| {
            let was = old.remove(message.topic.name.as_str());
            let is = RetainedMessage::from_mqtt(message).payload;
            if was.as_ref().is_some_and(|was| was.contains(&is.as_str())) {
                let empty = MqttMessage::new(&message.topic, "").with_retain();
                let empty = empty.with_qos(QoS::AtLeastOnce);
                cleared += usize::from(connection.published.unbounded_send(empty).is_ok());
            }
            was.is_some()
        };
        receive_topics(&self.mqtt, &topics, &mut clear).await?;
        connection.close().await;
        if cleared > 0 {
            say(format!(
                "Cleared {cleared} retained messages that {target} still had of when it was last used"
            ));
        }
        Ok(())
    }

    /// Makes the new broker the one that starts at boot; returns whether the
    /// other one no longer does
    async fn start_at_boot(&self) -> anyhow::Result<bool> {
        let manager = &*self.service_manager;
        let (target, previous) = (self.broker.service(), self.broker.other().service());
        let previous_service = SystemService::new(previous);
        manager
            .enable_service(SystemService::new(target))
            .await
            .with_context(|| format!("Failed to enable {target}"))?;
        // It is an alias of the new one, or a second broker that somebody wants.
        // Disabling an alias disables the service, and systemd loses its process
        if matches!(manager.is_service_running(previous_service).await, Ok(true)) {
            say(format!(
                "{previous} is running too, or is another name of {target}: not changing whether it starts at boot"
            ));
            return Ok(false);
        }
        if let Err(err) = manager.disable_service(previous_service).await {
            // rc-update of OpenRC fails for a service that is not enabled
            match manager.is_service_enabled(previous_service).await {
                Ok(false) => {}
                Ok(true) => {
                    return Err(err).with_context(|| format!("Failed to disable {previous}"))
                }
                Err(_) => say(format!(
                    "Warning: failed to disable {previous}: {err}. Make sure that it does not start at boot"
                )),
            }
        }
        Ok(true)
    }

    /// Makes the previous broker the one of the device again, with the retained
    /// messages, after [Self::switch] failed. Says how it went.
    async fn switch_back(&self, retained: &[RetainedMessage]) -> String {
        let manager = &*self.service_manager;
        let (target, previous) = (self.broker.service(), self.broker.other().service());
        let target_service = SystemService::new(target);
        let previous_service = SystemService::new(previous);
        say(format!("Switching back to {previous}"));
        // A failure here does not matter: what counts is that the previous broker works
        let _ = manager.stop_service(target_service).await;
        let _ = manager.disable_service(target_service).await;
        let _ = manager.enable_service(previous_service).await;
        let start = async {
            // Nor is a failure to start one that never stopped
            let started = manager.start_service(previous_service).await;
            if !matches!(manager.is_service_running(previous_service).await, Ok(true)) {
                started?;
            }
            wait_until_reachable(&self.mqtt, self.start_timeout).await?;
            // It may keep them in memory only
            publish_retained(&self.mqtt, retained).await
        };
        let backup = &self.backup;
        match start.await {
            Ok(()) => format!(
                "{previous} is the MQTT broker again, with its {} retained messages (also saved in {backup})",
                retained.len()
            ),
            Err(err) => format!(
                "Switching back to {previous} failed too ({err:#}). Start it, then publish its retained messages with: \
                tedge broker restore-retained {backup}"
            ),
        }
    }

    /// Sets broker.mqtt.listener.* in tedge.toml as they were in `config`
    async fn restore_listener(&self, config: &TEdgeConfig) {
        if let Err(err) = set_listener(config, &listener::current_listener(config)).await {
            say(format!(
                "Warning: could not restore broker.mqtt.listener.* in tedge.toml: {err:#}"
            ));
        }
    }
}

/// The payloads of each topic
fn payloads<'a>(
    messages: impl Iterator<Item = &'a RetainedMessage>,
) -> HashMap<&'a str, HashSet<&'a str>> {
    let mut payloads = HashMap::<_, HashSet<_>>::new();
    for message in messages {
        let of_topic = payloads.entry(message.topic.as_str()).or_default();
        of_topic.insert(message.payload.as_str());
    }
    payloads
}

/// The topics of `retained` that clients changed on the new broker before this command
/// could publish on it: what they say is newer, such as that a command is done. These
/// are the topics with a message that the broker neither `had` before nor is to get, and
/// those that a client publishes on, or clears, while this looks at them.
async fn changed_by_clients(
    mqtt: &MqttTarget,
    retained: &[RetainedMessage],
    had: Option<&[RetainedMessage]>,
) -> anyhow::Result<HashSet<String>> {
    let mut changed = HashSet::new();
    if retained.is_empty() {
        return Ok(changed);
    }
    let topics: HashSet<_> = retained.iter().map(|m| m.topic.as_str()).collect();
    let known = had.map(|had| payloads(had.iter().chain(retained)));
    let mut live = HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let all = TopicFilter::with_qos("#", QoS::AtLeastOnce)?;
    let mut look = |message: &MqttMessage| {
        let Some(topic) = topics.get(message.topic.name.as_str()) else {
            return false;
        };
        let payload = RetainedMessage::from_mqtt(message).payload;
        if !message.retain {
            live.insert(*topic, payload.is_empty());
        } else if known
            .as_ref()
            .is_some_and(|known| !known[topic].contains(payload.as_str()))
        {
            changed.insert(topic.to_string());
        }
        false
    };
    match receive_retained(mqtt, all, deadline, &mut look).await {
        // Not allowed to read everything
        Err(err) if is_refused(&err) => return Ok(changed),
        read => read?,
    };
    // Those that were cleared, and the others if they are retained: a live message does
    // not tell
    changed.extend(
        live.iter()
            .filter(|(_, empty)| **empty)
            .map(|(t, _)| t.to_string()),
    );
    let others: Vec<_> = live
        .iter()
        .filter(|(_, empty)| !**empty)
        .map(|(t, _)| *t)
        .collect();
    receive_topics(mqtt, &others, &mut |message| {
        changed.insert(message.topic.name.clone())
    })
    .await?;
    Ok(changed)
}

fn not_serving(broker: &str) -> String {
    format!(
        "{broker} does not accept connections from thin-edge.io's clients (see its logs: journalctl -u {broker})"
    )
}

fn lines(lost: &[access::Lost]) -> String {
    let lines: Vec<_> = lost.iter().map(ToString::to_string).collect();
    lines.join("\n")
}

/// Where the files of a listener taken over from mosquitto are copied to
fn managed_dir(config: &TEdgeConfig) -> Utf8PathBuf {
    let dir = config.root_dir().join("device-local-certs");
    dir.join("tedge-broker")
}

/// Takes over a listener of mosquitto: copies its certificate, key and password file,
/// readable by the user of system.toml, and sets broker.mqtt.listener.* in tedge.toml
async fn apply_listener(
    config: &TEdgeConfig,
    plan: &listener::ImportedListener,
) -> anyhow::Result<()> {
    let config_dir = config.root_dir();
    let system = tedge_config::SystemConfig::try_new(config_dir)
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
    listener::copy_listener_files(plan, &managed_dir(config), owner)
        .context("copying the files of mosquitto's listener (run as root)")?;
    set_listener(config, &plan.settings).await?;
    for (key, value) in &plan.settings {
        if let Some(value) = value {
            say(format!("  {key} = {value}"));
        }
    }
    Ok(())
}

/// Sets broker.mqtt.listener.* in tedge.toml
async fn set_listener(
    config: &TEdgeConfig,
    settings: &listener::ListenerSettings,
) -> anyhow::Result<()> {
    let settings = settings
        .iter()
        .map(|(key, value)| {
            let key: tedge_config::tedge_toml::WritableKey = key.parse()?;
            anyhow::Ok((key, value.clone()))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    TEdgeConfig::load(config.root_dir())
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
    Ok(())
}

/// Waits until nothing serves the clients' port anymore
async fn wait_until_free(mqtt: &MqttTarget) -> anyhow::Result<()> {
    for _ in 0..50 {
        let connect = tokio::net::TcpStream::connect((mqtt.host.as_str(), mqtt.port));
        match tokio::time::timeout(Duration::from_secs(1), connect).await {
            Ok(Ok(_)) => tokio::time::sleep(Duration::from_millis(100)).await,
            _ => return Ok(()),
        }
    }
    bail!(
        "Another MQTT broker, which is not one of the services of this device, serves {}:{} (mqtt.client.*)",
        mqtt.host,
        mqtt.port
    )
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
            say(format!("Restarting {service}"));
            if let Err(err) = manager.restart_service(service).await {
                say(format!("Warning: failed to restart {service}: {err}"));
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

/// None has arrived for this long: the broker has sent its retained messages
const QUIET: Duration = Duration::from_millis(1500);

/// The retained messages of a broker
struct Retained {
    messages: Vec<RetainedMessage>,
    /// How many more the broker says it has, which it does not send. tedge-broker does
    /// not say it, nor mosquitto with `sys_interval 0`
    missing: usize,
}

fn missing_messages(broker: &str, read: usize, missing: usize) -> String {
    format!(
        "{broker} has {missing} more retained messages than the {read} it sends. Either thin-edge.io's \
        clients cannot see them, as an ACL of {broker} forbids it or their topics start with `$`, or \
        mosquitto drops them: then add `max_queued_messages 0` to its configuration, restart it, and try again"
    )
}

/// Reads the retained messages of the broker, and checks how many it says it has.
///
/// mosquitto drops those that do not fit into its queue for the client, of
/// `max_queued_messages` (1000 by default). With QoS 0, the queue is for what the
/// connection cannot take at once, so different ones are missing each time: this
/// subscribes again until there are none.
async fn read_retained(mqtt: &MqttTarget, timeout: Duration) -> anyhow::Result<Retained> {
    /// Fewer than that fit into any queue
    const FEW: usize = 500;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut retained = std::collections::BTreeMap::<String, RetainedMessage>::new();
    // With their own QoS, up to 1; the ones read later get QoS 1
    let mut qos = QoS::AtLeastOnce;
    let mut with_count = true;
    // What the broker says it has
    let mut total = None;
    loop {
        let mut filter = TopicFilter::empty();
        if with_count {
            // First, as they are sent in this order
            filter.add_all(TopicFilter::with_qos("$SYS/#", qos)?);
        }
        filter.add_all(TopicFilter::with_qos("#", qos)?);
        let before = retained.len();
        let (mut count, mut of_broker) = (None, 0);
        let mut keep = |message: &MqttMessage| {
            let topic = &message.topic.name;
            if !message.retain {
                return false;
            }
            if topic.starts_with("$SYS/") {
                // They are counted too
                of_broker += 1;
                if topic == "$SYS/broker/retained messages/count" {
                    count = message
                        .payload_str()
                        .ok()
                        .and_then(|c| c.parse::<usize>().ok());
                }
                return false;
            }
            let message = RetainedMessage::from_mqtt(message);
            match retained.get_mut(topic) {
                Some(known) => known.payload = message.payload,
                None => {
                    let qos = if qos == QoS::AtMostOnce {
                        1
                    } else {
                        message.qos
                    };
                    retained.insert(topic.clone(), RetainedMessage { qos, ..message });
                }
            }
            false
        };
        let in_time = match receive_retained(mqtt, filter, deadline, &mut keep).await {
            Err(err) if with_count && is_refused(&err) => {
                with_count = false;
                continue;
            }
            received => received?,
        };
        if in_time {
            total = count.map(|count| count.saturating_sub(of_broker));
        } else if before == 0 {
            bail!(
                "retained messages kept arriving for {}s; raise --timeout",
                timeout.as_secs()
            );
        }
        let missing = total.unwrap_or(0).saturating_sub(retained.len());
        // The count may be some seconds old, or not known
        let complete = missing == 0 && (retained.len() < FEW || retained.len() == before);
        if complete || !in_time {
            return Ok(Retained {
                messages: retained.into_values().collect(),
                missing,
            });
        }
        qos = QoS::AtMostOnce;
    }
}

fn is_refused(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref(),
        Some(mqtt_channel::MqttError::SubscriptionFailure)
    )
}

/// Subscribes, and passes on the retained messages: they are delivered with the
/// retain flag, and the broker has sent them all once none has arrived for a moment.
/// Live messages, without the flag, are passed on too. Stops earlier if `done` says so.
/// Returns whether it was finished before the deadline.
async fn receive_retained(
    mqtt: &MqttTarget,
    filter: TopicFilter,
    deadline: tokio::time::Instant,
    done: &mut (dyn FnMut(&MqttMessage) -> bool + Send),
) -> anyhow::Result<bool> {
    let config = mqtt
        .config("read")?
        .with_subscriptions(filter)
        // The client drops QoS 0 messages when its queue is full, and a broker
        // sends all its retained messages at once: none may be lost here
        .with_queue_capacity(1_000_000);
    let mut connection = mqtt_channel::Connection::new(&config)
        .await
        .context("connecting to the current broker")?;
    let mut last = tokio::time::Instant::now();
    let in_time = loop {
        let wait = deadline.min(last + QUIET);
        let received = tokio::time::timeout_at(wait, connection.received.next()).await;
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break false;
        }
        match received {
            // An empty retained message clears the topic: nothing to keep
            Ok(Some(message)) if message.retain && !message.payload_bytes().is_empty() => {
                last = now;
                if done(&message) {
                    break true;
                }
            }
            // These may never stop
            Ok(Some(_live)) if now >= last + QUIET => break true,
            Ok(Some(live)) => {
                if !live.retain && done(&live) {
                    break true;
                }
            }
            Ok(None) => bail!("the current broker closed the connection"),
            Err(_elapsed) => break true,
        }
    };
    connection.close().await;
    Ok(in_time)
}

/// Publishes retained messages, and checks that the broker has them: it may refuse some,
/// for example for lack of permissions, which an MQTT client is not told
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
        .context("connecting to the broker")?;
    let publish = async {
        for message in mqtt_messages {
            connection.published.send(message).await?;
        }
        // Waits until every message is acknowledged (QoS 1 and 2) or sent (QoS 0)
        connection.close().await;
        anyhow::Ok(())
    };
    let timeout = Duration::from_secs(60);
    tokio::time::timeout(timeout, publish)
        .await
        .context("the broker does not acknowledge the messages")??;

    let mut missing: std::collections::BTreeSet<&str> = messages
        .iter()
        .filter(|m| !m.payload.is_empty())
        .map(|m| m.topic.as_str())
        .collect();
    let expected: Vec<&str> = missing.iter().copied().collect();
    receive_topics(mqtt, &expected, &mut |message| {
        missing.remove(message.topic.name.as_str())
    })
    .await?;
    if let Some(first) = missing.first() {
        bail!(
            "the broker did not keep {} of the {} messages, such as the one on {first}",
            missing.len(),
            messages.len(),
        );
    }
    Ok(())
}

/// Passes on the retained messages of these topics, a few at a time: mosquitto drops
/// those that do not fit into its queue. `each` returns whether it is the first of a topic
async fn receive_topics(
    mqtt: &MqttTarget,
    topics: &[&str],
    each: &mut (dyn FnMut(&MqttMessage) -> bool + Send),
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    for topics in topics.chunks(100) {
        let mut filter = TopicFilter::empty();
        for topic in topics {
            filter.add_all(TopicFilter::new(topic)?);
        }
        let mut left = topics.len();
        receive_retained(mqtt, filter, deadline, &mut |message: &MqttMessage| {
            left -= usize::from(message.retain && each(message));
            left == 0
        })
        .await?;
    }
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
    // Only for its owner, as messages may be secret
    let write = async {
        use tokio::io::AsyncWriteExt;
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options.open(path).await?;
        file.write_all(text.as_bytes()).await?;
        file.sync_all().await
    };
    write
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
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use tedge_system_services::ServiceCommandOutcome;
    use tedge_system_services::SystemServiceError;
    use test_case::test_case;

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

    async fn read_all(
        mqtt: &MqttTarget,
        timeout: Duration,
    ) -> anyhow::Result<Vec<RetainedMessage>> {
        let read = read_retained(mqtt, timeout).await?;
        if read.missing > 0 {
            bail!(missing_messages("it", read.messages.len(), read.missing));
        }
        Ok(read.messages)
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

        let read = read_all(&old_mqtt, Duration::from_secs(10)).await.unwrap();
        let mut expected = state.clone();
        expected.sort_by(|a, b| a.topic.cmp(&b.topic));
        assert_eq!(read, expected);

        let backup = dir.join("backup.jsonl");
        save_retained(&backup, &read).await.unwrap();
        let loaded = load_retained(&backup).await.unwrap();
        assert_eq!(loaded, read);

        publish_retained(&new_mqtt, &loaded).await.unwrap();
        assert_eq!(
            read_all(&new_mqtt, Duration::from_secs(10)).await.unwrap(),
            expected
        );

        old.stop().await.unwrap();
        new.stop().await.unwrap();
    }

    #[tokio::test]
    async fn retained_messages_are_read_from_a_busy_broker() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (running, mqtt) = broker(dir).await;
        publish_retained(&mqtt, &state()).await.unwrap();
        let config = mqtt.config("sensor").unwrap();
        let mut sensor = mqtt_channel::Connection::new(&config).await.unwrap();
        let measurements = async {
            loop {
                let topic = Topic::new_unchecked("te/device/main///m/");
                let sent = sensor.published.send(MqttMessage::new(&topic, "{}"));
                sent.await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            _ = measurements => {}
            read = read_all(&mqtt, Duration::from_secs(5)) => assert_eq!(read.unwrap(), state()),
        }
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn an_empty_broker_has_no_retained_messages() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (running, mqtt) = broker(dir).await;
        assert_eq!(
            read_all(&mqtt, Duration::from_secs(10)).await.unwrap(),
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
        assert!(read_all(&mqtt, Duration::from_secs(2)).await.is_err());
    }

    /// A device whose services are real brokers on one port, which keep nothing when
    /// they stop, and where some actions fail
    struct Device {
        mqtt: MqttTarget,
        fail: std::sync::Mutex<Vec<&'static str>>,
        running: std::sync::Mutex<Vec<(String, tedge_broker::RunningBroker)>>,
        enabled: std::sync::Mutex<Vec<String>>,
        /// Brokers started from now on keep their state when they stop, as real ones do
        persistent: AtomicBool,
        /// Retained messages of a client that connects as soon as a broker is started
        early: std::sync::Mutex<Vec<RetainedMessage>>,
        /// And of one that connects a bit later
        late: std::sync::Mutex<Vec<RetainedMessage>>,
        dir: tempfile::TempDir,
    }

    impl std::fmt::Debug for Device {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Device")
        }
    }

    impl Device {
        /// One with mosquitto, that has a retained message
        async fn with_mosquitto(fail: &[&'static str]) -> Arc<Device> {
            let device = Arc::new(Device {
                mqtt: MqttTarget {
                    host: "127.0.0.1".into(),
                    port: free_port(),
                    auth: Default::default(),
                },
                fail: std::sync::Mutex::new(fail.to_vec()),
                running: Default::default(),
                enabled: std::sync::Mutex::new(vec!["mosquitto".into()]),
                persistent: AtomicBool::new(false),
                early: Default::default(),
                late: Default::default(),
                dir: tempfile::tempdir().unwrap(),
            });
            let toml = format!(
                "mqtt.bind.port = {0}\nmqtt.client.port = {0}\nbroker.state.path = \"{1}\"\n",
                device.mqtt.port,
                device.path().join("tedge-broker-state"),
            );
            std::fs::write(device.path().join("tedge.toml"), toml).unwrap();
            device.start("mosquitto", "").await;
            publish_retained(&device.mqtt, &state()).await.unwrap();
            device
        }

        fn path(&self) -> &Utf8Path {
            Utf8Path::from_path(self.dir.path()).unwrap()
        }

        async fn start(&self, name: &str, more: &str) -> bool {
            let conf = self.path().join(format!("{name}.broker"));
            let mut text = format!(
                "listen: 127.0.0.1:0\nmqtt {{ listen: 127.0.0.1:{} }}\n{more}",
                self.mqtt.port
            );
            if self.persistent.load(Ordering::Relaxed) {
                let state = self.path().join(format!("{name}-state"));
                text += &format!("jetstream {{ store_dir: \"{state}\" }}\n");
            }
            std::fs::write(&conf, text).unwrap();
            let config = tedge_broker::Config::from_file(&conf).await.unwrap();
            let Ok(broker) = tedge_broker::start(config).await else {
                return false;
            };
            self.running.lock().unwrap().push((name.into(), broker));
            true
        }

        /// Puts a message into the state of a broker that is not running
        async fn start_on_free_port(&self, name: &str, message: &RetainedMessage) -> bool {
            let mqtt = MqttTarget {
                port: free_port(),
                ..self.mqtt.clone()
            };
            let conf = self.path().join("other.broker");
            let state = self.path().join(format!("{name}-state"));
            let text = format!(
                "listen: 127.0.0.1:0\nmqtt {{ listen: 127.0.0.1:{} }}\n\
                 jetstream {{ store_dir: \"{state}\" }}\n",
                mqtt.port
            );
            std::fs::write(&conf, text).unwrap();
            let config = tedge_broker::Config::from_file(&conf).await.unwrap();
            let broker = tedge_broker::start(config).await.unwrap();
            let published = publish_retained(&mqtt, std::slice::from_ref(message)).await;
            broker.stop().await.unwrap();
            published.is_ok()
        }

        async fn stop(&self, name: &str) {
            let mut stopped = Vec::new();
            {
                let mut running = self.running.lock().unwrap();
                while let Some(n) = running.iter().position(|(r, _)| r == name) {
                    stopped.push(running.remove(n));
                }
            }
            for (_, broker) in stopped {
                broker.stop().await.unwrap();
            }
        }

        fn running(&self) -> Vec<String> {
            let running = self.running.lock().unwrap();
            running.iter().map(|(name, _)| name.clone()).collect()
        }

        fn enabled(&self) -> Vec<String> {
            self.enabled.lock().unwrap().clone()
        }

        async fn use_broker(self: &Arc<Self>, broker: BrokerName) -> anyhow::Result<()> {
            self.use_with(broker, |_| ()).await
        }

        async fn use_with(
            self: &Arc<Self>,
            broker: BrokerName,
            change: impl Fn(&mut BrokerUseCmd),
        ) -> anyhow::Result<()> {
            let config = TEdgeConfig::load(self.path()).await?;
            let mut cmd = BrokerUseCmd {
                service_manager: self.clone(),
                mqtt: self.mqtt.clone(),
                broker,
                backup: self.path().join("backup"),
                data_dir: self.path().into(),
                timeout: Duration::from_secs(10),
                start_timeout: Duration::from_secs(2),
                allow_wider_access: false,
                allow_missing_retained: false,
                mosquitto_conf: self.path().join("mosquitto.conf"),
            };
            change(&mut cmd);
            cmd.run(&config).await
        }

        async fn assert_on(&self, broker: &str) {
            assert_eq!(self.running(), [broker]);
            assert_eq!(self.enabled(), [broker]);
            let kept = read_all(&self.mqtt, Duration::from_secs(10)).await;
            assert_eq!(kept.unwrap(), state());
        }
    }

    fn state() -> Vec<RetainedMessage> {
        vec![message(
            "te/device/child1//",
            br#"{"@type":"child-device"}"#,
            1,
        )]
    }

    #[async_trait::async_trait]
    impl SystemServiceManager for Device {
        fn name(&self) -> &str {
            "test"
        }

        async fn check_operational(&self) -> Result<(), SystemServiceError> {
            Ok(())
        }

        fn action_command(
            &self,
            _: &str,
            _: SystemService<'_>,
        ) -> Result<tedge_system_services::ExecCommand, SystemServiceError> {
            unimplemented!()
        }

        async fn run_action(
            &self,
            action: &str,
            service: SystemService<'_>,
        ) -> Result<ServiceCommandOutcome, SystemServiceError> {
            let service_command = format!("{action} {service}");
            let name = service.to_string();
            let fails = |how: &str| {
                self.fail
                    .lock()
                    .unwrap()
                    .contains(&format!("{service_command}{how}").as_str())
            };
            let mut ok = !fails("");
            if ok {
                match action {
                    "start" if fails(": not serving") => (),
                    "start" if fails(": refusing messages") => {
                        let more = "authorization { users: [ { user: u, password: p, \
                            permissions: { publish: { deny: \"te.>\" } } } ] }\nno_auth_user: u\n";
                        ok = self.start(&name, more).await;
                    }
                    "start" => {
                        ok = self.start(&name, "").await;
                        let early = std::mem::take(&mut *self.early.lock().unwrap());
                        publish_retained(&self.mqtt, &early).await.unwrap();
                        let late = std::mem::take(&mut *self.late.lock().unwrap());
                        let mqtt = self.mqtt.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(700)).await;
                            publish_retained(&mqtt, &late).await.unwrap();
                        });
                    }
                    "stop" => self.stop(&name).await,
                    "enable" => self.enabled.lock().unwrap().push(name),
                    "disable" => self.enabled.lock().unwrap().retain(|e| *e != name),
                    _ => (),
                }
            }
            let mut enabled = self.enabled.lock().unwrap();
            enabled.sort();
            enabled.dedup();
            Ok(ServiceCommandOutcome {
                service_command,
                status: std::process::ExitStatus::from_raw(if ok { 0 } else { 256 }),
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        async fn is_service_running(
            &self,
            service: SystemService<'_>,
        ) -> Result<bool, SystemServiceError> {
            let alias = self.fail.lock().unwrap().contains(&"mosquitto is an alias");
            let name = match alias {
                true => "tedge-broker".to_string(),
                false => service.to_string(),
            };
            Ok(self.running().contains(&name))
        }

        async fn is_service_enabled(
            &self,
            service: SystemService<'_>,
        ) -> Result<bool, SystemServiceError> {
            Ok(self.enabled().contains(&service.to_string()))
        }

        async fn has_executable(&self, _: &str) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn a_switch_moves_the_retained_messages_and_back() {
        let device = Device::with_mosquitto(&[]).await;
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        device.assert_on("tedge-broker").await;

        // Only its owner can read the messages
        use std::os::unix::fs::PermissionsExt;
        let backup = device.path().join("backup");
        let mode = std::fs::metadata(&backup).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        device.use_broker(BrokerName::Mosquitto).await.unwrap();
        device.assert_on("mosquitto").await;
    }

    #[test_case("stop mosquitto"; "mosquitto does not stop")]
    #[test_case("start tedge-broker"; "tedge-broker does not start")]
    #[test_case("start tedge-broker: not serving"; "tedge-broker does not serve the port")]
    #[test_case("start tedge-broker: refusing messages"; "tedge-broker does not take the messages")]
    #[test_case("enable tedge-broker"; "tedge-broker cannot be enabled")]
    #[test_case("disable mosquitto"; "mosquitto cannot be disabled")]
    #[tokio::test]
    async fn a_failed_switch_leaves_the_previous_broker_with_its_messages(step: &'static str) {
        let device = Device::with_mosquitto(&[step]).await;
        let err = device.use_broker(BrokerName::TedgeBroker).await;
        let err = format!("{:#}", err.unwrap_err());
        assert!(err.contains("mosquitto is the MQTT broker again"), "{err}");
        assert!(err.contains("/backup"), "{err}");
        device.assert_on("mosquitto").await;
    }

    #[tokio::test]
    async fn a_failed_switch_back_says_how_to_restore_the_messages() {
        let device = Device::with_mosquitto(&["start tedge-broker", "start mosquitto"]).await;
        let err = device.use_broker(BrokerName::TedgeBroker).await;
        let err = format!("{:#}", err.unwrap_err());
        let restore = format!("tedge broker restore-retained {}/backup", device.path());
        assert!(err.contains(&restore), "{err}");
        assert_eq!(device.enabled(), ["mosquitto"]);
        let saved = load_retained(&device.path().join("backup")).await;
        assert_eq!(saved.unwrap(), state());
    }

    #[tokio::test]
    async fn nothing_changes_when_the_retained_messages_cannot_be_read_or_saved() {
        let device = Device::with_mosquitto(&[]).await;
        let no_time = |cmd: &mut BrokerUseCmd| cmd.timeout = Duration::ZERO;
        let no_dir = |cmd: &mut BrokerUseCmd| cmd.backup = "/no-such-dir/backup".into();
        let changes: [&dyn Fn(&mut BrokerUseCmd); 2] = [&no_time, &no_dir];
        for change in changes {
            let result = device.use_with(BrokerName::TedgeBroker, change).await;
            result.unwrap_err();
            device.assert_on("mosquitto").await;
        }
    }

    #[tokio::test]
    async fn nothing_changes_when_some_retained_messages_are_missing() {
        let device = Device::with_mosquitto(&[]).await;
        // As mosquitto tells how many it has
        let count = message("$SYS/broker/retained messages/count", b"5", 1);
        publish_retained(&device.mqtt, &[count]).await.unwrap();
        let short = |cmd: &mut BrokerUseCmd| cmd.timeout = Duration::from_secs(4);
        let err = device.use_with(BrokerName::TedgeBroker, short).await;
        let err = format!("{:#}", err.unwrap_err());
        assert!(err.contains("3 more retained messages than the 1"), "{err}");
        assert!(err.contains("Nothing was changed"), "{err}");
        assert!(err.contains("ACL"), "{err}");
        assert_eq!(device.running(), ["mosquitto"]);
        assert_eq!(device.enabled(), ["mosquitto"]);

        // One that clients cannot see would be in the way for good
        let allow = |cmd: &mut BrokerUseCmd| {
            short(cmd);
            cmd.allow_missing_retained = true;
        };
        let switched = device.use_with(BrokerName::TedgeBroker, allow).await;
        switched.unwrap();
        device.assert_on("tedge-broker").await;
    }

    #[tokio::test]
    async fn a_failed_switch_restores_the_listener_in_tedge_toml() {
        let device = Device::with_mosquitto(&["start tedge-broker"]).await;
        // The clients use a listener of mosquitto that tedge-broker has to take over
        let (port, bind) = (device.mqtt.port, free_port());
        let toml = format!("mqtt.bind.port = {bind}\nmqtt.client.port = {port}\n");
        std::fs::write(device.path().join("tedge.toml"), toml).unwrap();
        let conf = format!("listener {port} 127.0.0.1\nallow_anonymous true\n");
        std::fs::write(device.path().join("mosquitto.conf"), conf).unwrap();
        let (user, group) = (whoami::username(), nix::unistd::getgid());
        let group = nix::unistd::Group::from_gid(group).unwrap().unwrap().name;
        let system = format!("user = {user:?}\ngroup = {group:?}\n");
        std::fs::write(device.path().join("system.toml"), system).unwrap();

        let err = device.use_broker(BrokerName::TedgeBroker).await;
        let err = format!("{:#}", err.unwrap_err());
        assert!(err.contains("Failed to start tedge-broker"), "{err}");
        device.assert_on("mosquitto").await;
        let config = TEdgeConfig::load(device.path()).await.unwrap();
        assert!(config.broker.mqtt.listener.bind.port.or_none().is_none());
    }

    #[tokio::test]
    async fn restrictions_of_mosquitto_that_would_be_lost_prevent_the_switch() {
        let device = Device::with_mosquitto(&[]).await;
        let port = device.mqtt.port;
        let conf = format!("listener {port} 127.0.0.1\nallow_anonymous true\nacl_file /acl\n");
        let file = device.path().join("mosquitto.conf");
        std::fs::write(&file, conf).unwrap();

        let err = device.use_broker(BrokerName::TedgeBroker).await;
        let err = err.unwrap_err().to_string();
        assert!(err.contains(&format!("{file}:3: acl_file /acl")), "{err}");
        assert!(err.contains("--allow-wider-access"), "{err}");
        device.assert_on("mosquitto").await;

        let allow = |cmd: &mut BrokerUseCmd| cmd.allow_wider_access = true;
        device
            .use_with(BrokerName::TedgeBroker, allow)
            .await
            .unwrap();
        device.assert_on("tedge-broker").await;
    }

    #[tokio::test]
    async fn messages_cleared_on_one_broker_do_not_come_back_on_the_other() {
        let device = Device::with_mosquitto(&[]).await;
        device.persistent.store(true, Ordering::Relaxed);
        let alarm = message("te/device/main///a/temp", b"{}", 1);
        // What the broker itself says is not for the switch to clear
        let own = "te/device/main/service/tedge-broker";
        let health = message(&format!("{own}/status/health"), b"{}", 1);
        publish_retained(&device.mqtt, std::slice::from_ref(&alarm))
            .await
            .unwrap();
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        device.use_broker(BrokerName::Mosquitto).await.unwrap();
        let read = || read_all(&device.mqtt, Duration::from_secs(10));
        assert_eq!(read().await.unwrap(), [state(), vec![alarm]].concat());

        // The alarm is cleared, the child device is removed
        let clear = ["te/device/main///a/temp", "te/device/child1//"];
        let clear = clear.map(|topic| message(topic, b"", 1));
        publish_retained(&device.mqtt, &clear).await.unwrap();
        assert_eq!(read().await.unwrap(), vec![]);

        assert!(device.start_on_free_port("tedge-broker", &health).await);
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        assert_eq!(device.running(), ["tedge-broker"]);
        assert_eq!(read().await.unwrap(), vec![health.clone()]);

        // A damaged file does not prevent the switch
        device.use_broker(BrokerName::Mosquitto).await.unwrap();
        let last = device.path().join("last-retained-tedge-broker.jsonl");
        assert_eq!(load_retained(&last).await.unwrap(), vec![health.clone()]);
        std::fs::write(&last, "{").unwrap();
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        assert_eq!(read().await.unwrap(), vec![health.clone()]);

        // When the messages of the current broker are not known, those of the new one stay
        device.use_broker(BrokerName::Mosquitto).await.unwrap();
        publish_retained(&device.mqtt, &state()).await.unwrap();
        device.stop("mosquitto").await;
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        assert_eq!(read().await.unwrap(), vec![health]);
    }

    #[tokio::test]
    async fn messages_that_a_client_publishes_during_the_switch_are_kept() {
        let device = Device::with_mosquitto(&[]).await;
        device.persistent.store(true, Ordering::Relaxed);
        let read = || read_all(&device.mqtt, Duration::from_secs(10));
        let [fire, temp, old_temp] = [
            message("te/device/main///a/fire", b"{}", 1),
            message("te/device/main///a/temp", br#"{"text":"again"}"#, 1),
            message("te/device/main///a/temp", b"{}", 1),
        ];
        // Before tedge-broker was ever used
        *device.early.lock().unwrap() = vec![fire.clone()];
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        let kept = [state(), vec![fire.clone()]].concat();
        assert_eq!(read().await.unwrap(), kept);

        // And when it has old state: an alarm that was cleared, and is raised again
        publish_retained(&device.mqtt, &[old_temp]).await.unwrap();
        device.use_broker(BrokerName::Mosquitto).await.unwrap();
        let clear = ["te/device/main///a/fire", "te/device/main///a/temp"];
        let clear = clear.map(|topic| message(topic, b"", 1));
        publish_retained(&device.mqtt, &clear).await.unwrap();
        *device.early.lock().unwrap() = vec![temp.clone()];
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        assert_eq!(read().await.unwrap(), [state(), vec![temp]].concat());
    }

    #[tokio::test]
    async fn what_clients_change_during_the_switch_is_not_undone() {
        let device = Device::with_mosquitto(&[]).await;
        device.persistent.store(true, Ordering::Relaxed);
        let cmd = |n: u32, status: &str| {
            let topic = format!("te/device/main///cmd/restart/{n}");
            let payload = match status {
                "" => String::new(),
                status => format!("{{\"status\":\"{status}\"}}"),
            };
            message(&topic, payload.as_bytes(), 1)
        };
        let read = || read_all(&device.mqtt, Duration::from_secs(10));
        // tedge-broker is used for the first time, then has the state of last time
        for first in [1, 11] {
            let [early, late, cleared] = [first, first + 1, first + 2];
            let executing = [early, late, cleared].map(|n| cmd(n, "executing"));
            publish_retained(&device.mqtt, &executing).await.unwrap();
            *device.early.lock().unwrap() = vec![cmd(early, "successful")];
            *device.late.lock().unwrap() = vec![cmd(late, "failed"), cmd(cleared, "")];
            device.use_broker(BrokerName::TedgeBroker).await.unwrap();
            let done = [cmd(early, "successful"), cmd(late, "failed")];
            assert_eq!(read().await.unwrap(), [state(), done.to_vec()].concat());

            device.use_broker(BrokerName::Mosquitto).await.unwrap();
            assert_eq!(read().await.unwrap(), [state(), done.to_vec()].concat());
            let clear = [cmd(early, ""), cmd(late, "")];
            publish_retained(&device.mqtt, &clear).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_failed_switch_does_not_bring_back_messages_later() {
        let device = Device::with_mosquitto(&["enable tedge-broker"]).await;
        device.persistent.store(true, Ordering::Relaxed);
        let topic = "te/device/main///a/temp";
        publish_retained(&device.mqtt, &[message(topic, b"{}", 1)])
            .await
            .unwrap();
        for _ in 0..2 {
            let failed = device.use_broker(BrokerName::TedgeBroker).await;
            failed.unwrap_err();
            assert_eq!(device.running(), ["mosquitto"]);
        }
        // One is cleared and one is updated, then the switch works
        let update = message("te/device/child1//", br#"{"name":"new"}"#, 1);
        let changes = [message(topic, b"", 1), update.clone()];
        publish_retained(&device.mqtt, &changes).await.unwrap();
        device.fail.lock().unwrap().clear();
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        let read = read_all(&device.mqtt, Duration::from_secs(10)).await;
        assert_eq!(read.unwrap(), vec![update]);
    }

    #[tokio::test]
    async fn using_the_running_broker_makes_it_the_one_that_starts_at_boot() {
        let device = Device::with_mosquitto(&[]).await;
        // systemctl start tedge-broker, which conflicts with mosquitto
        device.stop("mosquitto").await;
        assert!(device.start("tedge-broker", "").await);

        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        assert_eq!(device.running(), ["tedge-broker"]);
        assert_eq!(device.enabled(), ["tedge-broker"]);
    }

    #[tokio::test]
    async fn starting_the_enabled_broker_disables_the_other_one() {
        let device = Device::with_mosquitto(&[]).await;
        device.stop("mosquitto").await;
        *device.enabled.lock().unwrap() = vec!["mosquitto".into(), "tedge-broker".into()];

        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        assert_eq!(device.running(), ["tedge-broker"]);
        assert_eq!(device.enabled(), ["tedge-broker"]);
    }

    #[tokio::test]
    async fn an_alias_of_the_broker_is_not_disabled() {
        let device = Device::with_mosquitto(&[]).await;
        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        device.fail.lock().unwrap().push("mosquitto is an alias");
        let both = vec!["mosquitto".to_string(), "tedge-broker".into()];
        *device.enabled.lock().unwrap() = both.clone();

        device.use_broker(BrokerName::TedgeBroker).await.unwrap();
        assert_eq!(device.enabled(), both);
        assert_eq!(device.running(), ["tedge-broker"]);
    }

    /// Kills the process when the test ends
    struct Mosquitto(std::process::Child, #[allow(dead_code)] tempfile::TempDir);

    impl Drop for Mosquitto {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The real one, if it is installed
    async fn mosquitto(more: &str) -> Option<(Mosquitto, MqttTarget)> {
        let port = free_port();
        assert!(port > 30000);
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("mosquitto.conf");
        let text =
            format!("listener {port} 127.0.0.1\nallow_anonymous true\nsys_interval 1\n{more}");
        std::fs::write(&conf, text).unwrap();
        let child = std::process::Command::new("mosquitto")
            .arg("-c")
            .arg(&conf)
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let mosquitto = Mosquitto(child, dir);
        let mqtt = MqttTarget {
            host: "127.0.0.1".into(),
            port,
            auth: Default::default(),
        };
        let start = Duration::from_secs(10);
        wait_until_reachable(&mqtt, start).await.unwrap();
        Some((mosquitto, mqtt))
    }

    // Far more than its max_queued_messages, 1000 by default
    #[test_case("", 3000, 20)]
    // These do not even fit into the buffers of the connection
    #[test_case("", 5000, 5000)]
    #[test_case("max_queued_messages 0\n", 5000, 5000)]
    #[tokio::test]
    async fn no_retained_message_of_mosquitto_is_lost_unnoticed(
        config: &str,
        n: usize,
        size: usize,
    ) {
        let Some((_mosquitto, mqtt)) = mosquitto(config).await else {
            eprintln!("skipped: mosquitto is not installed");
            return;
        };
        let payload = vec![b'x'; size];
        let messages: Vec<_> = (0..n)
            .map(|i| message(&format!("te/device/child{i:05}//"), &payload, 1))
            .collect();
        publish_retained(&mqtt, &messages).await.unwrap();
        // It updates its count every second
        tokio::time::sleep(Duration::from_secs(2)).await;
        match read_all(&mqtt, Duration::from_secs(10)).await {
            Ok(read) => assert!(read == messages, "{} of {n}", read.len()),
            Err(err) if config.is_empty() && size > 1000 => {
                let err = err.to_string();
                assert!(err.contains("more retained messages than"), "{err}");
            }
            Err(err) => panic!("{err:#}"),
        }
    }

    #[tokio::test]
    async fn a_retained_message_that_mosquitto_does_not_show_is_missing() {
        let Some((_mosquitto, mqtt)) = mosquitto("").await else {
            eprintln!("skipped: mosquitto is not installed");
            return;
        };
        let hidden = message("$app/state", b"{}", 1);
        let messages = [state(), vec![hidden]].concat();
        publish_retained(&mqtt, &messages).await.unwrap();
        // It updates its count every second
        tokio::time::sleep(Duration::from_secs(2)).await;
        let read = read_retained(&mqtt, Duration::from_secs(4)).await.unwrap();
        assert_eq!((read.messages, read.missing), (state(), 1));
    }

    #[test]
    fn a_backup_line_is_json_with_a_base64_payload() {
        let line = serde_json::to_string(&message("a/b", b"hi", 1)).unwrap();
        assert_eq!(line, r#"{"topic":"a/b","payload":"aGk=","qos":1}"#);
    }
}
