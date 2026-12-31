//! Entry point for `tedge run all` — assembles the units and runs the supervisor.

use anyhow::Context;
use futures::FutureExt;
use std::collections::HashSet;
use tedge_agent::AgentOpt;
use tedge_config::cli::CommonArgs;
use tedge_config::log_init_reloadable_for_services;
use tedge_config::TEdgeConfig;
use tedge_mapper::MapperName;
use tedge_supervisor::RuntimeFactory;
use tedge_supervisor::Supervisor;
use tedge_supervisor::SupervisorMode;
use tedge_supervisor::Unit;
use tedge_supervisor::UnitKind;

/// `tedge run all` — run the agent and mappers under one supervisor.
///
/// Mappers are specified as trailing positional arguments in `cloud[@profile]`
/// format, e.g. `tedge run all c8y aws c8y@secondary`. When none are given, every
/// mapper configured in `tedge.toml` (plus user-defined mapper directories) is run.
#[derive(Debug, clap::Parser)]
pub struct RunAllOpt {
    /// Mappers to run alongside the agent (e.g. `c8y`, `aws`, `c8y@profile`).
    #[arg(num_args = 1..)]
    pub mappers: Vec<String>,

    #[command(flatten)]
    pub common: CommonArgs,
}

/// Entry point for `tedge run all`: assembles the units and runs the supervisor.
/// When the pages of the binary that only starting the components used are
/// released; by then, the agent and mappers have usually started
const RELEASE_STARTUP_PAGES_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

pub async fn run(opt: RunAllOpt) -> anyhow::Result<()> {
    let config_dir = opt.common.config_dir.clone();
    let tedge_config = TEdgeConfig::load(&config_dir).await?;

    let mappers = if opt.mappers.is_empty() {
        with_collectd(
            tedge_mapper::configured_mappers(&tedge_config).await,
            tedge_config.run.all.collectd,
        )
    } else {
        parse_mapper_args(&opt.mappers)?
    };

    let log_services = log_service_names(&mappers);
    let watched_services = watched_service_names(&mappers, tedge_config.broker.enable);
    let log_services: Vec<_> = log_services.iter().map(String::as_str).collect();
    let log_reload = log_init_reloadable_for_services(
        &log_services,
        &opt.common.log_args,
        &opt.common.config_dir,
    )?;

    let mut units: Vec<Unit> = Vec::new();

    // Agent unit — spawned first (best-effort ordering).
    {
        let lock = tedge_agent::acquire_lock(&tedge_config).context("acquiring agent lock")?;
        let agent_opt = AgentOpt {
            common: opt.common.clone(),
            mqtt_device_topic_id: None,
            mqtt_topic_root: None,
        };
        let config_dir = config_dir.clone();
        let factory: RuntimeFactory = Box::new(move || {
            let config_dir = config_dir.clone();
            let agent_opt = agent_opt.clone();
            async move {
                let config = TEdgeConfig::load(&config_dir).await?;
                tedge_agent::build(agent_opt, config).await
            }
            .boxed()
        });
        units.push(Unit::new(
            tedge_agent::AGENT_NAME.to_string(),
            UnitKind::Agent,
            factory,
            lock,
        ));
    }

    // Mapper units — spawned after the agent in the order given.
    for mapper in mappers {
        let name = mapper.to_string();
        let lock = tedge_mapper::acquire_lock(&name, &tedge_config)
            .with_context(|| format!("acquiring lock for {name}"))?;
        let config_dir = config_dir.clone();
        let factory: RuntimeFactory = Box::new(move || {
            let config_dir = config_dir.clone();
            let mapper = mapper.clone();
            async move {
                let config = TEdgeConfig::load(&config_dir).await?;
                tedge_mapper::build(mapper, config, SupervisorMode::MultiUnit).await
            }
            .boxed()
        });
        units.push(Unit::new(name, UnitKind::Mapper, factory, lock));
    }

    // The broker starts before the units run, so the agent and mappers can connect to it,
    // but after their locks are taken, so that no error leaves it running without stop().
    let broker = if tedge_config.broker.enable {
        match tedge_broker_service::start_with_tedge_config(&tedge_config, &Default::default())
            .await
        {
            Ok(broker) => Some(broker),
            Err(err) => {
                // Release the locks before exiting
                drop(units);
                return Err(tedge_broker_service::exit_if_port_in_use(err));
            }
        }
    } else {
        None
    };

    // Once the components have started, only the code they run is mapped again
    let release_pages = tokio::spawn(async {
        tokio::time::sleep(RELEASE_STARTUP_PAGES_AFTER).await;
        if let Ok(Some((before, after))) =
            tokio::task::spawn_blocking(tedge_broker::release_startup_pages).await
        {
            tracing::debug!(
                "Released the pages of the binary that starting used: {before} KiB mapped, {after} KiB now"
            );
        }
    });

    // With WatchdogSec in the service unit, systemd restarts the process when a component is stuck
    let watchdog = tedge_watchdog::SystemdWatchdog::from_env().map(|watchdog| {
        let config_dir = config_dir.clone();
        tokio::spawn(async move {
            let result = match TEdgeConfig::load(&config_dir).await {
                Ok(config) => {
                    tedge_watchdog::watch_run_all(&config, watched_services, watchdog).await
                }
                Err(err) => Err(err.into()),
            };
            if let Err(err) = result {
                tracing::error!("The systemd watchdog of tedge run all stopped: {err:#}");
            }
        })
    });

    let broker_failed = async {
        match &broker {
            Some(broker) => broker.failed().await,
            None => std::future::pending().await,
        }
    };
    let supervisor = Supervisor::new(units).with_log_reload(log_reload);
    let result = tokio::select! {
        result = supervisor.run() => result,
        // Nothing here can go on without the broker: the service manager starts all of it again
        err = broker_failed => Err(err),
    };
    release_pages.abort();
    if let Some(watchdog) = watchdog {
        watchdog.abort();
    }
    if let Some(broker) = broker {
        // Saves the MQTT sessions and retained messages
        let stopped = broker.stop().await.context("stopping tedge-broker");
        return result.and(stopped);
    }
    result
}

/// Adds the collectd mapper to the configured mappers when `run.all.collectd` is set:
/// unlike the cloud mappers, it has no configuration of its own to detect it from.
fn with_collectd(mut mappers: Vec<MapperName>, collectd: bool) -> Vec<MapperName> {
    if collectd && !mappers.iter().any(|m| matches!(m, MapperName::Collectd)) {
        mappers.push(MapperName::Collectd);
    }
    mappers
}

/// Parses the mapper name args given on the command line, rejecting any mapper that is
/// specified more than once (each mapper holds a per-service lock and MQTT identity,
/// so a duplicate cannot run in the same process)
fn parse_mapper_args(args: &[String]) -> anyhow::Result<Vec<MapperName>> {
    let mut seen = HashSet::new();
    let mut mappers = Vec::new();
    for arg in args {
        let mapper = MapperName::parse_cli_arg(arg)
            .with_context(|| format!("parsing mapper spec '{arg}'"))?;
        anyhow::ensure!(
            seen.insert(mapper.to_string()),
            "mapper '{arg}' is specified more than once"
        );
        mappers.push(mapper);
    }
    Ok(mappers)
}

/// The service names of the hosted units, as used in their health topics,
/// and of tedge-broker when it runs in the process too (`broker.enable`)
fn watched_service_names(mappers: &[MapperName], broker: bool) -> Vec<String> {
    std::iter::once(tedge_agent::AGENT_NAME.to_string())
        .chain(mappers.iter().map(MapperName::to_string))
        .chain(broker.then(|| tedge_broker_service::health::SERVICE_NAME.to_string()))
        .collect()
}

/// One name per hosted unit — the `tedge` fallback and the generic `tedge-mapper`
/// inheritance are resolved inside the filter. Keeping the list to the concrete
/// components makes it single-element exactly when the supervisor hosts one unit
/// and so runs it without a `component` span: the filter then applies that
/// component's level process-wide instead of relying on span attribution.
fn log_service_names(mappers: &[MapperName]) -> Vec<String> {
    let mut services = vec![tedge_agent::AGENT_NAME.to_string()];
    for mapper in mappers {
        services.push(mapper.log_service_name().to_string());
    }
    services
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_all_logging_considers_the_agent_and_mapper_components() {
        assert_eq!(
            log_service_names(&[MapperName::Collectd]),
            vec![
                tedge_agent::AGENT_NAME.to_string(),
                "tedge-mapper-collectd".to_string(),
            ]
        );
    }

    #[test]
    fn run_all_logging_includes_all_mappers() {
        assert_eq!(
            log_service_names(&[MapperName::Collectd, MapperName::C8y { profile: None }]),
            vec![
                tedge_agent::AGENT_NAME.to_string(),
                "tedge-mapper-collectd".to_string(),
                "tedge-mapper-c8y".to_string(),
            ]
        );
    }

    #[test]
    fn run_all_without_a_mapper_applies_the_agent_log_level_process_wide() {
        // A single-element list is what makes the component log filter fold the
        // agent's configured level into the process-wide default, matching the
        // supervisor dropping the `component` span when it hosts a single unit.
        assert_eq!(
            log_service_names(&[]),
            vec![tedge_agent::AGENT_NAME.to_string()]
        );
    }

    #[test]
    fn the_watchdog_checks_the_agent_and_every_mapper() {
        let mappers = [
            MapperName::C8y { profile: None },
            MapperName::C8y {
                profile: Some("secondary".parse().unwrap()),
            },
            MapperName::Collectd,
        ];
        assert_eq!(
            watched_service_names(&mappers, false),
            [
                "tedge-agent",
                "tedge-mapper-c8y",
                "tedge-mapper-c8y@secondary",
                "tedge-mapper-collectd"
            ]
        );
    }

    #[test]
    fn the_watchdog_checks_the_broker_when_run_all_runs_it() {
        let mappers = [MapperName::C8y { profile: None }];
        assert_eq!(
            watched_service_names(&mappers, true),
            ["tedge-agent", "tedge-mapper-c8y", "tedge-broker"]
        );
    }

    #[test]
    fn the_collectd_mapper_runs_only_when_configured() {
        let names = |mappers: Vec<MapperName>, collectd| {
            with_collectd(mappers, collectd)
                .iter()
                .map(MapperName::to_string)
                .collect::<Vec<_>>()
        };
        let c8y = || MapperName::C8y { profile: None };
        assert_eq!(names(vec![c8y()], false), ["tedge-mapper-c8y"]);
        assert_eq!(
            names(vec![c8y()], true),
            ["tedge-mapper-c8y", "tedge-mapper-collectd"]
        );
        assert_eq!(names(vec![], true), ["tedge-mapper-collectd"]);
        assert_eq!(
            names(vec![MapperName::Collectd], true),
            ["tedge-mapper-collectd"]
        );
    }

    #[test]
    fn trailing_arguments_parse_as_mapper_specs() {
        use clap::Parser;
        let opt = RunAllOpt::try_parse_from(["tedge-run-all", "c8y", "aws"]).unwrap();
        assert_eq!(opt.mappers, ["c8y", "aws"]);
    }

    #[test]
    fn distinct_mappers_and_profiles_are_accepted() {
        let mappers = parse_mapper_args(&["c8y".to_string(), "c8y@secondary".to_string()]).unwrap();
        let names: Vec<_> = mappers.iter().map(MapperName::to_string).collect();
        assert_eq!(names, ["tedge-mapper-c8y", "tedge-mapper-c8y@secondary"]);
    }

    #[test]
    fn duplicate_mapper_specs_are_rejected() {
        let err = parse_mapper_args(&["c8y".to_string(), "c8y".to_string()]).unwrap_err();
        assert!(
            format!("{err}").contains("more than once"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn flags_after_a_mapper_spec_are_accepted() {
        use clap::Parser;
        let opt = RunAllOpt::try_parse_from(["tedge-run-all", "c8y", "--debug"]).unwrap();
        assert_eq!(opt.mappers, ["c8y"]);
        assert!(opt.common.log_args.debug);
    }
}
