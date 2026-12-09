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
pub async fn run(opt: RunAllOpt) -> anyhow::Result<()> {
    let config_dir = opt.common.config_dir.clone();
    let tedge_config = TEdgeConfig::load(&config_dir).await?;

    let mappers = if opt.mappers.is_empty() {
        tedge_mapper::configured_mappers(&tedge_config).await
    } else {
        parse_mapper_args(&opt.mappers)?
    };

    let log_services = log_service_names(&mappers);
    let log_services: Vec<_> = log_services.iter().map(String::as_str).collect();
    let log_reload = log_init_reloadable_for_services(
        &log_services,
        &opt.common.log_args,
        &opt.common.config_dir,
    )?;

    // The broker starts first, so the agent and mappers can connect to it.
    let broker = if tedge_config.broker.enable {
        Some(start_broker(&tedge_config).await?)
    } else {
        None
    };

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

    let result = Supervisor::new(units)
        .with_log_reload(log_reload)
        .run()
        .await;
    if let Some(broker) = broker {
        // Saves the MQTT sessions and retained messages
        broker.stop().await.context("stopping tedge-broker")?;
    }
    result
}

/// Starts tedge-broker as configured by `broker.*` (or `broker.config_file`)
async fn start_broker(config: &TEdgeConfig) -> anyhow::Result<tedge_broker::RunningBroker> {
    let nats_address =
        std::net::SocketAddr::new(config.mqtt.bind.address, config.broker.nats.bind.port.get());
    let local = config.broker.config_file.or_none().is_none();
    let broker_config = match config.broker.config_file.or_none() {
        Some(path) => tedge_broker::Config::from_file(path).await?,
        None => tedge_broker::Config::local(
            nats_address,
            std::net::SocketAddr::new(config.mqtt.bind.address, config.mqtt.bind.port.get()),
            config.broker.state.path.clone().into(),
        ),
    };
    tracing::info!("Starting tedge-broker");
    let broker = tedge_broker::start(broker_config).await.map_err(|err| {
        let in_use = err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
        });
        let err = err.context("starting tedge-broker");
        if in_use {
            err.context(format!(
                "Another broker, such as mosquitto, is using the port. Stop it, or move tedge-broker \
to free ports with mqtt.bind.port (MQTT, now {}) and broker.nats.bind.port (NATS, now {}), \
or set broker.enable to false to use the other broker",
                config.mqtt.bind.port, config.broker.nats.bind.port
            ))
        } else {
            err
        }
    })?;
    // With a configuration file, its owner manages the streams.
    if local && config.broker.stream.enable {
        if let Err(err) = ensure_stream(config, nats_address).await {
            tracing::warn!(
                "Cannot set up the TEDGE stream; tedge nats replay will not work: {err:#}"
            );
        }
    }
    Ok(broker)
}

/// Creates or updates the TEDGE stream, which keeps the messages on the
/// thin-edge.io topics for `tedge nats replay`
async fn ensure_stream(config: &TEdgeConfig, address: std::net::SocketAddr) -> anyhow::Result<()> {
    use tedge_broker::client::Client;
    use tedge_broker::client::ClientOptions;
    // The broker may listen on every interface; connect over loopback then.
    let ip = match address.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    let mut client = Client::connect(&ClientOptions {
        url: format!("nats://{}", std::net::SocketAddr::new(ip, address.port())),
        name: "tedge-run-all".to_string(),
        ..ClientOptions::default()
    })
    .await?;
    let subject = format!("{}.>", config.mqtt.topic_root);
    let max_age = config.broker.stream.max_age.duration();
    let stream = serde_json::json!({
        "name": "TEDGE",
        "subjects": [subject],
        "storage": "file",
        "discard": "old",
        "max_age": u64::try_from(max_age.as_nanos()).unwrap_or(u64::MAX),
        "max_bytes": config.broker.stream.max_bytes,
    });
    let created = client.ensure_stream(stream).await?;
    tracing::info!(
        "{} the TEDGE stream on {subject} (max age {max_age:?}, max {} bytes)",
        if created { "Created" } else { "Updated" },
        config.broker.stream.max_bytes
    );
    Ok(())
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
