---
title: Operating tedge-broker
tags: [Operate, Troubleshooting, MQTT, tedge-broker]
sidebar_position: 6
description: Service user, logs, health, ports, limits and troubleshooting of tedge-broker
---

## Service user {#user}

As mosquitto does, the broker is started as root by its service, and switches to an unprivileged user before it opens any file or port:
the `user` and `group` of `/etc/tedge/system.toml` (`tedge` and `tedge` by default), with the supplementary groups of that user.
A device that runs %%te%% as a custom user therefore needs no service override for the broker:

```toml title="file: /etc/tedge/system.toml"
user = "edge"
group = "edge"
```

The broker logs the user and group it switched to when it starts.
If the user or the group does not exist, it does not start, and says which one is missing.
When you change the user, restart the broker: it gives what it has stored in `broker.state.path` to the new user first.

When it is started as any other user, the broker keeps that user: for example a systemd drop-in with `User=`,
`tedge run all` in the `tedge` service (which runs as `tedge`), or a developer's shell.
It cannot start then if its state belongs to another user (`Cannot read /var/tedge/broker/format: Permission denied`).
Stop the broker, and give the state to the user it runs as:

```sh
sudo chown -R tedge:tedge /var/tedge/broker
```

As the broker is no longer root when it opens its listeners, it cannot listen on a port below 1024 by default.
To use one, run it as the user directly, with the capability to bind such ports (`sudo systemctl edit tedge-broker`):

```text
[Service]
User=tedge
AmbientCapabilities=CAP_NET_BIND_SERVICE
```

## Logs

| Runs as | Logs |
|---|---|
| systemd `tedge-broker` service | `journalctl -u tedge-broker` |
| inside `tedge run all` (systemd `tedge` service) | `journalctl -u tedge` |
| OpenRC, SysVinit and runit definitions | `/var/log/tedge-broker.log` |
| s6-overlay | the output of the `tedge-broker-log` service |

The log level is set as for the other %%te%% services (see [log files](../troubleshooting/log-files.md#configure-log-levels)):
with `--log-level`, or in `system.toml`:

```toml title="file: /etc/tedge/system.toml"
[log]
tedge-broker = "debug"
```

Send `SIGHUP` to the broker to apply a changed log level without a restart (`sudo systemctl kill -s HUP tedge-broker`).
`SIGTERM`, `SIGINT` and `SIGQUIT` stop it and save its state.

## Health and diagnostics

As the other %%te%% services, `tedge-broker` publishes its health status on
`te/device/main/service/tedge-broker/status/health` (see [monitoring service health](../troubleshooting/monitoring-service-health.md)):

```sh
tedge mqtt sub 'te/device/main/service/tedge-broker/status/health'
```

`tedge diag collect` includes a `tedge-broker` section (the `09_tedge_broker.sh` diagnostic plugin),
next to the mosquitto one (see [collecting diagnostic logs](../troubleshooting/tedge-diag.md)).

To see what is stored, list the streams and the state of a consumer:

```sh
tedge nats stream ls
tedge nats stream info TEDGE
```

## Ports

| Port | Setting | Default |
|---|---|---|
| MQTT | `mqtt.bind.address`, `mqtt.bind.port` | `127.0.0.1:1883` |
| MQTT for child devices | `mqtt.external.bind.*` | off |
| NATS | `broker.nats.bind.address`, `broker.nats.bind.port` | `127.0.0.1:4222` |
| MQTT over websockets | `broker.mqtt.websocket.bind.*` | off |
| NATS over websockets | `broker.nats.websocket.bind.*` | off |

### A second broker to try things out {#one-off}

The command line can move a broker away from the device's ports and state, to run a throwaway instance next to the device's broker,
or on a laptop where mosquitto already uses 1883:

```sh
tedge run tedge-broker --mqtt 31883 --nats 34222 --state-dir /tmp/tedge-broker
```

| Option | Over | Value |
|---|---|---|
| `--mqtt` | `mqtt.bind.*` | An address such as `0.0.0.0:31883`, or a port on `127.0.0.1` |
| `--nats` (or `--listen`) | `broker.nats.bind.*` | An address, or a port on `127.0.0.1` |
| `--state-dir` | `broker.state.path` | Directory for the streams, MQTT sessions and retained messages |

They apply to a [configuration file](configuration.md#config-file) (`-c`) too.
The other settings still come from `tedge.toml`: listeners it sets up (`mqtt.external.*`, `broker.mqtt.listener.*`, websockets) are opened as well,
and a leaf node connection in `broker.leaf.*` is made. Use `--config-dir` with an empty directory for a broker with the defaults only.

Point the clients at it with environment variables:

```sh
TEDGE_MQTT_CLIENT_PORT=31883 tedge mqtt sub '#'
NATS_URL=nats://127.0.0.1:34222 tedge nats stream ls
```

## Limits {#limits}

| Limit | Value |
|---|---|
| MQTT packet size | 1/8 of the RAM, 1 MiB to 256 MiB (mosquitto: 256 MiB), set with `broker.mqtt.max_packet_size` (see `max_payload` for a [configuration file](configuration.md#config-file)) |
| Messages queued per MQTT session | 10,000, set with `broker.mqtt.max_queued_messages` (`max_queued_messages` in the `mqtt` block of a configuration file). `0` in `tedge.toml` is no limit |
| Bytes queued per MQTT session | 1/64 of the RAM, 256 KiB to 16 MiB, set with `broker.mqtt.max_queued_bytes` (`max_queued_bytes` in the `mqtt` block); one message always fits |
| Bytes queued for all MQTT sessions | 1/32 of the RAM, at least 512 KiB, set with `broker.mqtt.max_total_queued_bytes` (`max_total_queued_bytes` in the `mqtt` block). See [memory](configuration.md#memory) |
| Bytes waiting for a NATS client | 1/64 of the RAM, 512 KiB to 16 MiB, set with `broker.nats.max_pending` (`max_pending` in a configuration file); one message always fits |
| Client connections | As many as the open file limit allows, less an eighth (at least 64, at most 1,024) for the broker's own files. Set with `max_connections` in a configuration file |
| Clients that have not logged in yet | 128 per listener; others wait until one of them has logged in or was disconnected |
| MQTT CONNECT packet | 128 KiB |
| QoS 1 and 2 messages in flight per MQTT client | 100, or fewer if an MQTT 5 client asks for fewer, or once they take as many bytes as a session may queue |
| Levels of an MQTT topic or filter | 200 level separators (`/`), as mosquitto |
| MQTT 5 topic aliases | 10 per client, in each direction |
| Open files (systemd and other init definitions) | 65,536, one per client connection |

When the queue of a connected client is full, the broker stops reading from the publishers that send it messages,
so they slow down instead of losing messages. A client that makes no room for 5 seconds is marked as lagging,
and messages for it are dropped until its queue empties, so that one stuck client cannot hold up the others.
A client that takes no data for 60 seconds is disconnected, or earlier if its keep alive runs out.
The queue of an offline session is not drained, so new messages for it are dropped once it is full.
QoS 0 messages are not kept for an offline client.
The broker logs a warning when a client's queue starts dropping messages, and when it has room again.
A NATS client that does not read fast enough slows down its publishers for a moment, and is disconnected as a slow consumer once its limit is reached.
Size the limit for the longest time a client may be offline: for example, a client that receives 10 messages a second
and may be offline for an hour needs 36,000 messages, and the bytes that these take.
Each queued message counts for its size and 128 bytes, and takes [memory](configuration.md#memory), and space on the disk with persistence.

## Troubleshooting

### The broker exits at start, with status 255

A port it needs is in use, usually by mosquitto:

```text
Error: Another broker, such as mosquitto, is using the port. ...
```

systemd does not restart the service after this exit status, as a restart cannot free the port.
Switch from the other broker with `tedge broker use`, which stops and disables mosquitto
and moves its retained messages (see [installation](install.md#systemd)):

```sh
sudo tedge broker use tedge-broker
```

Or move the broker to free ports with `mqtt.bind.port` and `broker.nats.bind.port`
(or, to try something out, with [command line options](#one-off)).
`systemctl status tedge-broker` shows the error.

### No messages reach the cloud

Check that the built-in bridge is used: `tedge config get mqtt.bridge.built_in` must print `true`.
The broker warns at start when it is `false`, and `tedge connect` refuses to run.
Set it to `true` and run `tedge reconnect <cloud>`.

### tedge connect restarts mosquitto

`tedge connect` restarts `tedge-broker` only while the `tedge-broker` service is running or enabled,
or the `tedge` service when `broker.enable` is `true`.
On init systems other than systemd, `system.toml` needs the `is_enabled` action to detect an enabled service that is not running
(see [switching to tedge-broker](install.md#other-init-systems)).

### Child devices cannot connect

Check the warnings of the broker at start: it does not open the external listener when its TLS settings are incomplete.
When `mqtt.external.bind.interface` has no address yet, or the address or port cannot be used, the broker warns, serves the clients
on the device, and tries again, at least every 30 seconds. It logs `Listening for MQTT clients on` with the address once it succeeds.
With `broker.config_file`, the external listener has to be defined in that file.

### Retained messages are missing after switching from mosquitto

Only `tedge broker use` moves them, not switching the services by hand. See [migrating from mosquitto](migrate-from-mosquitto.md#what-does-not-carry-over).
