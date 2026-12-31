pub use self::certificate::*;
use self::refresh_bridges::RefreshBridgesCmd;
use crate::command::BuildCommand;
use crate::command::Command;
use c8y_firmware_plugin::FirmwarePluginOpt;
use c8y_remote_access_plugin::C8yRemoteAccessPluginOpt;
use completions::Shell;
pub use connect::*;
use tedge_agent::AgentOpt;
use tedge_apt_plugin::AptCli;
use tedge_broker_service::BrokerOpt;
use tedge_config::cli::CommonArgs;
use tedge_config::TEdgeConfig;
use tedge_file_config_plugin::bin::FileConfigCli;
use tedge_file_log_plugin::bin::FileLogCli;
use tedge_flows_plugin::FlowsCli;
use tedge_mapper::MapperOpt;
use tedge_shell_plugin::bin::ShellCli;
use tedge_watchdog::WatchdogOpt;
use tedge_write::bin::Args as TedgeWriteOpt;

use self::init::TEdgeInitCmd;
mod bridge;
mod broker;
mod certificate;
mod common;
mod completions;
pub mod config;
mod connect;
mod diag;
mod disconnect;
mod flows;
mod hsm;
mod http;
mod init;
pub mod log;
mod mapper;
mod mqtt;
mod nats;
mod reconnect;
mod refresh_bridges;
mod service;
mod upload;

#[derive(clap::Parser, Debug)]
#[clap(
    name = clap::crate_name!(),
    version = clap::crate_version!(),
    about = clap::crate_description!(),
    arg_required_else_help(true),
    allow_external_subcommands(true),
    styles(styles()),
    multicall(true),
)]
pub enum TEdgeOptMulticall {
    /// Command line interface to interact with thin-edge.io
    Tedge(TEdgeCli),

    #[clap(flatten)]
    Component(Component),
}

#[derive(clap::Parser, Debug)]
pub struct TEdgeCli {
    #[clap(flatten)]
    pub common: CommonArgs,

    #[clap(subcommand)]
    pub cmd: TEdgeOpt,
}

#[derive(clap::Parser, Debug)]
pub enum Component {
    /// Run the agent and mappers together under a single-process supervisor
    #[clap(hide = true)]
    All(crate::supervisor::RunAllOpt),

    C8yFirmwarePlugin(FirmwarePluginOpt),

    C8yRemoteAccessPlugin(C8yRemoteAccessPluginOpt),

    TedgeAgent(AgentOpt),

    #[clap(alias = "apt")]
    TedgeAptPlugin(AptCli),

    /// MQTT and NATS message broker for thin-edge.io, in place of mosquitto
    TedgeBroker(BrokerOpt),

    #[clap(alias = "flow")]
    TedgeFlowsPlugin(FlowsCli),

    TedgeFileConfigPlugin(FileConfigCli),

    TedgeFileLogPlugin(FileLogCli),

    TedgeMapper(MapperOpt),

    TedgeShellPlugin(ShellCli),

    TedgeWatchdog(WatchdogOpt),

    TedgeWrite(TedgeWriteOpt),
}

impl Component {
    /// Parses the command line of the component named by its first argument
    /// (its name, or an alias, as with `tedge run <name>`), building the clap
    /// command of that component only, as the subcommand of [Component] would.
    ///
    /// Building the commands of every component, let alone of the whole `tedge`
    /// CLI, takes MiBs of heap and binary pages, which a long-running service
    /// keeps. `None` when the arguments are not those of a component or do not
    /// parse (including `--help`), for the full parser to handle.
    pub fn parse_named(args: &[std::ffi::OsString]) -> Option<Self> {
        let name = std::path::Path::new(args.first()?).file_name()?.to_str()?;
        Self::parser(name)?(args)
    }

    /// The parser of the component with this name or alias
    pub fn parser(name: &str) -> Option<ComponentParser> {
        let parse: ComponentParser = match name {
            "all" => |a| Some(Component::All(parse_args("all", a)?)),
            "c8y-firmware-plugin" => |a| {
                Some(Component::C8yFirmwarePlugin(parse_args(
                    "c8y-firmware-plugin",
                    a,
                )?))
            },
            "c8y-remote-access-plugin" => |a| {
                Some(Component::C8yRemoteAccessPlugin(parse_args(
                    "c8y-remote-access-plugin",
                    a,
                )?))
            },
            "tedge-agent" => |a| Some(Component::TedgeAgent(parse_args("tedge-agent", a)?)),
            "tedge-apt-plugin" | "apt" => |a| {
                Some(Component::TedgeAptPlugin(parse_args(
                    "tedge-apt-plugin",
                    a,
                )?))
            },
            "tedge-broker" => |a| Some(Component::TedgeBroker(parse_args("tedge-broker", a)?)),
            "tedge-flows-plugin" | "flow" => |a| {
                Some(Component::TedgeFlowsPlugin(parse_args(
                    "tedge-flows-plugin",
                    a,
                )?))
            },
            "tedge-file-config-plugin" => |a| {
                Some(Component::TedgeFileConfigPlugin(parse_args(
                    "tedge-file-config-plugin",
                    a,
                )?))
            },
            "tedge-file-log-plugin" => |a| {
                Some(Component::TedgeFileLogPlugin(parse_args(
                    "tedge-file-log-plugin",
                    a,
                )?))
            },
            "tedge-mapper" => |a| Some(Component::TedgeMapper(parse_args("tedge-mapper", a)?)),
            "tedge-shell-plugin" => |a| {
                Some(Component::TedgeShellPlugin(parse_args(
                    "tedge-shell-plugin",
                    a,
                )?))
            },
            "tedge-watchdog" => {
                |a| Some(Component::TedgeWatchdog(parse_args("tedge-watchdog", a)?))
            }
            "tedge-write" => |a| Some(Component::TedgeWrite(parse_args("tedge-write", a)?)),
            _ => return None,
        };
        Some(parse)
    }
}

/// Parses the command line of one component
pub type ComponentParser = fn(&[std::ffi::OsString]) -> Option<Component>;

/// Parses `args` with the command of `T` alone, named `name`
fn parse_args<T: clap::Args>(name: &'static str, args: &[std::ffi::OsString]) -> Option<T> {
    let matches = T::augment_args(clap::Command::new(name))
        .try_get_matches_from(args)
        .ok()?;
    <T as clap::FromArgMatches>::from_arg_matches(&matches).ok()
}

#[derive(clap::Parser, Debug)]
#[clap(
    name = clap::crate_name!(),
    version = clap::crate_version!(),
    about = clap::crate_description!(),
)]
pub enum TEdgeOpt {
    /// Initialize Thin Edge
    Init {
        /// The user who will own the directories created during initialization.
        /// Takes precedence over system.toml [user]; defaults to "tedge" if neither is set.
        #[clap(long)]
        user: Option<String>,

        /// The group who will own the directories created during initialization.
        /// Takes precedence over system.toml [group]; defaults to "tedge" if neither is set.
        #[clap(long)]
        group: Option<String>,

        /// Create symlinks to the tedge binary using a relative path
        /// (e.g. ./tedge) instead of an absolute path (e.g. /usr/bin/tedge)
        #[clap(long)]
        relative_links: bool,
    },

    /// Create and manage device certificate
    #[clap(subcommand)]
    Cert(certificate::TEdgeCertCli),

    /// Configure Thin Edge.
    #[clap(subcommand)]
    Config(config::ConfigCmd),

    /// Manage PKCS #11 (HSM/TPM) tokens and keys
    #[clap(subcommand)]
    Hsm(hsm::TEdgeHsmCli),

    /// Connect to cloud provider
    ///
    /// If there is a renewed version of the device certificate,
    /// this new certificate is used to connect the cloud
    /// and on a successful connection the new certificate is promoted as active.
    Connect(connect::TEdgeConnectOpt),

    /// Remove bridge connection for a provider
    Disconnect(disconnect::TEdgeDisconnectBridgeCli),

    /// Collect diagnostic information to help with debugging
    #[clap(subcommand)]
    Diag(diag::TEdgeDiagCli),

    /// Reconnect command, calls disconnect followed by connect
    Reconnect(reconnect::TEdgeReconnectCli),

    /// Refresh all currently active mosquitto bridges
    RefreshBridges,

    /// Upload files to the cloud
    #[clap(subcommand)]
    Upload(upload::UploadCmd),

    /// Publish a message on a topic and subscribe a topic.
    #[clap(subcommand)]
    Mqtt(mqtt::TEdgeMqttCli),

    /// Show the local MQTT broker, or switch between mosquitto and tedge-broker
    #[clap(subcommand)]
    Broker(broker::TEdgeBrokerCli),

    /// Publish, subscribe, send requests and replay streams over NATS
    Nats(Box<nats::TEdgeNatsOpt>),

    /// Send HTTP requests to local thin-edge HTTP servers
    #[clap(subcommand)]
    Http(http::TEdgeHttpCli),

    /// Monitor and test flows
    #[clap(subcommand)]
    Flows(flows::TEdgeFlowsCli),

    /// Manage and inspect mappers
    #[clap(subcommand)]
    Mapper(mapper::MapperCli),

    /// Run a control action on a service
    Service(service::TEdgeServiceOpt),

    /// Run thin-edge services and plugins
    Run(ComponentOpt),

    Completions {
        shell: Shell,
    },

    #[clap(subcommand)]
    Bridge(bridge::BridgeCmd),
}

#[derive(Debug, clap::Parser)]
pub struct ComponentOpt {
    #[clap(subcommand)]
    pub component: Component,
}

fn styles() -> clap::builder::Styles {
    clap::builder::Styles::styled()
        .usage(
            anstyle::Style::new()
                .bold()
                .underline()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Yellow))),
        )
        .header(
            anstyle::Style::new()
                .bold()
                .underline()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Yellow))),
        )
        .literal(
            anstyle::Style::new().fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Green))),
        )
        .invalid(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Red))),
        )
        .error(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Red))),
        )
        .valid(
            anstyle::Style::new()
                .bold()
                .underline()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Green))),
        )
        .placeholder(
            anstyle::Style::new().fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::White))),
        )
}

#[async_trait::async_trait]
impl BuildCommand for TEdgeOpt {
    async fn build_command(
        self,
        config: &TEdgeConfig,
    ) -> Result<Box<dyn Command>, crate::ConfigError> {
        match self {
            TEdgeOpt::Init {
                user,
                group,
                relative_links,
            } => Ok(Box::new(TEdgeInitCmd::new(user, group, relative_links))),

            TEdgeOpt::Upload(opt) => opt.build_command(config).await,
            TEdgeOpt::Cert(opt) => opt.build_command(config).await,
            TEdgeOpt::Config(opt) => opt.build_command(config).await,
            TEdgeOpt::Hsm(opt) => opt.build_command(config).await,
            TEdgeOpt::Connect(opt) => opt.build_command(config).await,
            TEdgeOpt::Diag(opt) => opt.build_command(config).await,
            TEdgeOpt::Disconnect(opt) => opt.build_command(config).await,
            TEdgeOpt::RefreshBridges => RefreshBridgesCmd::new(config).map(Command::into_boxed),
            TEdgeOpt::Mqtt(opt) => opt.build_command(config).await,
            TEdgeOpt::Nats(opt) => (*opt).build_command(config).await,
            TEdgeOpt::Broker(opt) => opt.build_command(config).await,
            TEdgeOpt::Http(opt) => opt.build_command(config).await,
            TEdgeOpt::Reconnect(opt) => opt.build_command(config).await,
            TEdgeOpt::Flows(opt) => opt.build_command(config).await,
            TEdgeOpt::Mapper(opt) => opt.build_command(config).await,
            TEdgeOpt::Service(opt) => opt.build_command(config).await,
            TEdgeOpt::Bridge(opt) => opt.build_command(config).await,
            TEdgeOpt::Run(_) => {
                // This method has to be kept in sync with tedge::redirect_if_multicall()
                panic!("tedge mapper|agent|write commands are launched as multicall")
            }
            TEdgeOpt::Completions { shell } => shell.build_command(config).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Component;
    use crate::TEdgeOptMulticall;
    use clap::Parser;

    #[test]
    fn tedge_mapper_rejects_with_missing_argument() {
        assert!(TEdgeOptMulticall::try_parse_from(["tedge-mapper"]).is_err());
    }

    #[test]
    fn tedge_mapper_accepts_with_argument() {
        assert!(matches!(
            TEdgeOptMulticall::parse_from(["tedge-mapper", "c8y"]),
            TEdgeOptMulticall::Component(Component::TedgeMapper(_))
        ));
    }

    #[test]
    fn tedge_agent_runs_with_no_additional_arguments() {
        assert!(matches!(
            TEdgeOptMulticall::parse_from(["tedge-agent"]),
            TEdgeOptMulticall::Component(Component::TedgeAgent(_))
        ));
    }
}
