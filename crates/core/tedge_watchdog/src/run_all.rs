//! The systemd watchdog of `tedge run all`.
//!
//! When the service running `tedge run all` has `WatchdogSec=` set, systemd passes
//! `WATCHDOG_USEC` and `NOTIFY_SOCKET`, and restarts the service if it is not sent
//! `WATCHDOG=1` within that time. The components of `tedge run all` all run in one
//! process, so the process notifies systemd itself, but only once every component that
//! is up has answered a health check, as tedge-watchdog does for the separate services:
//! a component that is stuck makes systemd restart the whole process.
//!
//! The watchdog is opt-in: the tedge service unit does not set `WatchdogSec=`, as each
//! health check makes the components publish a health status that the mappers forward to
//! the cloud. Only the components of `tedge run all` are checked, each on its own topic.
//!
//! A component that is down (crashed, and retried by the supervisor) is not waited for:
//! restarting the process would not help it, and would stop the healthy ones.
//! The health check also goes through the MQTT broker, so a broker that stops
//! answering stops the notifications too.

use mqtt_channel::MqttMessage;
use mqtt_channel::PubChannel;
use mqtt_channel::Topic;
use mqtt_channel::TopicFilter;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::time::Duration;
use tedge_api::mqtt_topics::Channel;
use tedge_api::mqtt_topics::EntityTopicId;
use tedge_api::mqtt_topics::MqttSchema;
use tedge_api::mqtt_topics::OperationType;
use tedge_config::TEdgeConfig;
use tedge_utils::timestamp::IsoOrUnix;
use time::OffsetDateTime;
use tracing::debug;
use tracing::info;
use tracing::warn;

/// How many health checks are made per watchdog period, as tedge-watchdog does
const CHECKS_PER_PERIOD: u32 = 4;

/// The systemd service watchdog of the current process, from the environment systemd sets
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdWatchdog {
    notify_socket: String,
    /// The time between two health checks: a quarter of `WatchdogSec`
    pub check_interval: Duration,
}

impl SystemdWatchdog {
    /// Returns the watchdog systemd asks this process to notify, if any.
    pub fn from_env() -> Option<Self> {
        let var = |name| std::env::var(name).ok();
        Self::from_vars(
            var("NOTIFY_SOCKET"),
            var("WATCHDOG_USEC"),
            var("WATCHDOG_PID"),
            std::process::id(),
        )
    }

    /// As in sd_watchdog_enabled(3): `WATCHDOG_PID`, when set, has to be this process,
    /// so a child process inheriting the environment does not act on it.
    fn from_vars(
        notify_socket: Option<String>,
        watchdog_usec: Option<String>,
        watchdog_pid: Option<String>,
        pid: u32,
    ) -> Option<Self> {
        let notify_socket = notify_socket.filter(|s| !s.is_empty())?;
        let usec: u64 = watchdog_usec?.parse().ok().filter(|usec| *usec > 0)?;
        if let Some(watchdog_pid) = watchdog_pid {
            if watchdog_pid.parse::<u32>().ok()? != pid {
                return None;
            }
        }
        let check_interval =
            (Duration::from_micros(usec) / CHECKS_PER_PERIOD).max(Duration::from_secs(1));
        Some(SystemdWatchdog {
            notify_socket,
            check_interval,
        })
    }

    /// Sends `WATCHDOG=1` to systemd
    pub fn notify(&self) -> io::Result<()> {
        self.send("WATCHDOG=1")
    }

    fn send(&self, state: &str) -> io::Result<()> {
        let socket = UnixDatagram::unbound()?;
        match self.notify_socket.strip_prefix('@') {
            Some(_name) => {
                #[cfg(target_os = "linux")]
                {
                    use std::os::linux::net::SocketAddrExt;
                    let addr = std::os::unix::net::SocketAddr::from_abstract_name(_name)?;
                    socket.send_to_addr(state.as_bytes(), &addr)?;
                }
                #[cfg(not(target_os = "linux"))]
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "abstract notify sockets are only supported on Linux",
                ));
            }
            None => {
                socket.send_to(state.as_bytes(), &self.notify_socket)?;
            }
        }
        Ok(())
    }
}

/// Notifies the systemd watchdog while the given components of `tedge run all` are healthy.
///
/// `services` are the service names of the components (`tedge-agent`, `tedge-mapper-c8y`, ...),
/// as used in their health topics. Runs until the process exits.
pub async fn watch_run_all(
    tedge_config: &TEdgeConfig,
    services: Vec<String>,
    watchdog: SystemdWatchdog,
) -> anyhow::Result<()> {
    let mqtt_schema = MqttSchema::with_root(tedge_config.mqtt.topic_root.clone());
    let device = tedge_config.mqtt.device_topic_id.clone();

    let (check_topics, health_topics) = health_check_topics(&mqtt_schema, &device, &services);
    let Some(echo_topic) = check_topics.first().cloned() else {
        anyhow::bail!("Watchdog: no component to check");
    };

    // The check sent to the first component also tells that the broker routes messages
    let mut subscriptions = TopicFilter::new_unchecked(&echo_topic.name);
    for topic in health_topics.keys() {
        subscriptions.add_unchecked(topic);
    }
    let session_name = format!(
        "tedge-run-all-watchdog#{}/{device}",
        tedge_config.mqtt.topic_root
    );
    let mqtt_config = tedge_config
        .mqtt_config()?
        .with_session_name(session_name)
        .with_subscriptions(subscriptions);
    let connection = mqtt_channel::Connection::new(&mqtt_config).await?;
    let mut received = connection.received;
    let mut published = connection.published;

    info!(
        "Notifying the systemd watchdog every {:?} while {} are healthy",
        watchdog.check_interval,
        services.join(", ")
    );
    let mut health = RunAllHealth::new(std::process::id());
    loop {
        let started = tokio::time::Instant::now();
        health.start_round(OffsetDateTime::now_utc());
        for check_topic in &check_topics {
            if let Err(err) = published.publish(MqttMessage::new(check_topic, "")).await {
                warn!("Watchdog: failed to publish the health check: {err}");
            }
        }

        let deadline = started + watchdog.check_interval;
        while !health.round_complete() {
            match tokio::time::timeout_at(deadline, futures::StreamExt::next(&mut received)).await {
                Ok(Some(message)) => {
                    if message.topic.name == echo_topic.name {
                        health.on_check_echo();
                    } else if let Some(service) = health_topics.get(&message.topic.name) {
                        health.on_health(service, message.payload_bytes());
                    }
                }
                Ok(None) => anyhow::bail!("Watchdog: the MQTT connection is closed"),
                Err(_) => break,
            }
        }

        if health.round_complete() {
            if let Err(err) = watchdog.notify() {
                warn!("Watchdog: failed to notify systemd: {err}");
            }
        } else {
            warn!(
                "Watchdog: not notifying systemd, no health check response in time from: {}",
                health.missing().join(", ")
            );
        }

        tokio::time::sleep_until(deadline).await;
    }
}

/// The topics on which each component is sent the health check, and those on which it answers.
///
/// Each component is sent the health check on its own service topic, as tedge-watchdog does.
/// The device-wide check topic would make every service of the device answer, including those
/// not run by `tedge run all`, and the mappers forward each answer to the cloud.
fn health_check_topics(
    mqtt_schema: &MqttSchema,
    device: &EntityTopicId,
    services: &[String],
) -> (Vec<Topic>, BTreeMap<String, String>) {
    let mut check_topics = Vec::new();
    let mut health_topics = BTreeMap::new();
    for service in services {
        match device.default_service_for_device(service) {
            Some(service_id) => {
                let check_topic = mqtt_schema.topic_for(
                    &service_id,
                    &Channel::Command {
                        operation: OperationType::Health,
                        cmd_id: "check".to_string(),
                    },
                );
                let health_topic = mqtt_schema.topic_for(&service_id, &Channel::Health);
                check_topics.push(check_topic);
                health_topics.insert(health_topic.name, service.clone());
            }
            None => warn!("Watchdog: {service} is not in the default topic scheme; not checked"),
        }
    }
    (check_topics, health_topics)
}

/// The subset of a health status message used by the watchdog
#[derive(Debug, Deserialize)]
struct HealthStatus {
    status: Option<String>,
    pid: Option<u32>,
    time: Option<JsonValue>,
}

/// Which components have to answer a health check round, and which did
#[derive(Debug)]
struct RunAllHealth {
    pid: u32,
    /// Components last seen up in this process
    up: BTreeSet<String>,
    /// Components that answered the current round
    answered: BTreeSet<String>,
    /// The check of the current round came back through the broker
    echoed: bool,
    round_started: OffsetDateTime,
}

impl RunAllHealth {
    fn new(pid: u32) -> Self {
        RunAllHealth {
            pid,
            up: BTreeSet::new(),
            answered: BTreeSet::new(),
            echoed: false,
            round_started: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn start_round(&mut self, now: OffsetDateTime) {
        self.answered.clear();
        self.echoed = false;
        self.round_started = now;
    }

    fn on_check_echo(&mut self) {
        self.echoed = true;
    }

    /// Records a health status message of a component.
    ///
    /// Only a status published by this process counts: one retained from an earlier
    /// process (that is restarting, or was killed) says nothing about this one.
    fn on_health(&mut self, service: &str, payload: &[u8]) {
        let status = serde_json::from_slice::<HealthStatus>(payload).ok();
        let Some(status) = status.filter(|s| s.pid == Some(self.pid)) else {
            self.up.remove(service);
            return;
        };
        if status.status.as_deref() != Some("up") {
            debug!("Watchdog: {service} is down");
            self.up.remove(service);
            self.answered.remove(service);
            return;
        }
        self.up.insert(service.to_string());

        // The time has a 1 second resolution, as in tedge-watchdog
        let time = status
            .time
            .as_ref()
            .and_then(|time| IsoOrUnix::try_from(time).ok());
        if let Some(time) = time {
            if time.into_inner().unix_timestamp() >= self.round_started.unix_timestamp() {
                self.answered.insert(service.to_string());
            }
        }
    }

    /// The components that are up but have not answered the current round
    fn missing(&self) -> Vec<&str> {
        let mut missing: Vec<&str> = self
            .up
            .difference(&self.answered)
            .map(String::as_str)
            .collect();
        if !self.echoed {
            missing.push("the MQTT broker");
        }
        missing
    }

    fn round_complete(&self) -> bool {
        self.echoed && self.up.is_subset(&self.answered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PID: u32 = 42;

    fn status(status: &str, pid: u32, time: i64) -> Vec<u8> {
        json!({"status": status, "pid": pid, "time": time})
            .to_string()
            .into_bytes()
    }

    fn at(unix: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(unix).unwrap()
    }

    #[test]
    fn the_watchdog_is_read_from_the_systemd_environment() {
        let watchdog = SystemdWatchdog::from_vars(
            Some("/run/systemd/notify".into()),
            Some("60000000".into()),
            Some(PID.to_string()),
            PID,
        );
        assert_eq!(
            watchdog,
            Some(SystemdWatchdog {
                notify_socket: "/run/systemd/notify".into(),
                check_interval: Duration::from_secs(15),
            })
        );
    }

    #[test]
    fn the_watchdog_pid_is_optional() {
        let watchdog =
            SystemdWatchdog::from_vars(Some("/notify".into()), Some("2000000".into()), None, PID)
                .unwrap();
        assert_eq!(watchdog.check_interval, Duration::from_secs(1));
    }

    #[test]
    fn no_watchdog_without_its_settings_or_for_another_process() {
        let sock = || Some("/notify".to_string());
        let usec = || Some("60000000".to_string());
        assert_eq!(SystemdWatchdog::from_vars(None, usec(), None, PID), None);
        assert_eq!(
            SystemdWatchdog::from_vars(Some(String::new()), usec(), None, PID),
            None
        );
        assert_eq!(SystemdWatchdog::from_vars(sock(), None, None, PID), None);
        assert_eq!(
            SystemdWatchdog::from_vars(sock(), Some("0".into()), None, PID),
            None
        );
        assert_eq!(
            SystemdWatchdog::from_vars(sock(), Some("x".into()), None, PID),
            None
        );
        assert_eq!(
            SystemdWatchdog::from_vars(sock(), usec(), Some("7".into()), PID),
            None
        );
    }

    #[test]
    fn notify_sends_watchdog_to_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let server = UnixDatagram::bind(&path).unwrap();
        let watchdog = SystemdWatchdog {
            notify_socket: path.to_str().unwrap().to_string(),
            check_interval: Duration::from_secs(1),
        };

        watchdog.notify().unwrap();

        let mut buf = [0u8; 64];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
    }

    #[test]
    fn each_component_is_checked_on_its_own_service_topic() {
        let schema = MqttSchema::with_root("te".to_string());
        let device: EntityTopicId = "device/main//".parse().unwrap();
        let services = ["tedge-agent".to_string(), "tedge-mapper-c8y".to_string()];

        let (checks, health) = health_check_topics(&schema, &device, &services);

        let checks: Vec<_> = checks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            checks,
            [
                "te/device/main/service/tedge-agent/cmd/health/check",
                "te/device/main/service/tedge-mapper-c8y/cmd/health/check",
            ]
        );
        assert!(!checks.contains(&"te/device/main///cmd/health/check"));
        assert_eq!(
            health.get("te/device/main/service/tedge-mapper-c8y/status/health"),
            Some(&"tedge-mapper-c8y".to_string())
        );
    }

    #[test]
    fn a_round_completes_when_the_broker_and_every_component_up_answered() {
        let mut health = RunAllHealth::new(PID);
        health.on_health("tedge-agent", &status("up", PID, 100));
        health.on_health("tedge-mapper-c8y", &status("up", PID, 100));

        health.start_round(at(110));
        assert!(!health.round_complete());
        health.on_check_echo();
        health.on_health("tedge-agent", &status("up", PID, 110));
        assert!(!health.round_complete());
        assert_eq!(health.missing(), ["tedge-mapper-c8y"]);
        health.on_health("tedge-mapper-c8y", &status("up", PID, 111));
        assert!(health.round_complete());
    }

    #[test]
    fn a_round_does_not_complete_without_the_broker() {
        let mut health = RunAllHealth::new(PID);
        health.start_round(at(110));
        assert!(!health.round_complete());
        assert_eq!(health.missing(), ["the MQTT broker"]);
        health.on_check_echo();
        assert!(health.round_complete());
    }

    #[test]
    fn a_stale_answer_does_not_count() {
        let mut health = RunAllHealth::new(PID);
        health.start_round(at(110));
        health.on_check_echo();
        health.on_health("tedge-agent", &status("up", PID, 100));
        assert!(!health.round_complete());
    }

    #[test]
    fn a_component_that_is_down_is_not_waited_for() {
        let mut health = RunAllHealth::new(PID);
        health.on_health("tedge-agent", &status("up", PID, 100));
        health.on_health("tedge-mapper-c8y", &status("up", PID, 100));
        health.on_health(
            "tedge-mapper-c8y",
            &json!({"status": "down", "pid": PID})
                .to_string()
                .into_bytes(),
        );

        health.start_round(at(110));
        health.on_check_echo();
        health.on_health("tedge-agent", &status("up", PID, 110));
        assert!(health.round_complete());

        // Once back up, it has to answer again
        health.on_health("tedge-mapper-c8y", &status("up", PID, 109));
        assert!(!health.round_complete());
    }

    #[test]
    fn a_status_from_another_process_is_ignored() {
        let mut health = RunAllHealth::new(PID);
        // Retained from the process systemd restarted
        health.on_health("tedge-mapper-c8y", &status("up", 7, 100));

        health.start_round(at(110));
        health.on_check_echo();
        assert!(health.round_complete());
    }

    #[test]
    fn an_invalid_status_counts_as_down() {
        let mut health = RunAllHealth::new(PID);
        health.on_health("tedge-agent", &status("up", PID, 100));
        health.on_health("tedge-agent", b"not json");

        health.start_round(at(110));
        health.on_check_echo();
        assert!(health.round_complete());
    }
}
