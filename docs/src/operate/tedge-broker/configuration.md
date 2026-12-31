---
title: Configuring tedge-broker
tags: [Operate, Configuration, MQTT, NATS, tedge-broker]
sidebar_position: 2
description: The tedge.toml settings of tedge-broker, and its optional nats-server style configuration file
---

`tedge-broker` is configured in one of two ways:

- **By `tedge.toml`** (the default), as the other %%te%% components are.
  The `tedge-broker` service and `tedge run all` with `broker.enable true` read the same settings.
- **By a configuration file** in the format of [nats-server](https://docs.nats.io/running-a-nats-service/configuration),
  when `broker.config_file` is set (or with `tedge-broker -c <file>`).
  This gives access to authentication and permissions, which `tedge.toml` does not cover.

Run `tedge config list --doc broker` for the description of every `broker.*` setting.
After changing a setting, restart the broker: `sudo systemctl restart tedge-broker`, or `sudo systemctl restart tedge` for `tedge run all`.

## tedge.toml settings {#tedge-toml}

### Listeners

| Setting | Default | Description |
|---|---|---|
| `mqtt.bind.address` | `127.0.0.1` | Address of the MQTT listener, as for mosquitto |
| `mqtt.bind.port` | `1883` | Port of the MQTT listener, as for mosquitto |
| `broker.nats.bind.address` | `127.0.0.1` | Address of the NATS listener |
| `broker.nats.bind.port` | `4222` | Port of the NATS listener |

The NATS listener has no authentication when configured by `tedge.toml`:
anyone who can reach it can read and publish any message, and change or delete streams.
Keep it on the loopback interface, or use a [configuration file](#config-file) with users and permissions.

The MQTT listener has no authentication either, as with the default mosquitto configuration of %%te%%.

### A second listener for the clients on the device {#tls-listener}

With mosquitto, local clients that connect over TLS (see [MQTT TLS configuration](../security/mqtt-tls-configuration.md)),
or with a user name and password, use a `listener` block added to mosquitto's configuration.
`tedge-broker` serves the same listener from `tedge.toml`, when `broker.mqtt.listener.bind.port` is set:

| Setting | Description |
|---|---|
| `broker.mqtt.listener.bind.port` | Port of the listener, such as 8883; not set means no second listener |
| `broker.mqtt.listener.bind.address` | Address to listen on; `mqtt.bind.address` (`127.0.0.1`) when not set. A mosquitto `listener 8883` without an address listens on all interfaces, as `0.0.0.0` does |
| `broker.mqtt.listener.cert_file`, `broker.mqtt.listener.key_file` | Server certificate and private key, for TLS. Without both, the listener does not use TLS |
| `broker.mqtt.listener.ca_path` | CA certificates (a file or a directory): only clients with a certificate signed by one of them can connect, as mosquitto's `require_certificate true` with `cafile` |
| `broker.mqtt.listener.password_file` | A password file written by `mosquitto_passwd`: only its users can connect, with their password, as mosquitto's `password_file` with `listener_allow_anonymous false` |

```sh
sudo tedge config set broker.mqtt.listener.bind.port 8883
sudo tedge config set broker.mqtt.listener.cert_file /etc/tedge/device-local-certs/tedge-broker/server.crt
sudo tedge config set broker.mqtt.listener.key_file /etc/tedge/device-local-certs/tedge-broker/server.key
```

`tedge-broker` reads the certificate, key and password file as the user of `system.toml` (`tedge` by default), as mosquitto reads them as `mosquitto`.
The private key and password file have to be readable by that user.
The listener shares sessions and retained messages with the local one, and the %%te%% clients reach it with
`mqtt.client.port` and `mqtt.client.auth.*`, as with mosquitto.

`tedge broker use tedge-broker` sets this up when the %%te%% clients connect to a listener of mosquitto (see [migrating from mosquitto](migrate-from-mosquitto.md#tls-listener)).

### External MQTT listener for child devices {#external-listener}

As with mosquitto, an MQTT listener for clients outside the device, such as child devices, is opened when `mqtt.external.bind.port` is set
(see [MQTT TLS configuration](../security/mqtt-tls-configuration.md)).

| Setting | Description |
|---|---|
| `mqtt.external.bind.port` | Port of the external listener; not set means no external listener |
| `mqtt.external.bind.address` | Address to listen on; `0.0.0.0` when not set |
| `mqtt.external.bind.interface` | Network interface to listen on: the broker listens on an address of this interface. If it has none when the broker starts, the broker opens the listener once it has one |
| `mqtt.external.cert_file`, `mqtt.external.key_file` | Server certificate and private key: clients connect over TLS when both are set |
| `mqtt.external.ca_path` | CA certificates (a file or a directory): only clients with a certificate signed by one of them can connect. Needs TLS |

If the address or port cannot be used when the broker starts, for example because the network is not up yet, the broker logs a warning,
serves the clients on the device, and tries again until it can open the external listener.

The external listener shares sessions and retained messages with the local one.
Its clients can not [administrate the broker](#extra-listeners).
When the TLS settings are incomplete (only one of `cert_file` and `key_file`, or `ca_path` without TLS),
the broker logs a warning and does not open the external listener, rather than opening it with less protection than asked for.

### What clients of the other listeners may not do {#extra-listeners}

Clients of the main MQTT listener (`mqtt.bind.*`, on the loopback interface by default) can use the API of JetStream,
for example to delete a stream by publishing to `$JS/API/STREAM/DELETE/<name>`.
Clients of every other MQTT listener can not: the external listener, `broker.mqtt.listener.*` and MQTT over websockets.
There, messages to `$JS/API/#`, `$JS/<domain>/API/#`, `$JS/ACK/#`, `$JS/FC/#` and `$SYS/#` are refused.

Only a user whose permissions name subjects starting with `$JS.` or `$SYS.` in `publish` can publish to those subjects there,
which needs a [configuration file](#config-file). A general permission such as `>` is not enough.

### Websockets

Websocket listeners are off unless their port is set.

| Setting | Description |
|---|---|
| `broker.mqtt.websocket.bind.port` | Port for MQTT over websockets, on any path, as a mosquitto listener with `protocol websockets` |
| `broker.mqtt.websocket.bind.address` | Address; `mqtt.bind.address` when not set |
| `broker.nats.websocket.bind.port` | Port for NATS over websockets. MQTT clients can use it too, on a path ending in `/mqtt` |
| `broker.nats.websocket.bind.address` | Address; `broker.nats.bind.address` when not set |

Each websocket listener also has `cert_file` and `key_file` (for `wss://`), `ca_path` (to require client certificates)
and `allowed_origins` (web page origins allowed to connect; when not set, any origin is allowed),
for example `broker.mqtt.websocket.cert_file`.

### Storage and the TEDGE stream

| Setting | Default | Description |
|---|---|---|
| `broker.state.path` | `/var/tedge/broker` | Directory of the streams, MQTT sessions and retained messages |
| `broker.state.sync_interval` | `1m` | When stored messages are synced to disk: `always` (before each acknowledgement, so they survive a power cut) or an interval. See [persistence](persistence.md#crashes-and-power-cuts) |
| `broker.stream.enable` | `false` | Keep every message on the %%te%% topics (`mqtt.topic_root`, `te`) in a stream named `TEDGE`, on the disk. See [flash wear](persistence.md#flash-wear) |
| `broker.stream.max_age` | `7d` | Drop messages of the `TEDGE` stream older than this |
| `broker.stream.max_bytes` | `67108864` (64 MiB) | Drop the oldest messages of the `TEDGE` stream beyond this size |

When enabled, the `TEDGE` stream is created, or updated to these limits, each time the broker starts.
See [persistence and durability](persistence.md) for what is stored, and when it reaches the disk.

### Memory

| Setting | Default | Description |
|---|---|---|
| `broker.mqtt.max_queued_messages` | `10000` | Messages queued for an MQTT session before new ones for it are dropped; `0` for no limit |
| `broker.mqtt.max_queued_bytes` | 1/64 of the RAM, 256 KiB to 16 MiB | Bytes queued for an MQTT session before new messages for it are dropped; `0` for no limit |
| `broker.mqtt.max_total_queued_bytes` | 1/32 of the RAM, at least 512 KiB | Bytes queued for all MQTT sessions together; `0` for no limit. At least `broker.mqtt.max_queued_bytes`, if that is set |
| `broker.nats.max_pending` | 1/64 of the RAM, 512 KiB to 16 MiB | Bytes waiting to be sent to a NATS client before it is disconnected as a slow consumer. One message always fits |
| `broker.mqtt.max_packet_size` | 1/8 of the RAM, 1 MiB to 256 MiB | Largest MQTT packet a client may send; a client that sends a larger one is disconnected. The broker holds a packet in memory while it receives it |

The defaults follow the memory that Linux reports (`MemTotal` in `/proc/meminfo`), which can be much less than what is installed,
or the memory limit of the container or service (`MemoryMax=`) that the broker runs in, if that is lower.
`tedge config get` does not show them, but the broker logs what it uses for MQTT sessions when it starts:

```text
Limits of the MQTT queues: 540672 bytes for a session, 1081344 bytes for all of them, with 33 MiB of memory
```

| Memory | One session | All sessions | Largest packet |
|---|---|---|---|
| 33 MiB (a board with 64 MiB, of which Linux gets half) | 528 KiB | 1 MiB | 4 MiB |
| 128 MiB | 2 MiB | 4 MiB | 16 MiB |
| 512 MiB | 8 MiB | 16 MiB | 64 MiB |
| 1 GiB | 16 MiB | 32 MiB | 128 MiB |
| 4 GiB | 16 MiB | 128 MiB | 256 MiB |

When the sessions together reach their limit, new messages for clients that are offline are dropped.
Offline clients get three quarters of it at most, so that a long outage of one does not slow down those that are connected.
Publishers of messages for a connected client wait instead, as they do when its own queue is full.

Queued messages take up to about three times the limit in memory: in the process, and in the files in `/run`, which is in RAM too.
Keep that in mind if you raise the limits, for example to keep more messages during an outage of the cloud connection.
On a device with little memory, limits that are too high do not only cost messages:
the system drops programs from memory and reads them from the flash again all the time, which can bring the whole device to a halt.

The process keeps that memory for later messages once the queues are empty.
Retained messages do not count towards these limits. The broker keeps all of them in memory, however many there are,
and a client that subscribes gets them as it takes them, without a place in its queue.

### Other settings

| Setting | Description |
|---|---|
| `broker.enable` | Run the broker inside `tedge run all` (default `false`). Not used by the `tedge-broker` service |
| `broker.config_file` | A [configuration file](#config-file) used instead of most of the settings above |
| `broker.mqtt.message_log.path` | A directory where the broker records every MQTT message it receives, one JSON line per message, in daily files `mqtt-messages-YYYYMMDD.log` (the format of the mosquitto message logger plugin). Meant for tests and debugging: the files are never removed |
| `broker.leaf.*` | Connect the broker to a NATS server (a hub) as a [leaf node](nats.md#leaf) |
| `broker.nats.client.*` | How [`tedge nats`](nats.md) connects to the broker |

As for any %%te%% setting, each one can also be given as an environment variable, such as `TEDGE_BROKER_ENABLE=true`.

The broker logs a warning at start for `tedge.toml` settings that it cannot apply, for example
`mqtt.bridge.built_in false`, or `mqtt.external.bind.port` together with `broker.config_file`.

## Configuration file {#config-file}

A configuration file in the nats-server format replaces the listener, storage, stream and leaf node settings of `tedge.toml`:
`mqtt.bind.*`, `mqtt.external.*`, `broker.nats.bind.*`, the websocket settings, `broker.state.path`, `broker.stream.*` and `broker.leaf.*`.
`broker.mqtt.message_log.path` still applies.

```sh
sudo tedge config set broker.config_file /etc/tedge/tedge-broker.conf
sudo systemctl restart tedge-broker
```

The `tedge` package installs an example, `/etc/tedge/tedge-broker.conf`:

```text title="file: /etc/tedge/tedge-broker.conf"
listen: 127.0.0.1:4222
max_payload: 268435455

mqtt {
  listen: 127.0.0.1:1883
}

jetstream {
  store_dir: "/var/tedge/broker"
  sync_interval: 1m
}
```

When you use a configuration file:

- Keep `mqtt.bind.address`, `mqtt.bind.port` (or `mqtt.client.host` and `mqtt.client.port`) in `tedge.toml` in line with the `mqtt` block,
  as the agent, the mappers and `tedge mqtt` still use them to connect.
- MQTT is off without an `mqtt` block, and nothing is stored on disk without a `jetstream` block:
  MQTT sessions and retained messages are then kept in memory only.
- `max_payload` is 1 MiB unless set, as in nats-server, and also limits the size of MQTT packets (to `max_payload` plus 64 KiB).
  Set it to `268435455` to accept MQTT packets as large as mosquitto does.
- The `TEDGE` stream is not created. Create the streams you need with [`tedge nats stream add`](nats.md#streams).
- The external listener for child devices is not opened from `mqtt.external.*`: [add it to the file](#file-listeners).

The keys that are read are:

| Key | Description |
|---|---|
| `listen`, or `host` and `port` | NATS listener (default `127.0.0.1:4222`) |
| `server_name`, `max_payload` | As in nats-server |
| `max_pending` | Bytes waiting to be sent to a NATS client before it is disconnected as a slow consumer. By default, it depends on the [memory](#memory) |
| `max_connections` | Clients connected at a time, to all listeners together. By default, as many as the open file limit allows |
| `tls`, `authorization`, `no_auth_user` | TLS, users and permissions of the NATS listener, and of the MQTT listener unless its block has its own |
| `accounts`, `system_account`, `operator`, `resolver`, `resolver_preload` | Accounts and operator mode (JWTs), as in nats-server |
| `jetstream { store_dir, sync_interval, runtime_dir, domain }` | Storage directory; `sync_interval` is `always` or a duration such as `1m` (the default); `runtime_dir` is a directory in RAM for [messages not synced yet](persistence.md#flash-wear) (`/run/tedge-broker` by default for the service, `/run/tedge-run-broker` for `tedge run all`); `domain` for leaf nodes. Always set `store_dir`: `jetstream: enabled` alone stores in the temporary directory |
| `mqtt { listen, host, port, tls, authorization, max_keepalive, max_queued_messages, max_queued_bytes, max_total_queued_bytes, websocket, listeners }` | MQTT listener (port 1883 by default). The [limits](#memory) are as in `tedge.toml`, but `max_queued_messages` cannot be `0`. `listeners` has [more listeners](#file-listeners), such as the one for child devices |
| `websocket { ... }` | NATS (and MQTT on `/mqtt`) over websockets, as in nats-server |
| `leafnodes { remotes, reconnect }` | Connections to NATS hubs, as in nats-server. Set `deny_imports` and `server_name`: see [keeping devices apart](nats.md#leaf-isolation) |

As in nats-server, the case of a key does not matter: `Authorization` is read as `authorization`.
It does matter for names, such as those of users and accounts, and for subjects.

`max_payload` and `max_pending` can have a unit, as in nats-server: `64K` is 64,000 bytes, and `64KB` is 65,536.

Other keys are logged as ignored when the broker starts, unless ignoring them could leave the broker more open than you intended.
The broker does not start, and names the key and its line, when the file has:

- a key it does not know in an `authorization`, `permissions`, `accounts` or `tls` block, which can be a typing mistake;
- a security setting of nats-server that it does not support, such as `auth_callout`;
- `include`, or a variable such as `$PASSWORD`. Put a value that starts with `$` in quotes.

With an `authorization` block, clients have to log in. A block without users, or with an empty `password_file`, lets nobody in,
and the broker logs a warning.

### Example: users and permissions

The `authorization` block follows nats-server. Permissions are NATS subjects (see [topics and subjects](nats.md#topics-and-subjects)):
to subscribe to the MQTT topic filter `te/#`, a user needs both `te` and `te.>`.

```text title="file: /etc/tedge/tedge-broker.conf"
listen: 127.0.0.1:4222
max_payload: 268435455

mqtt {
  listen: 0.0.0.0:1883
  authorization {
    users = [
      {user: tedge, password: "$2a$11$..."}
      {user: sensor, password: "$2a$11$...", permissions: {
        publish: ["te.device.sensor1.>"]
        subscribe: ["te.device.sensor1.>"]
      }}
    ]
  }
}

jetstream {
  store_dir: "/var/tedge/broker"
}
```

Passwords can be in plain text, or bcrypt hashes (as written by `htpasswd -B` or `nats server passwd`).
Keep the file readable only by the broker user when it holds passwords.
A mosquitto password file can be used too, see [migrating from mosquitto](migrate-from-mosquitto.md#passwords).

As the %%te%% components connect to this listener too, give them a user and its password with
`mqtt.client.auth.username` and `mqtt.client.auth.password_file`
(see [username/password authentication](../security/mqtt-tls-configuration.md#username-password-authentication)).
A user denied a subscription gets a SUBACK failure, and a denied publish is acknowledged and dropped, as with mosquitto.

### Example: TLS on the MQTT listener

```text
mqtt {
  listen: 0.0.0.0:8883
  tls {
    cert_file: "/etc/tedge/device-local-certs/server.pem"
    key_file: "/etc/tedge/device-local-certs/server.key"
    ca_file: "/etc/tedge/device-local-certs/ca.pem"
    verify: true
  }
}
```

With `verify_and_map: true` instead of `verify: true`, the client certificate also selects the user:
its e-mail and DNS subject alternative names, then its subject (such as `CN=child1`), are matched against the user names.

### Example: a listener for child devices {#file-listeners}

`listeners` in the `mqtt` block opens [more MQTT listeners](https://github.com/thin-edge/tedge-broker/blob/main/docs/configuration.md#mqtt).
This one is for clients with a certificate signed by the CA, as with `mqtt.external.ca_path` in `tedge.toml`:

```text title="file: /etc/tedge/tedge-broker.conf"
mqtt {
  listen: 127.0.0.1:1883
  listeners: [
    {
      name: "child devices"
      listen: 0.0.0.0:8883
      wait: true
      tls {
        cert_file: "/etc/tedge/device-local-certs/server.pem"
        key_file: "/etc/tedge/device-local-certs/server.key"
        ca_file: "/etc/tedge/device-local-certs/ca.pem"
        verify: true
      }
    }
  ]
}
```

- **Each listener has its own `tls` and `authorization`.** It does not take those of the `mqtt` block or of the file:
  without them, anyone who can reach the port can connect.
- **Set `verify: true` with `ca_file`.** Without it, clients are not asked for a certificate.
- Without a `listen` address, `host` or `interface`, the listener has the address of the `mqtt` block, often `127.0.0.1`,
  which child devices cannot reach.
- With `wait: true`, the broker starts even if the address cannot be used yet, and opens the listener once it can.

### Operator mode: when JWTs expire {#jwt-expiry}

In operator mode, a user can log in while the JWTs of the user, of its account and of the operator are valid.
When that of the user or the account expires, the broker disconnects the user. An expired account does not affect the users of other accounts.
When that of the operator expires, connected clients stay connected, but nobody can log in, and the broker does not start again.

This depends on the clock of the device. A device without a real-time clock can start with a date in 1970, until it gets the time from the network:

- JWTs with a start date (`nbf`) are refused until the clock is set. This includes the operator JWT, so do not give it one.
- Expired JWTs are accepted until the clock is set. Within a minute after that, the broker disconnects their users.
