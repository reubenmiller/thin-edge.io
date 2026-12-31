# tedge_broker_service

Runs [tedge-broker](https://github.com/thin-edge/tedge-broker), a message broker for MQTT and
NATS with JetStream, as a service of thin-edge.io: on its own (`tedge-broker`), or inside
`tedge run all` with `broker.enable`.

The broker has its own repository and knows nothing of thin-edge.io. This crate is what connects
the two:

- the settings in `tedge.toml` (`broker.*`, `mqtt.bind.*`, `mqtt.external.*`) and the command line
- the health status, published as by every other service
- the user and group of `system.toml`, signals and log levels
- the `TEDGE` stream, which `tedge nats replay` reads

Tests here are about these. How the broker treats its clients is tested in its repository.

## Changing the version of the broker

The version is the `rev` of `tedge_broker` in the `Cargo.toml` of the workspace. Change it, run
`cargo update -p tedge_broker` and the tests, and read in its
[pull requests](https://github.com/thin-edge/tedge-broker/pulls?q=is%3Amerged) what users notice.
Update the pages in `docs/src/operate/tedge-broker` with it.

To try a local copy of the broker (do not commit the change that this makes to `Cargo.lock`):

```sh
cargo build -p tedge --config 'patch."https://github.com/thin-edge/tedge-broker".tedge_broker.path="../tedge-broker"'
```
