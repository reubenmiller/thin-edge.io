#![forbid(unsafe_code)]
#![deny(clippy::mem_forget)]

use anyhow::Context;
use cap::Cap;
use clap::CommandFactory;
use clap::FromArgMatches;
use std::alloc;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;
use tedge::command::BuildCommand;
use tedge::log::MaybeFancy;
use tedge::Component;
use tedge::ComponentOpt;
use tedge::TEdgeCli;
use tedge::TEdgeOpt;
use tedge::TEdgeOptMulticall;
use tedge_config::cli::CommonArgs;
use tedge_config::log_init_with_default_level;
use tedge_config::unconfigured_logger;
use tedge_file_log_plugin::bin::TEdgeConfigView;
use tracing::log;

// Control when to use console colors (`stdout` and `stderr` is a TTY, `NO_COLOR` is not set)
static USE_COLOR: yansi::Condition = yansi::Condition::from(|| {
    yansi::Condition::stdouterr_are_tty() && yansi::Condition::no_color()
});

#[global_allocator]
static ALLOCATOR: Cap<alloc::System> = Cap::new(alloc::System, usize::MAX);

/// Names a file to which the live heap size (bytes) is written every 10 s,
/// for long-running tests (tests/broker-bench soak) that must tell a leak from
/// memory the allocator keeps after it was freed
const HEAP_STATS_FILE: &str = "TEDGE_HEAP_STATS_FILE";

fn write_heap_stats() {
    let Some(path) = std::env::var_os(HEAP_STATS_FILE) else {
        return;
    };
    std::thread::spawn(move || loop {
        let _ = std::fs::write(&path, ALLOCATOR.allocated().to_string());
        std::thread::sleep(std::time::Duration::from_secs(10));
    });
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // On the heap: the future of `tedge` and every component together is tens of
    // KiB, which `block_on` would copy through several stack frames of the main
    // thread, whose pages a long-running service then keeps
    Box::pin(tedge_main()).await
}

async fn tedge_main() -> anyhow::Result<()> {
    write_heap_stats();
    let opt = tracing::subscriber::with_default(unconfigured_logger(), || {
        clap_complete::CompleteEnv::with_factory(TEdgeCli::command).complete();

        parse_multicall(&executable_name(), std::env::args_os())
    })
    .unwrap_or_else(|code| std::process::exit(code));

    yansi::whenever(USE_COLOR);

    match opt {
        TEdgeOptMulticall::Component(Component::All(opt)) => {
            let tedge_config = tedge_config::TEdgeConfig::load(&opt.common.config_dir).await?;
            log_memory_usage(tedge_config.run.log_memory_interval.duration());
            tedge::supervisor::run(opt).await
        }
        TEdgeOptMulticall::Component(Component::TedgeMapper(opt)) => {
            let tedge_config = tedge_config::TEdgeConfig::load(&opt.common.config_dir).await?;
            log_memory_usage(tedge_config.run.log_memory_interval.duration());
            tedge_mapper::run(opt, tedge_config).await
        }
        TEdgeOptMulticall::Component(Component::TedgeAgent(opt)) => {
            let tedge_config = tedge_config::TEdgeConfig::load(&opt.common.config_dir).await?;
            log_memory_usage(tedge_config.run.log_memory_interval.duration());
            tedge_agent::run(opt, tedge_config).await
        }
        TEdgeOptMulticall::Component(Component::C8yFirmwarePlugin(fp_opt)) => {
            c8y_firmware_plugin::run(fp_opt).await
        }
        TEdgeOptMulticall::Component(Component::C8yRemoteAccessPlugin(opt)) => {
            let _ = c8y_remote_access_plugin::run(opt).await;
            Ok(())
        }
        TEdgeOptMulticall::Component(Component::TedgeBroker(opt)) => tedge_broker::run(opt).await,
        TEdgeOptMulticall::Component(Component::TedgeWatchdog(opt)) => {
            tedge_watchdog::run(opt).await
        }
        TEdgeOptMulticall::Component(Component::TedgeWrite(opt)) => {
            tokio::task::spawn_blocking(move || tedge_write::bin::run(opt))
                .await
                .context("failed to run tedge write process")?
        }
        TEdgeOptMulticall::Component(Component::TedgeAptPlugin(opt)) => {
            let config = tedge_apt_plugin::get_config(opt.common.config_dir.as_std_path()).await;
            tokio::task::spawn_blocking(move || tedge_apt_plugin::run_and_exit(opt, config))
                .await
                .context("failed to run tedge apt plugin")?
        }
        TEdgeOptMulticall::Component(Component::TedgeFlowsPlugin(opt)) => {
            let config = tedge_flows_plugin::get_config(opt.common.config_dir.as_std_path()).await;
            tokio::task::spawn_blocking(move || tedge_flows_plugin::run_and_exit(opt, config))
                .await
                .context("failed to run tedge flows plugin")?
        }
        TEdgeOptMulticall::Component(Component::TedgeFileConfigPlugin(opt)) => {
            let tedge_config = tedge_config::TEdgeConfig::load(&opt.common.config_dir).await?;
            let tedge_config =
                tedge_file_config_plugin::bin::TEdgeConfigView::new(tedge_config.sudo.enable);
            tedge_file_config_plugin::bin::run(opt, tedge_config)
                .await
                .context("failed to run tedge file config plugin")
        }
        TEdgeOptMulticall::Component(Component::TedgeShellPlugin(opt)) => {
            let tedge_config = tedge_config::TEdgeConfig::load(&opt.common.config_dir).await?;
            let plugin_config = tedge_shell_plugin::bin::TEdgeConfigView::new(&tedge_config);
            tedge_shell_plugin::bin::run(opt, plugin_config)
                .await
                .context("failed to run tedge shell plugin")
        }
        TEdgeOptMulticall::Component(Component::TedgeFileLogPlugin(opt)) => {
            let tedge_config = tedge_config::TEdgeConfig::load(&opt.common.config_dir).await?;
            let plugin_config = TEdgeConfigView::new(tedge_config.tmp.path.as_path());
            tokio::task::spawn_blocking(move || tedge_file_log_plugin::bin::run(opt, plugin_config))
                .await
                .context("failed to run tedge file log plugin")?
        }
        TEdgeOptMulticall::Tedge(TEdgeCli { cmd, common }) => {
            // Skip log initialisation for `tedge completions` — the command is
            // sourced from shell startup files and any warnings (e.g. about
            // unrecognised config keys) would be printed on every new shell session.
            if !matches!(cmd, TEdgeOpt::Completions { .. }) {
                log_init_with_default_level(
                    "tedge",
                    &common.log_args,
                    &common.config_dir,
                    tracing::Level::WARN,
                )?;
            }

            let tedge_config = tedge_config::TEdgeConfig::load(&common.config_dir).await?;

            let cmd = cmd
                .build_command(&tedge_config)
                .await
                .with_context(|| "missing configuration parameter")?;

            match cmd.execute(tedge_config).await {
                Ok(()) => Ok(()),
                // If the command already prints its own nicely formatted errors
                // don't also print the error by returning it
                Err(MaybeFancy::Fancy(_)) => std::process::exit(1),
                Err(MaybeFancy::Unfancy(err)) => {
                    Err(err.context(format!("failed to {}", cmd.description())))
                }
            }
        }
    }
}

fn log_memory_usage(log_memory_interval: Duration) {
    if log_memory_interval.is_zero() {
        return;
    }
    tokio::spawn(async move {
        loop {
            log::info!(
                "Allocated memory: {} Bytes {log_memory_interval:?}",
                ALLOCATOR.allocated()
            );
            tokio::time::sleep(log_memory_interval).await;
        }
    });
}

fn executable_name() -> Option<String> {
    Some(
        PathBuf::from(std::env::args_os().next()?)
            .file_stem()?
            .to_str()?
            .to_owned(),
    )
}

fn parse_multicall<Arg, Args>(
    executable_name: &Option<String>,
    args: Args,
) -> Result<TEdgeOptMulticall, i32>
where
    Args: IntoIterator<Item = Arg>,
    Arg: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if let Some(component) = parse_component(executable_name, &args) {
        return Ok(TEdgeOptMulticall::Component(component));
    }
    parse_all(executable_name, args)
}

/// Parses the command line with the command tree of the whole `tedge` CLI
fn parse_all(
    executable_name: &Option<String>,
    args: Vec<OsString>,
) -> Result<TEdgeOptMulticall, i32> {
    let cmd = TEdgeOptMulticall::command();

    let is_known_subcommand = executable_name
        .as_deref()
        .is_some_and(|name| cmd.find_subcommand(name).is_some());
    let cmd = cmd.multicall(is_known_subcommand);

    match cmd
        .try_get_matches_from(args)
        .and_then(|matches| TEdgeOptMulticall::from_arg_matches(&matches))
    {
        Ok(TEdgeOptMulticall::Tedge(TEdgeCli { cmd, common })) => {
            Ok(redirect_if_multicall(cmd, common))
        }
        Ok(t) => Ok(t),
        Err(e) => {
            let _ = e.print();

            if e.exit_code() == 0 {
                // e.g. --help was passed
                Err(0)
            } else if matches!(executable_name.as_deref(), Some("apt" | "tedge-apt-plugin")) {
                // Adhere to the plugin specification, which requires exit code 1 for invalid commands
                Err(1)
            } else {
                // For other commands, return the exit code from clap
                Err(e.exit_code())
            }
        }
    }
}

/// Parses the command line of a component named on it, as `tedge-broker ...` or
/// `tedge run tedge-broker ...`, building the clap command of that component only.
///
/// The command tree of the whole `tedge` CLI takes over 1 MiB of heap and touches
/// MiBs of the binary to build, which a long-running service keeps. Anything this
/// does not parse, including `--help` and errors, is left to the full parser, so
/// that the output and exit codes stay the same.
fn parse_component(executable_name: &Option<String>, args: &[OsString]) -> Option<Component> {
    match executable_name.as_deref() {
        Some("tedge") => match args.get(1) {
            Some(run) if run == "run" => Component::parse_named(&args[2..]),
            _ => None,
        },
        _ => Component::parse_named(args),
    }
}

// Transform `tedge mapper|agent|write` commands into multicall commands
//
// This method has to be kept in sync with TEdgeOpt::build_command
fn redirect_if_multicall(cmd: TEdgeOpt, common: CommonArgs) -> TEdgeOptMulticall {
    match cmd {
        TEdgeOpt::Run(ComponentOpt { component }) => TEdgeOptMulticall::Component(component),
        cmd => TEdgeOptMulticall::Tedge(TEdgeCli { cmd, common }),
    }
}

#[cfg(test)]
mod tests {
    use crate::parse_multicall;
    use crate::Component;
    use crate::TEdgeOptMulticall;
    use test_case::test_case;

    #[test]
    fn every_component_is_parsed_on_its_own() {
        use clap::CommandFactory;
        for component in crate::Component::command().get_subcommands() {
            for name in std::iter::once(component.get_name()).chain(component.get_all_aliases()) {
                assert!(
                    crate::Component::parser(name).is_some(),
                    "{name} is not parsed on its own: add it to Component::parser"
                );
            }
        }
    }

    #[test_case("tedge-broker --mqtt 31883 --state-dir /tmp/b")]
    #[test_case("tedge run tedge-broker --config-dir /some/dir")]
    #[test_case("tedge run tedge-mapper c8y --config-dir /some/dir")]
    #[test_case("tedge-agent --config-dir /some/dir")]
    #[test_case("tedge run all --config-dir /some/dir")]
    fn a_component_parses_as_with_the_full_parser(cmd_line: &'static str) {
        let args: Vec<std::ffi::OsString> = cmd_line.split(' ').map(Into::into).collect();
        let exec = Some(cmd_line.split(' ').next().unwrap().to_string());
        let fast = crate::parse_component(&exec, &args).expect("parsed on its own");
        let full = match crate::parse_all(&exec, args).unwrap() {
            TEdgeOptMulticall::Component(component) => component,
            other => panic!("not a component: {other:?}"),
        };
        assert_eq!(format!("{fast:?}"), format!("{full:?}"));
    }

    #[test]
    fn the_component_parser_leaves_help_to_the_full_one() {
        let args: Vec<std::ffi::OsString> = vec!["tedge-broker".into(), "--help".into()];
        assert!(crate::Component::parse_named(&args).is_none());
    }

    #[test]
    fn launching_a_mapper() {
        let exec = Some("tedge-mapper".to_string());
        let cmd = parse_multicall(&exec, ["tedge-mapper", "c8y"]).unwrap();
        assert!(matches!(
            cmd,
            TEdgeOptMulticall::Component(Component::TedgeMapper(_))
        ))
    }

    #[test]
    fn using_tedge_to_launch_a_mapper() {
        let exec = Some("tedge".to_string());
        let cmd = parse_multicall(&exec, ["tedge", "run", "tedge-mapper", "c8y"]).unwrap();
        assert!(matches!(
            cmd,
            TEdgeOptMulticall::Component(Component::TedgeMapper(_))
        ))
    }

    #[test_case("tedge-mapper c8y --config-dir /some/dir")]
    #[test_case("tedge-mapper --config-dir /some/dir c8y")]
    #[test_case("tedge run tedge-mapper c8y --config-dir /some/dir")]
    #[test_case("tedge run tedge-mapper --config-dir /some/dir c8y")]
    #[test_case("tedge --config-dir /some/dir run tedge-mapper c8y")]
    // clap fails to raise an error here and takes the inner value for all global args
    #[test_case("tedge --config-dir /oops run tedge-mapper c8y --config-dir /some/dir")]
    fn setting_config_dir(cmd_line: &'static str) {
        let args: Vec<&str> = cmd_line.split(' ').collect();
        let exec = Some(args.get(0).unwrap().to_string());
        let cmd = parse_multicall(&exec, args).unwrap();
        match cmd {
            TEdgeOptMulticall::Component(Component::TedgeMapper(mapper)) => {
                assert_eq!(mapper.common.config_dir, "/some/dir")
            }
            _ => panic!(),
        }
    }

    #[test_case("apt --help", 0)]
    #[test_case("apt", 1)]
    #[test_case("apt list excessive arguments", 1)]
    #[test_case("tedge-apt-plugin --help", 0)]
    #[test_case("tedge-apt-plugin unknownarg", 1)]
    #[test_case("tedge-file-log-plugin --help", 0)]
    #[test_case("tedge-file-log-plugin unknownarg", 2)]
    #[test_case("tedge unknown", 2)]
    #[test_case("tedge --help", 0)]
    #[test_case("tedge", 2)]
    fn subcommands_exit_with_expected_codes(cmd_line: &'static str, expected_exit_code: i32) {
        let args: Vec<&str> = cmd_line.split(' ').collect();
        let exec = Some(args.get(0).unwrap().to_string());
        let res = parse_multicall(&exec, args);
        assert!(res.is_err());
        assert_eq!(res.err().unwrap(), expected_exit_code);
    }
}
