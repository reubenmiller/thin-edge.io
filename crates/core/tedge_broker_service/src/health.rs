//! The health status of tedge-broker, as every thin-edge.io service publishes it
//!
//! The broker registers itself as the service `tedge-broker` of the device
//! (`<topic_root>/<device>/service/tedge-broker`, `@type: service`), keeps its
//! health status retained on `.../status/health` (`up` once it serves clients,
//! `down` on a clean shutdown), and answers the health checks sent on
//! `.../cmd/health/check` of the service and of its device, as the other
//! services do with `tedge_health_ext`.
//!
//! Other services publish their health status with an MQTT client, and leave
//! `down` as their last will. The broker *is* the broker: it publishes its
//! messages from within, without a connection, and has no last will. When it
//! dies without a clean shutdown, its clients lose their connection, and it
//! publishes `up` again when it is restarted.

use bytes::Bytes;
use mqtt_channel::MqttMessage;
use serde_json::json;
use serde_json::Map;
use std::time::Duration;
use tedge_api::entity::EntityType;
use tedge_api::entity_store::EntityRegistrationMessage;
use tedge_api::health::ServiceHealthTopic;
use tedge_api::mqtt_topics::Channel;
use tedge_api::mqtt_topics::EntityTopicId;
use tedge_api::mqtt_topics::MqttSchema;
use tedge_api::mqtt_topics::OperationType;
use tedge_broker::LocalClient;
use tedge_config::TEdgeConfig;
use tedge_utils::timestamp::TimeFormat;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

/// The service name of the broker, in its topics and in the cloud
pub const SERVICE_NAME: &str = "tedge-broker";

/// Health checks waiting to be answered; more are answered with the same status
const CHECK_QUEUE: usize = 16;

/// How long the subscribers of the health status are given to receive `down`,
/// before the broker closes their connections
const DOWN_GRACE: Duration = Duration::from_millis(200);

/// The topics and messages of the broker's service, as set in tedge.toml
#[derive(Debug, Clone)]
pub struct ServiceHealth {
    registration: MqttMessage,
    health_topic: ServiceHealthTopic,
    /// The health check topics of the service and of its device
    check_topics: Vec<String>,
}

impl ServiceHealth {
    /// The service of the broker on the device set by `mqtt.device_topic_id`,
    /// under `mqtt.topic_root`, with the `service.type` and the
    /// `service.timestamp_format` of the other services. `None` when the
    /// device topic id does not follow the default topic scheme, as there is
    /// then no default topic for the service.
    pub fn from_tedge_config(config: &TEdgeConfig) -> Option<ServiceHealth> {
        let health = ServiceHealth::new(
            MqttSchema::with_root(config.mqtt.topic_root.clone()),
            &config.mqtt.device_topic_id,
            config.service.type_or_default(),
            config.service.timestamp_format,
        );
        if health.is_none() {
            warn!(
                "Not publishing the health status of {SERVICE_NAME}: mqtt.device_topic_id {} \
does not follow the default topic scheme (device/<name>//)",
                config.mqtt.device_topic_id
            );
        }
        health
    }

    fn new(
        mqtt_schema: MqttSchema,
        device: &EntityTopicId,
        service_type: &str,
        time_format: TimeFormat,
    ) -> Option<ServiceHealth> {
        let service = device.to_default_service_topic_id(SERVICE_NAME)?;

        // As tedge_health_ext registers the other services
        let mut twin_data = Map::new();
        twin_data.insert("type".to_string(), json!(service_type));
        twin_data.insert("name".to_string(), json!(SERVICE_NAME));
        let registration = EntityRegistrationMessage {
            topic_id: service.entity().clone(),
            external_id: None,
            r#type: EntityType::Service,
            parent: Some(device.clone()),
            health_endpoint: None,
            twin_data,
        }
        .to_mqtt_message(&mqtt_schema);

        let check = Channel::Command {
            operation: OperationType::Health,
            cmd_id: "check".to_string(),
        };
        let check_topics = [service.entity(), device]
            .into_iter()
            .map(|entity| mqtt_schema.topic_for(entity, &check).name)
            .collect();

        Some(ServiceHealth {
            registration,
            health_topic: ServiceHealthTopic::from_new_topic(&service, &mqtt_schema, time_format),
            check_topics,
        })
    }

    /// The topic of the health status
    pub fn health_topic(&self) -> &str {
        self.health_topic.as_str()
    }

    fn up(&self) -> MqttMessage {
        self.health_topic.up_message()
    }

    fn down(&self) -> MqttMessage {
        self.health_topic.down_message()
    }
}

/// Publishes the health status of the broker, and answers health checks
pub(crate) struct HealthResponder {
    client: LocalClient,
    health: ServiceHealth,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl HealthResponder {
    /// Registers the service, publishes `up`, and answers health checks until stopped
    pub fn start(client: LocalClient, health: ServiceHealth) -> HealthResponder {
        // Before `up`, so that whoever sees that can send a check
        let checks = client.subscribe(&health.check_topics, CHECK_QUEUE);
        publish(&client, &health.registration);
        publish(&client, &health.up());
        info!("Publishing the health status on {}", health.health_topic());

        let stop = CancellationToken::new();
        let task = tokio::spawn({
            let (client, health, stop) = (client.clone(), health.clone(), stop.clone());
            async move {
                let mut checks = match checks {
                    Ok(checks) => checks,
                    Err(err) => return warn!("Not answering health checks: {err}"),
                };
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        check = checks.recv() => {
                            if check.is_none() {
                                return;
                            }
                            // Checks received together get one answer
                            while checks.try_recv().is_some() {}
                            debug!("Answering a health check");
                            publish(&client, &health.up());
                        }
                    }
                }
            }
        });

        HealthResponder {
            client,
            health,
            stop,
            task,
        }
    }

    /// Stops answering health checks and publishes `down`, giving its
    /// subscribers a moment to receive it before the broker stops
    pub async fn stop(self) {
        self.stop.cancel();
        let _ = self.task.await;
        publish(&self.client, &self.health.down());
        if self.client.has_subscribers(self.health.health_topic()) {
            tokio::time::sleep(DOWN_GRACE).await;
        }
    }
}

fn publish(client: &LocalClient, message: &MqttMessage) {
    let payload = Bytes::copy_from_slice(message.payload_bytes());
    let (topic, qos) = (&message.topic.name, message.qos as u8);
    if let Err(err) = client.publish(topic, payload, qos, message.retain) {
        warn!("Failed to publish the health status: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tedge_broker::Config;
    use tedge_broker::LocalSubscription;
    use tedge_broker::RunningBroker;

    /// A broker that stores nothing, and a client of it
    async fn broker() -> (RunningBroker, LocalClient) {
        let any = "127.0.0.1:0".parse().unwrap();
        let mut config = Config::local(any, any, "/nonexistent".into());
        config.broker.jetstream = None;
        let broker = tedge_broker::start(config).await.unwrap();
        let client = broker.local_client().unwrap();
        (broker, client)
    }

    fn main_device() -> ServiceHealth {
        ServiceHealth::new(
            MqttSchema::default(),
            &EntityTopicId::default_main_device(),
            "service",
            TimeFormat::Unix,
        )
        .unwrap()
    }

    fn json(payload: &[u8]) -> Value {
        serde_json::from_slice(payload).unwrap()
    }

    async fn next(messages: &mut LocalSubscription) -> (String, Value) {
        let message = tokio::time::timeout(Duration::from_secs(5), messages.recv())
            .await
            .expect("timed out waiting for a message")
            .unwrap();
        (message.topic, json(&message.payload))
    }

    #[test]
    fn the_service_is_registered_as_the_other_services_are() {
        let health = main_device();
        let registration = &health.registration;
        assert_eq!(
            registration.topic.name,
            "te/device/main/service/tedge-broker"
        );
        assert!(registration.retain);
        assert_eq!(
            json(registration.payload_bytes()),
            serde_json::json!({
                "@type": "service",
                "@parent": "device/main//",
                "type": "service",
                "name": "tedge-broker",
            })
        );
        assert_eq!(
            health.health_topic(),
            "te/device/main/service/tedge-broker/status/health"
        );
        assert_eq!(
            health.check_topics,
            vec![
                "te/device/main/service/tedge-broker/cmd/health/check",
                "te/device/main///cmd/health/check",
            ]
        );
    }

    #[test]
    fn the_health_status_has_the_fields_of_the_other_services() {
        let health = main_device();
        let up = health.up();
        assert!(up.retain);
        assert_eq!(up.qos as u8, 1);
        let up = json(up.payload_bytes());
        assert_eq!(up["status"], "up");
        assert_eq!(up["pid"], std::process::id());
        assert!(up["time"].is_number(), "unix time expected: {up}");

        let down = health.down();
        assert!(down.retain);
        assert_eq!(json(down.payload_bytes())["status"], "down");
    }

    #[test]
    fn the_topic_root_device_and_timestamp_format_of_tedge_toml_are_used() {
        let config = TEdgeConfig::load_toml_str(
            "mqtt.topic_root = \"tedge\"\n\
             mqtt.device_topic_id = \"device/child1//\"\n\
             service.type = \"systemd\"\n\
             service.timestamp_format = \"rfc-3339\"\n",
        );
        let health = ServiceHealth::from_tedge_config(&config).unwrap();

        let registration = &health.registration;
        assert_eq!(
            registration.topic.name,
            "tedge/device/child1/service/tedge-broker"
        );
        let registration = json(registration.payload_bytes());
        assert_eq!(registration["@parent"], "device/child1//");
        assert_eq!(registration["type"], "systemd");
        assert_eq!(
            health.health_topic(),
            "tedge/device/child1/service/tedge-broker/status/health"
        );
        assert_eq!(
            health.check_topics,
            vec![
                "tedge/device/child1/service/tedge-broker/cmd/health/check",
                "tedge/device/child1///cmd/health/check",
            ]
        );
        assert!(json(health.up().payload_bytes())["time"].is_string());
    }

    #[test]
    fn there_is_no_service_for_a_device_outside_the_default_topic_scheme() {
        let config = TEdgeConfig::load_toml_str("mqtt.device_topic_id = \"a/b/c/d\"");
        assert!(ServiceHealth::from_tedge_config(&config).is_none());
    }

    #[tokio::test]
    async fn the_service_is_registered_and_up_once_started() {
        let (broker, client) = broker().await;
        let health = main_device();

        let responder = HealthResponder::start(client.clone(), health.clone());

        let registration = client
            .retained("te/device/main/service/tedge-broker")
            .unwrap();
        assert_eq!(json(&registration)["@type"], "service");
        let status = client.retained(health.health_topic()).unwrap();
        assert_eq!(json(&status)["status"], "up");
        responder.stop().await;
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn health_checks_of_the_service_and_of_its_device_are_answered() {
        let (broker, client) = broker().await;
        let health = main_device();
        let responder = HealthResponder::start(client.clone(), health.clone());
        let mut status = client.subscribe(&[health.health_topic()], 16).unwrap();

        for check in [
            "te/device/main/service/tedge-broker/cmd/health/check",
            "te/device/main///cmd/health/check",
        ] {
            client.publish(check, Bytes::new(), 0, false).unwrap();
            let (topic, payload) = next(&mut status).await;
            assert_eq!(topic, health.health_topic());
            assert_eq!(payload["status"], "up");
            assert_eq!(payload["pid"], std::process::id());
        }

        // Not the checks of other services
        client
            .publish(
                "te/device/main/service/tedge-agent/cmd/health/check",
                Bytes::new(),
                0,
                false,
            )
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), status.recv())
                .await
                .is_err(),
            "the broker answered the check of another service"
        );
        responder.stop().await;
        broker.stop().await.unwrap();
    }

    #[tokio::test]
    async fn the_status_is_down_once_stopped() {
        let (broker, client) = broker().await;
        let health = main_device();
        let responder = HealthResponder::start(client.clone(), health.clone());
        let mut status = client.subscribe(&[health.health_topic()], 16).unwrap();

        responder.stop().await;

        let (_, payload) = next(&mut status).await;
        assert_eq!(payload["status"], "down");
        let retained = client.retained(health.health_topic()).unwrap();
        assert_eq!(json(&retained)["status"], "down");

        // and checks are no longer answered
        client
            .publish(
                "te/device/main/service/tedge-broker/cmd/health/check",
                Bytes::new(),
                0,
                false,
            )
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), status.recv())
                .await
                .is_err(),
            "a stopped broker answered a health check"
        );
        broker.stop().await.unwrap();
    }
}
