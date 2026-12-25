//! The broker alone, without anything of thin-edge.io, for platforms that
//! thin-edge.io does not support yet, such as Windows:
//!
//! ```sh
//! cargo run -p tedge_broker --no-default-features --example broker -- -c broker.conf
//! ```
//!
//! The configuration file is a nats-server style one, as for `tedge-broker -c`.

use anyhow::Context;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = match (args.next().as_deref(), args.next()) {
        (Some("-c"), Some(path)) => path,
        _ => anyhow::bail!("usage: broker -c <configuration file>"),
    };
    let config = tedge_broker::Config::from_file(path.as_str().into()).await?;
    let broker = tedge_broker::start(config).await?;
    println!("Started; press Ctrl-C to stop");
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal.context("waiting for Ctrl-C")?,
        err = broker.failed() => return Err(err),
    }
    broker.stop().await
}
