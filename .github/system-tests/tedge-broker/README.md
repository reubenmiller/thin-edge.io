# System tests with tedge-broker

Two setups run the Robot Framework system tests with tedge-broker in place of
mosquitto:

- `tedge-broker-dropin`: tedge-broker as a drop-in replacement of mosquitto.
  The components keep their own services, as in the default setup, and all the
  tests run but those in `dropin-exclude.txt`. See [Drop-in](#drop-in).
- `tedge-broker`: the core suites listed in `suites.txt`, on a device where
  thin-edge.io runs as one `tedge` service (`tedge run all`) with the embedded
  broker (`broker.enable true`). The rest of this file is about this setup.

## Drop-in

`bootstrap-tedge-broker-dropin.sh` runs the usual `/setup/bootstrap.sh`, then:

- serves the secure listener that `bootstrap.sh` adds to mosquitto (port 8883,
  its server certificate, client certificates optional) from tedge-broker, as
  `mqtt.external.*`, and sets `mqtt.bridge.built_in true` (tedge-broker has no
  mosquitto bridge)
- points the local clients at the plain listener on 1883 instead of 8883:
  `mqtt.external.*` is tedge-broker's only extra listener, and the tests with
  child devices set it up for themselves, which takes 8883 away (mosquitto keeps
  both). So TLS between the local clients and the broker is not covered here
- sets `broker.mqtt.message_log.path` to `/var/log/mosquitto`, so that
  tedge-broker records the messages it receives as mosquitto's message logger
  plugin does: `mqtt-log`, and so `Should Have MQTT Messages`, work unchanged
- disables mosquitto and runs `tedge-broker.service` in its place, with
  `mosquitto.service` as an alias of it, so that tests which stop, start or
  restart mosquitto act on tedge-broker
- leaves tedge-broker to switch to the user and group of
  `/etc/tedge/system.toml` itself, so the custom user test covers that
- restarts the running components, as mosquitto's retained messages are gone

`invoke test --exclude-list dropin-exclude.txt` leaves out the tests listed
there (`tests/RobotFramework/libraries/ExcludeTests.py`), each with the reason:
tests of mosquitto itself, such as its configuration files, its log or its
bridge.

In CI: run `build-workflow` manually with `system_test_setup` set to
`tedge-broker-dropin`; the report is `report-<target>-tedge-broker-dropin`.
Locally, from `tests/RobotFramework` after `invoke build`:

```sh
docker build -t debian-systemd-tedge-broker ../../.github/system-tests/tedge-broker
export DOCKER_CONFIG_IMAGE=debian-systemd-tedge-broker
export DOCKER_CONFIG_BOOTSTRAP_SCRIPT=/setup/bootstrap-tedge-broker-dropin.sh
invoke test --exclude-list ../../.github/system-tests/tedge-broker/dropin-exclude.txt
```

## tedge run all

### How it is switched

The tests already take the device image and its bootstrap script from the
environment (`tests/RobotFramework/resources/common.resource`):

| Variable | Default | tedge-broker setup |
|---|---|---|
| `DOCKER_CONFIG_IMAGE` | `debian-systemd` | `debian-systemd-tedge-broker` |
| `DOCKER_CONFIG_BOOTSTRAP_SCRIPT` | `/setup/bootstrap.sh` | `/setup/bootstrap-tedge-broker.sh` |

`Dockerfile` adds both bootstrap scripts to the usual test image.
The script runs the usual `/setup/bootstrap.sh` with the same arguments
(install, certificates, test user), then:

- serves the secure listener that `bootstrap.sh` made for mosquitto (port
  8883, its server certificate, client certificates optional) from tedge-broker,
  through `mqtt.external.*`
- sets `broker.enable true` and `mqtt.bridge.built_in true`
- disables and masks mosquitto, and masks `tedge-agent` and the
  `tedge-mapper-*` services, so nothing else takes the MQTT port or runs the
  components twice
- enables and starts `tedge.service` (`tedge run all`), and waits until the
  broker accepts MQTT connections

The test then registers and connects the device as usual.

### Running it

In CI: run the `build-workflow` workflow manually with `system_test_setup`
set to `tedge-broker` (or `both`). The `test` job then builds this image on
top of `debian-systemd` and runs the suites in `suites.txt`, one `invoke test
--suite` per line, merged into one report (`report-<target>-tedge-broker`).
Pull requests, the merge queue and tag builds keep the default setup only.

Locally, from `tests/RobotFramework` after `invoke build`:

```sh
docker build -t debian-systemd-tedge-broker ../../.github/system-tests/tedge-broker
export DOCKER_CONFIG_IMAGE=debian-systemd-tedge-broker
export DOCKER_CONFIG_BOOTSTRAP_SCRIPT=/setup/bootstrap-tedge-broker.sh
invoke test --suite tests.tedge.tedge_mqtt
```

### Suites

`suites.txt` lists what runs, one suite (or `suite :: test`) per line:
`tedge mqtt`, service control (`tedge service`), the agent's entity store and
HTTP API and operations it runs, telemetry through the Cumulocity mapper and
the built-in bridge, and a device restart. The names were checked to select
tests with Robot Framework's suite builder.

Tests that start, stop, restart or reconfigure mosquitto or a per-component
service (`tedge-agent`, `tedge-mapper-*`) themselves, which are masked in this
setup, or that read mosquitto's message log (`Should Have MQTT Messages` uses
`mqtt-log` from mosquitto's log plugin), are left out. That excludes most of
`tests/tedge_agent` and `tests/mqtt`; covering them needs those keywords to
learn about the `tedge` service and a message log that does not depend on
mosquitto.

### What is verified

- The image builds and the bootstrap script leaves a device where `tedge run
  all` serves MQTT on 1883 and TLS on 8883, `tedge mqtt pub`/`sub` work over
  the client certificate setup of `bootstrap.sh`, the TEDGE stream stores
  `te/#`, and `tedge-agent` reports its health as up (checked locally with a
  locally built arm64 package set, without Cumulocity).
- The entries of `suites.txt` select tests (Robot Framework suite builder).
- Not verified: the Cumulocity-backed parts (registration, `tedge connect c8y`)
  and the selected tests themselves, which need the tenant credentials of the
  CI environment, and the workflow job, which only runs on a manual dispatch.
