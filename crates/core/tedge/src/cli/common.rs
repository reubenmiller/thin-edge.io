use anyhow::Context;
use clap_complete::ArgValueCandidates;
use clap_complete::CompletionCandidate;
use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use tedge_config::get_config_dir;
use tedge_config::tedge_toml::ProfileName;
use tedge_config::tedge_toml::ReadableKey;
use tedge_config::TEdgeConfig;
use tedge_system_services::SystemService;
use tedge_system_services::SystemServiceError;
use tedge_system_services::SystemServiceManager;
use tracing::debug;

#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
#[clap(rename_all = "snake_case")]
pub enum CloudArg {
    #[cfg(feature = "c8y")]
    C8y {
        /// The cloud profile you wish to use
        ///
        /// [env: TEDGE_CLOUD_PROFILE]
        #[clap(long)]
        #[arg(add(ArgValueCandidates::new(profile_completions)))]
        profile: Option<ProfileName>,
    },
    #[cfg(feature = "azure")]
    Az {
        /// The cloud profile you wish to use
        ///
        /// [env: TEDGE_CLOUD_PROFILE]
        #[clap(long)]
        #[arg(add(ArgValueCandidates::new(profile_completions)))]
        profile: Option<ProfileName>,
    },
    #[cfg(feature = "aws")]
    Aws {
        /// The cloud profile you wish to use
        ///
        /// [env: TEDGE_CLOUD_PROFILE]
        #[clap(long)]
        #[arg(add(ArgValueCandidates::new(profile_completions)))]
        profile: Option<ProfileName>,
    },
}

/// A free-form cloud/mapper name for `tedge connect`, which accepts both
/// built-in cloud names (c8y, az, aws) and custom mapper names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectCloudArg {
    pub name: String,
    pub profile: Option<ProfileName>,
}

impl ConnectCloudArg {
    pub fn into_cloud(self) -> Cloud {
        match resolve_cloud(&self.name, self.profile) {
            Some(cloud) => cloud,
            None => Cloud::Custom(self.name),
        }
    }
}

impl TryFrom<CloudArg> for Cloud {
    type Error = anyhow::Error;

    fn try_from(args: CloudArg) -> Result<Self, Self::Error> {
        args.try_with_profile_and_env()
    }
}

impl CloudArg {
    fn try_with_profile_and_env(self) -> anyhow::Result<Cloud> {
        let read_env = || {
            let env = "TEDGE_CLOUD_PROFILE";
            match std::env::var(env).as_deref() {
                Ok("") => Ok(None),
                Ok(var) => var
                    .parse()
                    .with_context(|| {
                        format!("Parsing profile from environment variable {env}={var:?}")
                    })
                    .map(Some),
                _ => Ok(None),
            }
        };
        match self {
            #[cfg(feature = "aws")]
            Self::Aws {
                profile: Some(profile),
            } => Ok(Cloud::aws(Some(profile))),
            #[cfg(feature = "azure")]
            Self::Az {
                profile: Some(profile),
            } => Ok(Cloud::az(Some(profile))),
            #[cfg(feature = "c8y")]
            Self::C8y {
                profile: Some(profile),
            } => Ok(Cloud::c8y(Some(profile))),
            #[cfg(feature = "aws")]
            Self::Aws { profile: None } => Ok(Cloud::aws(read_env()?)),
            #[cfg(feature = "azure")]
            Self::Az { profile: None } => Ok(Cloud::az(read_env()?)),
            #[cfg(feature = "c8y")]
            Self::C8y { profile: None } => Ok(Cloud::c8y(read_env()?)),
        }
    }
}

pub type Cloud = MaybeBorrowedCloud<'static>;

pub type CloudBorrow<'a> = MaybeBorrowedCloud<'a>;

#[derive(Clone, Debug, strum_macros::IntoStaticStr, PartialEq, Eq)]
pub enum MaybeBorrowedCloud<'a> {
    #[strum(serialize = "Cumulocity")]
    #[cfg(feature = "c8y")]
    C8y(Option<Cow<'a, ProfileName>>),
    #[cfg(feature = "azure")]
    Azure(Option<Cow<'a, ProfileName>>),
    #[cfg(feature = "aws")]
    Aws(Option<Cow<'a, ProfileName>>),
    #[strum(serialize = "custom")]
    Custom(String),
}

impl fmt::Display for MaybeBorrowedCloud<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "c8y")]
            Self::C8y(_) => write!(f, "Cumulocity"),
            #[cfg(feature = "azure")]
            Self::Azure(_) => write!(f, "Azure"),
            #[cfg(feature = "aws")]
            Self::Aws(_) => write!(f, "Aws"),
            Self::Custom(name) => write!(f, "{name}"),
        }
    }
}

impl<'a> From<&'a MaybeBorrowedCloud<'a>> for tedge_config::tedge_toml::Cloud<'a> {
    fn from(value: &'a MaybeBorrowedCloud<'a>) -> tedge_config::tedge_toml::Cloud<'a> {
        match value {
            #[cfg(feature = "c8y")]
            MaybeBorrowedCloud::C8y(p) => tedge_config::tedge_toml::Cloud::C8y(p.as_deref()),
            #[cfg(feature = "azure")]
            MaybeBorrowedCloud::Azure(p) => tedge_config::tedge_toml::Cloud::Az(p.as_deref()),
            #[cfg(feature = "aws")]
            MaybeBorrowedCloud::Aws(p) => tedge_config::tedge_toml::Cloud::Aws(p.as_deref()),
            MaybeBorrowedCloud::Custom(_) => {
                unreachable!("Custom mappers do not have a tedge_toml::Cloud representation")
            }
        }
    }
}

impl Cloud {
    #[cfg(feature = "c8y")]
    pub fn c8y(profile: Option<ProfileName>) -> Self {
        Self::C8y(profile.map(Cow::Owned))
    }

    #[cfg(feature = "azure")]
    pub fn az(profile: Option<ProfileName>) -> Self {
        Self::Azure(profile.map(Cow::Owned))
    }

    #[cfg(feature = "aws")]
    pub fn aws(profile: Option<ProfileName>) -> Self {
        Self::Aws(profile.map(Cow::Owned))
    }
}

/// Resolve a cloud name string to a known `Cloud`, or `None` for custom mappers.
pub fn resolve_cloud(name: &str, profile: Option<ProfileName>) -> Option<Cloud> {
    // If no explicit profile is given and the name looks like `<cloud>.<profile>`,
    // split and treat the second segment as the profile name.
    if profile.is_none() {
        if let Some((cloud, profile_str)) = name.split_once('.') {
            if let Ok(parsed_profile) = profile_str.parse::<ProfileName>() {
                return resolve_cloud(cloud, Some(parsed_profile));
            }
        }
    }

    match name {
        #[cfg(feature = "c8y")]
        "c8y" => Some(Cloud::c8y(profile)),
        #[cfg(feature = "aws")]
        "aws" => Some(Cloud::aws(profile)),
        #[cfg(feature = "azure")]
        "az" => Some(Cloud::az(profile)),
        _ => None,
    }
}

impl<'a> CloudBorrow<'a> {
    #[cfg(feature = "c8y")]
    pub fn c8y_borrowed(profile: Option<&'a ProfileName>) -> Self {
        Self::C8y(profile.map(Cow::Borrowed))
    }
    #[cfg(feature = "azure")]
    pub fn az_borrowed(profile: Option<&'a ProfileName>) -> Self {
        Self::Azure(profile.map(Cow::Borrowed))
    }
    #[cfg(feature = "aws")]
    pub fn aws_borrowed(profile: Option<&'a ProfileName>) -> Self {
        Self::Aws(profile.map(Cow::Borrowed))
    }
}

impl MaybeBorrowedCloud<'_> {
    pub fn mapper_service(&self) -> SystemService<'_> {
        match self {
            #[cfg(feature = "aws")]
            Self::Aws(profile) => SystemService {
                name: "tedge-mapper-aws",
                profile: profile.as_deref(),
            },
            #[cfg(feature = "azure")]
            Self::Azure(profile) => SystemService {
                name: "tedge-mapper-az",
                profile: profile.as_deref(),
            },
            #[cfg(feature = "c8y")]
            Self::C8y(profile) => SystemService {
                name: "tedge-mapper-c8y",
                profile: profile.as_deref(),
            },
            Self::Custom(_) => {
                unreachable!("mapper_service is not used for custom mappers")
            }
        }
    }

    pub fn mosquitto_config_filename(&self) -> Cow<'static, str> {
        match self {
            #[cfg(feature = "c8y")]
            Self::C8y(None) => "c8y-bridge.conf".into(),
            #[cfg(feature = "c8y")]
            Self::C8y(Some(profile)) => format!("c8y@{profile}-bridge.conf").into(),
            #[cfg(feature = "aws")]
            Self::Aws(None) => "aws-bridge.conf".into(),
            #[cfg(feature = "aws")]
            Self::Aws(Some(profile)) => format!("aws@{profile}-bridge.conf").into(),
            #[cfg(feature = "azure")]
            Self::Azure(None) => "az-bridge.conf".into(),
            #[cfg(feature = "azure")]
            Self::Azure(Some(profile)) => format!("az@{profile}-bridge.conf").into(),
            Self::Custom(name) => format!("{name}-bridge.conf").into(),
        }
    }

    pub fn profile_name(&self) -> Option<&ProfileName> {
        match self {
            #[cfg(feature = "c8y")]
            Self::C8y(profile) => profile.as_deref(),
            #[cfg(feature = "aws")]
            Self::Aws(profile) => profile.as_deref(),
            #[cfg(feature = "azure")]
            Self::Azure(profile) => profile.as_deref(),
            Self::Custom(_) => None,
        }
    }
}

/// (Best-effort) tab-completion values for profile names
///
/// This will infer the profile names from the various cloud configurations.
/// It would be significantly more complicated to try and do per-cloud
/// completions, and would likely provide no real value to anyone.
///
/// It will use the configuration directory as set by the
/// `TEDGE_CONFIGURATION_DIR` environment variable, or `/etc/tedge` if
/// that is not set
/// Completion candidates for mapper name arguments.
///
/// Scans the `mappers/` directory under `TEDGE_CONFIG_DIR` (or the compiled-in
/// default) and returns subdirectory names.
pub fn mapper_name_completions() -> Vec<CompletionCandidate> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(mapper_name_completions_for_config_dir(get_config_dir()))
    })
}

async fn mapper_name_completions_for_config_dir(dir: impl AsRef<Path>) -> Vec<CompletionCandidate> {
    let mappers_root = dir.as_ref().join("mappers");
    let Ok(mut entries) = tokio::fs::read_dir(&mappers_root).await else {
        return vec![];
    };
    let mut names = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(ft) = entry.file_type().await else {
            continue;
        };
        if ft.is_dir() {
            names.push(CompletionCandidate::new(
                entry.file_name().to_string_lossy().into_owned(),
            ));
        }
    }
    names.sort_by(|a, b| a.get_value().cmp(b.get_value()));
    names
}

/// Completion candidates for `tedge mapper config get`.
///
/// The argument format is `<mapper-name>.<key>`, so completions are:
/// - For built-in clouds (`c8y`, `az`, `aws` + profiles): the `tedge.toml`
///   config keys from `ReadableKey` matching that cloud prefix.
/// - For custom mappers (on-disk only): the cross-product of the mapper name
///   and the custom mapper schema keys.
pub fn mapper_config_key_completions() -> Vec<CompletionCandidate> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(mapper_config_key_completions_for_config_dir(
            get_config_dir(),
        ))
    })
}

/// Returns `true` if `name` is a known built-in cloud name.
pub fn is_builtin_cloud(name: &str) -> bool {
    #[cfg(feature = "c8y")]
    if name == "c8y" {
        return true;
    }
    #[cfg(feature = "azure")]
    if name == "az" {
        return true;
    }
    #[cfg(feature = "aws")]
    if name == "aws" {
        return true;
    }
    let _ = name;
    false
}

async fn mapper_config_key_completions_for_config_dir(
    dir: impl AsRef<Path>,
) -> Vec<CompletionCandidate> {
    let mut candidates = Vec::new();

    let readable_completions: Vec<_> = ReadableKey::completions()
        .into_iter()
        .map(|c| {
            let key = c.get_value().to_str().unwrap_or_default().to_string();
            (key, c)
        })
        .collect();

    // Non-profiled built-in clouds: offer the real tedge.toml config keys
    // directly (e.g. `c8y.url`, `c8y.smartrest.templates`), excluding
    // profile-qualified variants (`c8y.profiles.*.url`).
    for (key, _) in &readable_completions {
        let first = key.split('.').next().unwrap_or_default();
        if !is_builtin_cloud(first) {
            continue;
        }
        if !key.contains(".profiles.") {
            candidates.push(CompletionCandidate::new(key));
        }
    }

    let disk_names = mapper_name_completions_for_config_dir(&dir).await;
    let schema_keys = tedge_mapper::custom_mapper_resolve::custom_mapper_schema_keys();

    for name in &disk_names {
        let name_str = name.get_value().to_str().unwrap_or_default();
        let first_segment = name_str.split('.').next().unwrap_or(name_str);

        if is_builtin_cloud(first_segment) {
            if name_str == first_segment {
                // Non-profiled built-in (e.g. "c8y") — already covered above.
                continue;
            }
            // Profiled built-in cloud (e.g. "c8y.new"): rewrite non-profiled
            // ReadableKey keys for this cloud by inserting the profile name.
            // `c8y.url` → `c8y.new.url`, `c8y.device.cert_path` → `c8y.new.device.cert_path`
            let profile = &name_str[first_segment.len() + 1..]; // e.g. "new"
            for (key, _c) in &readable_completions {
                if key.split('.').next() == Some(first_segment) && !key.contains(".profiles.") {
                    // key = "c8y.url" → suffix = "url"
                    let suffix = &key[first_segment.len() + 1..];
                    candidates.push(CompletionCandidate::new(format!(
                        "{first_segment}.{profile}.{suffix}"
                    )));
                }
            }
        } else {
            // Custom mapper: cross-product of name × schema keys.
            for key in &schema_keys {
                candidates.push(CompletionCandidate::new(format!("{name_str}.{key}")));
            }
        }
    }

    candidates
}

pub fn profile_completions() -> Vec<CompletionCandidate> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(profile_completions_for_config_dir(get_config_dir()))
    })
}

async fn profile_completions_for_config_dir(dir: impl AsRef<Path>) -> Vec<CompletionCandidate> {
    let Ok(tc) = TEdgeConfig::load(dir).await else {
        return vec![];
    };
    tc.c8y_keys_str()
        .flatten()
        .map(CompletionCandidate::new)
        .chain(tc.az_keys_str().flatten().map(CompletionCandidate::new))
        .chain(tc.aws_keys_str().flatten().map(CompletionCandidate::new))
        .collect()
}

/// The init service that runs all the thin-edge components in one process (`tedge run all`)
pub const RUN_ALL_SERVICE: &str = "tedge";

/// The service of `tedge-broker`, which replaces mosquitto
pub const TEDGE_BROKER_SERVICE: &str = "tedge-broker";

/// The service of the local MQTT broker: `tedge-broker` when its service is in use,
/// otherwise mosquitto. `None` when the broker runs inside `tedge run all`
/// (`broker.enable`), which restarts with the [RUN_ALL_SERVICE].
///
/// The `tedge-broker` service is in use when it is active or enabled: an enabled
/// service that has failed, or that is waiting to be restarted, is still the broker
/// of the device, and restarting mosquitto would make it lose the MQTT port.
///
/// With `broker.enable`, mosquitto is never returned, even when `tedge run all`
/// is not visibly running (started from a terminal, or the [RUN_ALL_SERVICE] waiting
/// to be restarted): starting and enabling mosquitto would make it compete
/// with the embedded broker for the MQTT port.
pub async fn mqtt_broker_service(
    service_manager: &dyn SystemServiceManager,
    config: &TEdgeConfig,
) -> Option<&'static str> {
    if config.broker.enable {
        return None;
    }
    if replaces(service_manager, TEDGE_BROKER_SERVICE, "mosquitto").await {
        Some(TEDGE_BROKER_SERVICE)
    } else {
        Some("mosquitto")
    }
}

/// Returns true when a service is active or enabled.
///
/// A failure to query the init system counts as no. When `system.toml` does not define
/// the `is_enabled` action (files written before it existed), only `is_active` is used.
pub async fn is_service_in_use(
    service_manager: &dyn SystemServiceManager,
    service: SystemService<'_>,
) -> bool {
    match service_manager.is_service_running(service).await {
        Ok(true) => return true,
        Ok(false) => (),
        Err(err) => debug!("Failed to check whether the '{service}' service is active: {err}"),
    }
    match service_manager.is_service_enabled(service).await {
        Ok(enabled) => enabled,
        Err(err) => {
            debug!("Failed to check whether the '{service}' service is enabled: {err}");
            false
        }
    }
}

/// Returns true when `service` is in use in place of `replaced`, with which it never runs
/// at the same time.
///
/// An init system that cannot tell which services are enabled may not know which ones exist
/// either: with s6, tedgectl reports any unknown service as active. So if it does that, and
/// reports both as active, `replaced` is the one in use, as in the versions without `service`.
/// Otherwise, both are active when `replaced` is an alias of `service`.
async fn replaces(
    service_manager: &dyn SystemServiceManager,
    service: &str,
    replaced: &str,
) -> bool {
    let service = SystemService::new(service);
    if !is_service_in_use(service_manager, service).await {
        return false;
    }
    let knows_enabled = !matches!(
        service_manager.is_service_enabled(service).await,
        Err(SystemServiceError::UnsupportedAction { .. })
    );
    if knows_enabled {
        return true;
    }
    for name in [replaced, NO_SUCH_SERVICE] {
        let running = service_manager.is_service_running(SystemService::new(name));
        if !matches!(running.await, Ok(true)) {
            return true;
        }
    }
    false
}

/// A service that no device has
const NO_SUCH_SERVICE: &str = "tedge-no-such-service";

/// Fails when the cloud bridges are to run in mosquitto (`mqtt.bridge.built_in = false`)
/// but the local broker is tedge-broker, which does not read the mosquitto bridge configuration
/// and would leave the device without any cloud connection.
pub async fn fail_if_mosquitto_bridge_is_unsupported(
    service_manager: &dyn SystemServiceManager,
    config: &TEdgeConfig,
) -> anyhow::Result<()> {
    if config.mqtt.bridge.built_in {
        return Ok(());
    }
    let broker = match mqtt_broker_service(service_manager, config).await {
        Some("mosquitto") => return Ok(()),
        Some(broker) => broker.to_string(),
        None => format!("tedge-broker (broker.enable, run by {RUN_ALL_SERVICE} run all)"),
    };
    anyhow::bail!(
        "The local MQTT broker is {broker}, which does not support the mosquitto bridge \
        (mqtt.bridge.built_in = false).\n\
        Use the built-in bridge instead: tedge config set mqtt.bridge.built_in true"
    )
}

/// Returns true when the thin-edge components run inside `tedge run all`,
/// i.e. when the [RUN_ALL_SERVICE] init service is active or enabled.
///
/// An enabled [RUN_ALL_SERVICE] that has failed or is waiting to be restarted still
/// owns the components: starting one of their own services would stop it, as they conflict.
/// A failure to query the init system is treated as not in use,
/// so the caller falls back to managing the per-component services.
pub async fn is_run_all_active(service_manager: &dyn SystemServiceManager) -> bool {
    replaces(service_manager, RUN_ALL_SERVICE, "tedge-agent").await
}

/// Returns true when the thin-edge components are to run inside `tedge run all`:
/// when the [RUN_ALL_SERVICE] is active or enabled, or when it hosts the MQTT broker (`broker.enable`).
///
/// With `broker.enable`, the per-component services are never started, even when the [RUN_ALL_SERVICE]
/// is not visibly running (waiting to be restarted, or `tedge run all` started from a terminal):
/// they conflict with the [RUN_ALL_SERVICE], and none of them hosts the broker.
pub async fn components_run_in_run_all(
    service_manager: &dyn SystemServiceManager,
    config: &TEdgeConfig,
) -> bool {
    config.broker.enable || is_run_all_active(service_manager).await
}

/// A [SystemServiceManager] recording the actions it is asked to run, for unit tests
#[cfg(test)]
pub(crate) mod test_service_manager {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::sync::Mutex;
    use tedge_system_services::ExecCommand;
    use tedge_system_services::ServiceCommandOutcome;
    use tedge_system_services::SystemService;
    use tedge_system_services::SystemServiceError;
    use tedge_system_services::SystemServiceManager;

    #[derive(Debug, Default)]
    pub struct RecordingServiceManager {
        /// Services reported as active; `None` makes every status query fail
        pub active: Option<Vec<String>>,
        /// Services reported as enabled; `None` reports `is_enabled` as not defined
        pub enabled: Option<Vec<String>>,
        /// The actions run so far, formatted as `<action> <service>`
        pub actions: Mutex<Vec<String>>,
        /// Executables reported as installed
        pub installed: Vec<String>,
    }

    impl RecordingServiceManager {
        pub fn with_active(services: &[&str]) -> Self {
            Self {
                active: Some(services.iter().map(|s| s.to_string()).collect()),
                ..Self::default()
            }
        }

        pub fn with_enabled(self, services: &[&str]) -> Self {
            Self {
                enabled: Some(services.iter().map(|s| s.to_string()).collect()),
                ..self
            }
        }

        pub fn failing_status_queries() -> Self {
            Self::default()
        }

        pub fn actions(&self) -> Vec<String> {
            self.actions.lock().unwrap().clone()
        }

        pub fn with_installed(self, executables: &[&str]) -> Self {
            Self {
                installed: executables.iter().map(|e| e.to_string()).collect(),
                ..self
            }
        }
    }

    #[async_trait::async_trait]
    impl SystemServiceManager for RecordingServiceManager {
        fn name(&self) -> &str {
            "test"
        }

        async fn check_operational(&self) -> Result<(), SystemServiceError> {
            Ok(())
        }

        fn action_command(
            &self,
            action: &str,
            service: SystemService<'_>,
        ) -> Result<ExecCommand, SystemServiceError> {
            Err(SystemServiceError::ServiceManagerUnavailable {
                cmd: format!("{action} {service}"),
                name: "test".to_string(),
            })
        }

        async fn run_action(
            &self,
            action: &str,
            service: SystemService<'_>,
        ) -> Result<ServiceCommandOutcome, SystemServiceError> {
            let service_command = format!("{action} {service}");
            self.actions.lock().unwrap().push(service_command.clone());
            Ok(ServiceCommandOutcome {
                service_command,
                status: ExitStatus::from_raw(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        async fn is_service_running(
            &self,
            service: SystemService<'_>,
        ) -> Result<bool, SystemServiceError> {
            match &self.active {
                Some(active) => Ok(active.contains(&service.to_string())),
                None => Err(SystemServiceError::ServiceManagerUnavailable {
                    cmd: format!("is_active {service}"),
                    name: "test".to_string(),
                }),
            }
        }

        async fn is_service_enabled(
            &self,
            service: SystemService<'_>,
        ) -> Result<bool, SystemServiceError> {
            match &self.enabled {
                Some(enabled) => Ok(enabled.contains(&service.to_string())),
                None => Err(SystemServiceError::UnsupportedAction {
                    action: "is_enabled".to_string(),
                    manager: "test".to_string(),
                    defined: "is_active".to_string(),
                    path: "system.toml".into(),
                }),
            }
        }

        async fn has_executable(&self, executable: &str) -> bool {
            self.installed.iter().any(|e| e == executable)
        }
    }
}

#[cfg(test)]
mod tests {
    use tedge_config::TEdgeConfig;
    use tedge_test_utils::fs::TempTedgeDir;
    use test_case::test_case;

    use crate::cli::common::components_run_in_run_all;
    use crate::cli::common::fail_if_mosquitto_bridge_is_unsupported;
    use crate::cli::common::is_run_all_active;
    use crate::cli::common::mapper_config_key_completions_for_config_dir;
    use crate::cli::common::mqtt_broker_service;
    use crate::cli::common::profile_completions_for_config_dir;
    use crate::cli::common::test_service_manager::RecordingServiceManager;
    use crate::cli::common::NO_SUCH_SERVICE;

    #[tokio::test]
    async fn run_all_is_active_when_the_tedge_service_is_active() {
        let manager = RecordingServiceManager::with_active(&["mosquitto", "tedge"]);
        assert!(is_run_all_active(&manager).await);
    }

    #[tokio::test]
    async fn run_all_is_not_active_when_only_component_services_are_active() {
        let manager =
            RecordingServiceManager::with_active(&["mosquitto", "tedge-agent", "tedge-mapper-c8y"]);
        assert!(!is_run_all_active(&manager).await);
    }

    #[tokio::test]
    async fn run_all_is_not_active_when_the_status_query_fails() {
        let manager = RecordingServiceManager::failing_status_queries();
        assert!(!is_run_all_active(&manager).await);
    }

    #[tokio::test]
    async fn checking_run_all_runs_no_service_action() {
        let manager = RecordingServiceManager::with_active(&["tedge"]);
        is_run_all_active(&manager).await;
        assert!(manager.actions().is_empty());
    }

    #[test_case("broker.enable = true", &[], true; "broker in run all, not active")]
    #[test_case("broker.enable = true", &["tedge"], true; "broker in run all, active")]
    #[test_case("", &["tedge"], true; "run all active")]
    #[test_case("", &["tedge-agent", "tedge-broker"], false; "component services")]
    #[tokio::test]
    async fn the_components_run_in_run_all_when_it_is_active_or_hosts_the_broker(
        toml: &str,
        active: &[&str],
        expected: bool,
    ) {
        let ttd = TempTedgeDir::new();
        let config = TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), toml);
        let manager = RecordingServiceManager::with_active(active);

        assert_eq!(components_run_in_run_all(&manager, &config).await, expected);
        assert!(manager.actions().is_empty());
    }

    #[test_case(&["tedge"]; "run all active")]
    #[test_case(&[]; "run all not active")]
    #[test_case(&["tedge-broker"]; "tedge-broker active")]
    #[tokio::test]
    async fn the_broker_of_run_all_is_never_mosquitto(active: &[&str]) {
        let ttd = TempTedgeDir::new();
        let config = TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), "broker.enable = true");
        let manager = RecordingServiceManager::with_active(active);

        assert_eq!(mqtt_broker_service(&manager, &config).await, None);
    }

    #[test_case(&["tedge-broker"], Some("tedge-broker"); "tedge-broker active")]
    #[test_case(&["tedge"], Some("mosquitto"); "run all without broker")]
    #[test_case(&[], Some("mosquitto"); "nothing active")]
    #[tokio::test]
    async fn the_broker_service_without_broker_enable(
        active: &[&str],
        expected: Option<&'static str>,
    ) {
        let ttd = TempTedgeDir::new();
        let config = TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), "");
        let manager = RecordingServiceManager::with_active(active);

        assert_eq!(mqtt_broker_service(&manager, &config).await, expected);
    }

    #[test_case(&[], &["tedge-broker"], Some("tedge-broker"); "tedge-broker enabled but failed")]
    #[test_case(&[], &["mosquitto", "tedge-broker"], Some("tedge-broker"); "both enabled")]
    #[test_case(&["mosquitto"], &["mosquitto"], Some("mosquitto"); "mosquitto enabled")]
    #[test_case(&[], &[], Some("mosquitto"); "nothing enabled")]
    #[tokio::test]
    async fn an_enabled_tedge_broker_is_the_broker_even_when_not_running(
        active: &[&str],
        enabled: &[&str],
        expected: Option<&'static str>,
    ) {
        let ttd = TempTedgeDir::new();
        let config = TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), "");
        let manager = RecordingServiceManager::with_active(active).with_enabled(enabled);

        assert_eq!(mqtt_broker_service(&manager, &config).await, expected);
        assert!(manager.actions().is_empty());
    }

    #[tokio::test]
    async fn without_is_enabled_only_an_active_tedge_broker_is_the_broker() {
        let ttd = TempTedgeDir::new();
        let config = TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), "");
        // `enabled: None`: system.toml does not define is_enabled
        let manager = RecordingServiceManager::with_active(&[]);
        assert_eq!(
            mqtt_broker_service(&manager, &config).await,
            Some("mosquitto")
        );
    }

    /// As tedgectl with s6: a device with mosquitto keeps it when thin-edge.io is upgraded
    #[tokio::test]
    async fn an_init_system_that_reports_every_service_as_active_keeps_mosquitto() {
        let ttd = TempTedgeDir::new();
        let config =
            TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), "mqtt.bridge.built_in = false");
        let all = &[
            "mosquitto",
            "tedge-broker",
            "tedge-agent",
            "tedge",
            NO_SUCH_SERVICE,
        ];
        let manager = RecordingServiceManager::with_active(all);

        assert_eq!(
            mqtt_broker_service(&manager, &config).await,
            Some("mosquitto")
        );
        assert!(!is_run_all_active(&manager).await);
        fail_if_mosquitto_bridge_is_unsupported(&manager, &config)
            .await
            .unwrap();

        // One that knows better is believed
        let manager = RecordingServiceManager::with_active(all).with_enabled(&["tedge-broker"]);
        assert_eq!(
            mqtt_broker_service(&manager, &config).await,
            Some("tedge-broker")
        );
    }

    /// With systemd, and a system.toml written before `is_enabled` existed
    #[tokio::test]
    async fn tedge_broker_is_the_broker_also_when_mosquitto_is_an_alias_of_it() {
        let ttd = TempTedgeDir::new();
        let config = TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), "");
        let manager = RecordingServiceManager::with_active(&["mosquitto", "tedge-broker"]);
        assert_eq!(
            mqtt_broker_service(&manager, &config).await,
            Some("tedge-broker")
        );
    }

    #[tokio::test]
    async fn run_all_is_in_use_when_the_tedge_service_is_enabled_but_not_running() {
        let manager = RecordingServiceManager::with_active(&[]).with_enabled(&["tedge"]);
        assert!(is_run_all_active(&manager).await);

        let manager = RecordingServiceManager::with_active(&[]).with_enabled(&["tedge-agent"]);
        assert!(!is_run_all_active(&manager).await);
    }

    #[test_case("mqtt.bridge.built_in = false\nbroker.enable = true", &[], false; "run all broker")]
    #[test_case("mqtt.bridge.built_in = false", &["tedge-broker"], false; "tedge-broker")]
    #[test_case("mqtt.bridge.built_in = false", &[], true; "mosquitto")]
    #[test_case("broker.enable = true", &[], true; "built-in bridge with run all broker")]
    #[test_case("", &["tedge-broker"], true; "built-in bridge with tedge-broker")]
    #[tokio::test]
    async fn the_mosquitto_bridge_is_only_supported_by_mosquitto(
        toml: &str,
        active: &[&str],
        supported: bool,
    ) {
        let ttd = TempTedgeDir::new();
        let config = TEdgeConfig::load_toml_str_with_root_dir(ttd.path(), toml);
        let manager = RecordingServiceManager::with_active(active);

        let result = fail_if_mosquitto_bridge_is_unsupported(&manager, &config).await;

        assert_eq!(result.is_ok(), supported, "{result:?}");
        if let Err(err) = result {
            assert!(
                err.to_string()
                    .contains("tedge config set mqtt.bridge.built_in true"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn profile_completions_include_tedge_toml_profile_names() {
        let ttd = TempTedgeDir::new();
        ttd.file("tedge.toml")
            .with_raw_content("[c8y.profiles.something]\n[c8y.profiles.other]");
        let completions = completion_names(&ttd).await;
        assert_eq!(completions, ["other", "something"]);
    }

    #[tokio::test]
    async fn profile_completions_include_separate_mapper_config_profile_names() {
        let ttd = TempTedgeDir::new();
        let mappers = ttd.dir("mappers");
        mappers
            .dir("c8y.profile1")
            .file("mapper.toml")
            .with_raw_content("");
        mappers
            .dir("c8y.profile2")
            .file("mapper.toml")
            .with_raw_content("");
        let completions = completion_names(&ttd).await;
        assert_eq!(completions, ["profile1", "profile2"]);
    }

    /// Generates profile completions for the provided config dir, extracts just
    /// the completion text portion, and sorts them to ensure the order is
    /// stable
    async fn completion_names(ttd: &TempTedgeDir) -> Vec<String> {
        let completions = profile_completions_for_config_dir(ttd.path()).await;
        let mut completions = completions
            .iter()
            .map(|candidate| candidate.get_value().to_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        completions.sort();
        completions
    }

    #[tokio::test]
    async fn mapper_config_key_completions_include_profiled_builtin_clouds() {
        let ttd = TempTedgeDir::new();
        let mappers = ttd.dir("mappers");
        mappers
            .dir("c8y.staging")
            .file("mapper.toml")
            .with_raw_content("");
        let completions = mapper_config_key_completions_for_config_dir(ttd.path()).await;
        let keys: Vec<String> = completions
            .iter()
            .map(|c| c.get_value().to_str().unwrap().to_owned())
            .collect();
        // Profiled built-in cloud should get the c8y tedge.toml keys rewritten
        // with the profile name (not the limited custom mapper schema keys).
        assert!(
            keys.contains(&"c8y.staging.url".to_string()),
            "expected c8y.staging.url in completions, got: {keys:?}"
        );
        // c8y-specific keys should appear (not just generic schema keys)
        assert!(
            keys.contains(&"c8y.staging.smartrest.templates".to_string()),
            "expected c8y.staging.smartrest.templates in completions, got: {keys:?}"
        );
        // Non-profiled c8y keys should still be present
        assert!(
            keys.contains(&"c8y.url".to_string()),
            "expected c8y.url in completions, got: {keys:?}"
        );
        // ReadableKey profile format should NOT appear
        assert!(
            !keys.iter().any(|k| k.contains(".profiles.")),
            "should not contain .profiles. keys, got: {keys:?}"
        );
    }

    #[tokio::test]
    #[cfg(feature = "azure")]
    async fn mapper_config_key_completions_include_profiled_az_cloud() {
        let ttd = TempTedgeDir::new();
        let mappers = ttd.dir("mappers");
        mappers
            .dir("az.eu")
            .file("mapper.toml")
            .with_raw_content("");
        let completions = mapper_config_key_completions_for_config_dir(ttd.path()).await;
        let keys: Vec<String> = completions
            .iter()
            .map(|c| c.get_value().to_str().unwrap().to_owned())
            .collect();
        assert!(
            keys.contains(&"az.eu.url".to_string()),
            "expected az.eu.url in completions, got: {keys:?}"
        );
        assert!(
            !keys.iter().any(|k| k.contains(".profiles.")),
            "should not contain .profiles. keys, got: {keys:?}"
        );
    }

    #[tokio::test]
    #[cfg(feature = "aws")]
    async fn mapper_config_key_completions_include_profiled_aws_cloud() {
        let ttd = TempTedgeDir::new();
        let mappers = ttd.dir("mappers");
        mappers
            .dir("aws.us-east")
            .file("mapper.toml")
            .with_raw_content("");
        let completions = mapper_config_key_completions_for_config_dir(ttd.path()).await;
        let keys: Vec<String> = completions
            .iter()
            .map(|c| c.get_value().to_str().unwrap().to_owned())
            .collect();
        assert!(
            keys.contains(&"aws.us-east.url".to_string()),
            "expected aws.us-east.url in completions, got: {keys:?}"
        );
        assert!(
            !keys.iter().any(|k| k.contains(".profiles.")),
            "should not contain .profiles. keys, got: {keys:?}"
        );
    }

    mod connect_cloud_arg {
        use super::super::Cloud;
        use super::super::ConnectCloudArg;

        #[test]
        fn c8y_resolves_to_builtin_cloud() {
            assert!(matches!(arg("c8y").into_cloud(), Cloud::C8y(None)));
        }

        #[test]
        fn az_resolves_to_builtin_cloud() {
            assert!(matches!(arg("az").into_cloud(), Cloud::Azure(None)));
        }

        #[test]
        fn aws_resolves_to_builtin_cloud() {
            assert!(matches!(arg("aws").into_cloud(), Cloud::Aws(None)));
        }

        #[test]
        fn unknown_name_resolves_to_custom() {
            let cloud = arg("thingsboard").into_cloud();
            assert!(matches!(cloud, Cloud::Custom(ref n) if n == "thingsboard"));
        }

        #[test]
        fn c8y_with_profile_resolves_to_builtin_with_profile() {
            assert!(matches!(
                arg_with_profile("c8y", "prod").into_cloud(),
                Cloud::C8y(Some(_))
            ));
        }

        #[test]
        fn dotted_c8y_name_resolves_as_profile() {
            // "c8y.prod" without an explicit profile flag should be treated as c8y + profile "prod"
            assert!(matches!(arg("c8y.prod").into_cloud(), Cloud::C8y(Some(_))));
        }

        #[test]
        fn dotted_custom_name_stays_custom() {
            // A dotted name whose first segment is not a known cloud is still custom
            let cloud = arg("my-mapper.prod").into_cloud();
            assert!(
                matches!(cloud, Cloud::Custom(ref n) if n == "my-mapper.prod"),
                "expected Custom(my-mapper.prod), got {cloud:?}"
            );
        }

        fn arg(name: &str) -> ConnectCloudArg {
            ConnectCloudArg {
                name: name.into(),
                profile: None,
            }
        }

        fn arg_with_profile(name: &str, profile: &str) -> ConnectCloudArg {
            ConnectCloudArg {
                name: name.into(),
                profile: Some(profile.parse().unwrap()),
            }
        }
    }
}
