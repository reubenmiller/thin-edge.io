//! Experimental message broker speaking the NATS client protocol
//!
//! This is a feasibility spike: core NATS (publish/subscribe, wildcards,
//! queue groups, request/reply, headers, no-responders) and JetStream
//! (streams, consumers, key/value). No authentication, TLS or MQTT yet.

mod config;
mod jetstream;
mod protocol;
mod server;
pub mod store;
mod sublist;

use anyhow::Context;
use camino::Utf8PathBuf;
use config::BrokerConfig;
use std::net::SocketAddr;
use std::sync::Arc;
use tedge_config::cli::CommonArgs;
use tedge_config::log_init;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[derive(Debug, clap::Parser)]
#[clap(
    name = "tedge-broker",
    version = clap::crate_version!(),
    about = "Experimental message broker speaking the NATS client protocol"
)]
pub struct BrokerOpt {
    /// nats-server style configuration file (only `listen`, `host`, `port`,
    /// `server_name` and `max_payload` are read)
    #[clap(short = 'c', long = "config")]
    pub config: Option<Utf8PathBuf>,

    /// Address to listen on for NATS clients, overriding the configuration file
    #[clap(long)]
    pub listen: Option<SocketAddr>,

    #[command(flatten)]
    pub common: CommonArgs,
}

pub async fn run(opt: BrokerOpt) -> anyhow::Result<()> {
    log_init("tedge-broker", &opt.common.log_args, &opt.common.config_dir)?;

    let mut config = match &opt.config {
        Some(path) => tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read broker configuration {path}"))?
            .parse::<BrokerConfig>()
            .with_context(|| format!("Invalid broker configuration {path}"))?,
        None => BrokerConfig::default(),
    };
    if let Some(listen) = opt.listen {
        config.listen = listen;
    }
    for key in &config.ignored {
        warn!("Ignoring unsupported configuration: {key}");
    }

    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("Failed to listen on {}", config.listen))?;
    let shutdown = CancellationToken::new();
    let js_config = config.jetstream.clone();
    let broker = server::Broker::new(config);
    let engine = match js_config {
        Some(js_config) => {
            let router: Arc<dyn jetstream::Router> = broker.clone();
            let (js, thread) = jetstream::JetStream::start(js_config, router)
                .context("Failed to start JetStream")?;
            broker.set_jetstream(js);
            Some(thread)
        }
        None => None,
    };
    let serve = tokio::spawn(broker.clone().serve(listener, shutdown.clone()));

    wait_for_termination().await?;
    shutdown.cancel();
    serve.await.context("Broker task failed")?;
    if let (Some(js), Some(thread)) = (broker.jetstream(), engine) {
        js.shutdown();
        tokio::task::spawn_blocking(move || thread.join())
            .await
            .context("JetStream shutdown failed")?
            .map_err(|_| anyhow::anyhow!("JetStream engine panicked"))?;
    }
    Ok(())
}

async fn wait_for_termination() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::signal;
        use tokio::signal::unix::SignalKind;
        let mut term = signal(SignalKind::terminate()).context("Failed to listen for SIGTERM")?;
        let mut int = signal(SignalKind::interrupt()).context("Failed to listen for SIGINT")?;
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .context("Failed to listen for Ctrl-C")?;
    Ok(())
}
