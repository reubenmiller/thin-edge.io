use anyhow::Context;
use c8y_firmware_manager::FirmwareManagerBuilder;
use c8y_firmware_manager::FirmwareManagerConfig;
use tedge_actors::Runtime;
use tedge_api::mqtt_topics::DeviceTopicId;
use tedge_api::mqtt_topics::MqttSchema;
use tedge_api::mqtt_topics::Service;
use tedge_config::cli::CommonArgs;
use tedge_config::log_init;
use tedge_config::tedge_toml::mapper_config::C8yMapperConfig;
use tedge_config::tedge_toml::ProfileName;
use tedge_config::TEdgeConfig;
use tedge_downloader_ext::DownloaderActor;
use tedge_health_ext::HealthMonitorBuilder;
use tedge_mqtt_ext::MqttActorBuilder;
use tedge_signal_ext::SignalActor;
use tracing::error;
use tracing::warn;

const PLUGIN_NAME: &str = "c8y-firmware-plugin";

const AFTER_HELP_TEXT: &str = r#"`c8y-firmware-plugin` subscribes to `c8y/s/ds` listening for firmware operation requests (message `515`).
Notifying the Cumulocity tenant of their progress (messages `501`, `502` and `503`).
During a successful operation, `c8y-firmware-plugin` updates the installed firmware info in Cumulocity tenant with SmartREST message `115`.

The thin-edge `CONFIG_DIR` is used to find where:
  * to store temporary files on download: `tedge config get tmp.path`,
  * to log operation errors and progress: `tedge config get log.path`,
  * to connect the MQTT bus: `tedge config get mqtt.bind.port`,
  * to timeout pending operations: `tedge config get firmware.child.update.timeout"#;

#[derive(Debug, clap::Parser)]
#[clap(
name = clap::crate_name!(),
version = clap::crate_version!(),
about = clap::crate_description!(),
after_help = AFTER_HELP_TEXT
)]
pub struct FirmwarePluginOpt {
    /// Create required directories
    #[clap(short, long)]
    pub init: bool,

    #[command(flatten)]
    pub common: CommonArgs,

    #[clap(long, env = "TEDGE_CLOUD_PROFILE", hide = true)]
    pub profile: Option<ProfileName>,
}

pub async fn run(firmware_plugin_opt: FirmwarePluginOpt) -> Result<(), anyhow::Error> {
    let config_dir = &firmware_plugin_opt.common.config_dir;
    log_init(
        "c8y-firmware-plugin",
        &firmware_plugin_opt.common.log_args,
        config_dir,
    )?;

    let tedge_config = tedge_config::TEdgeConfig::load(config_dir).await?;
    let c8y_profile = firmware_plugin_opt.profile;
    let c8y_config = tedge_config.mapper_config(&c8y_profile)?;

    if firmware_plugin_opt.init {
        warn!("This --init option has been deprecated and will be removed in a future release");
        Ok(())
    } else if has_operation_checks(&c8y_config) {
        // Not an error for systemd, which would restart this service again and again
        error!(
            "Not started: this service does not run the checks of `c8y.operations.checks`, \
             and would handle firmware operations which they refuse. \
             Use a firmware_update workflow of tedge-agent on the child devices instead"
        );
        Ok(())
    } else {
        run_with(&tedge_config, &c8y_config).await
    }
}

fn has_operation_checks(c8y_config: &C8yMapperConfig) -> bool {
    let checks = &c8y_config.cloud_specific.operations.checks;
    // `tedge config set` stores an empty value as a list of one empty name
    checks.0.iter().any(|check| !check.trim().is_empty())
}

async fn run_with(
    tedge_config: &TEdgeConfig,
    c8y_config: &C8yMapperConfig,
) -> Result<(), anyhow::Error> {
    let mut runtime = Runtime::new();

    // Create actor instances
    let mqtt_config = tedge_config.mqtt_config()?;
    let identity = tedge_config.http.client.auth.identity()?;
    let cloud_root_certs = tedge_config.cloud_root_certs().await?;
    let mut downloader_actor = DownloaderActor::new(identity, cloud_root_certs).builder();
    let mut mqtt_actor = MqttActorBuilder::new(mqtt_config.clone().with_session_name(PLUGIN_NAME));

    //Instantiate health monitor actor
    // TODO: take a user-configurable service topic id
    let mqtt_device_topic_id = &tedge_config.mqtt.device_topic_id;

    let service_topic_id = mqtt_device_topic_id
        .to_default_service_topic_id(PLUGIN_NAME)
        .with_context(|| {
            format!(
                "Device topic id {mqtt_device_topic_id} currently needs default scheme, e.g: 'device/DEVICE_NAME//'",
            )
        })?;
    let service = Service {
        service_topic_id,
        device_topic_id: DeviceTopicId::new(mqtt_device_topic_id.clone()),
    };
    let mqtt_schema = MqttSchema::with_root(tedge_config.mqtt.topic_root.to_string());
    let health_actor = HealthMonitorBuilder::from_service_topic_id(
        service,
        &mut mqtt_actor,
        &mqtt_schema,
        &tedge_config.service,
    );

    // Instantiate firmware manager actor
    let firmware_manager_config =
        FirmwareManagerConfig::from_tedge_config(tedge_config, c8y_config)?;
    FirmwareManagerBuilder::init(&firmware_manager_config.data_dir).await?;
    let firmware_actor = FirmwareManagerBuilder::try_new(
        firmware_manager_config,
        &mut mqtt_actor,
        &mut downloader_actor,
    )?;

    // Shutdown on SIGINT
    let signal_actor = SignalActor::builder(&runtime.get_handle());

    // Run the actors
    runtime.spawn(signal_actor).await?;
    runtime.spawn(mqtt_actor).await?;
    runtime.spawn(downloader_actor).await?;
    runtime.spawn(firmware_actor).await?;
    runtime.spawn(health_actor).await?;

    runtime.run_to_completion().await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::time::Duration;
    use tedge_test_utils::fs::TempTedgeDir;

    #[tokio::test]
    async fn stops_without_handling_any_operation_when_operations_have_to_be_checked() {
        let dir = TempTedgeDir::new();
        dir.file("tedge.toml")
            .with_raw_content("[c8y.operations]\nchecks = [\"signature\"]\n");
        let config_dir = dir.path().as_str();
        let options =
            FirmwarePluginOpt::parse_from(["c8y-firmware-plugin", "--config-dir", config_dir]);

        let result = tokio::time::timeout(Duration::from_secs(5), run(options)).await;

        result
            .expect("the plugin stops by itself")
            .expect("it stops without an error, so it is not restarted");
    }
}
