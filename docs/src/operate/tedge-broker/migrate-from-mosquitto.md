---
title: Migrating from mosquitto
tags: [Operate, MQTT, tedge-broker]
sidebar_position: 3
description: Which mosquitto settings and data carry over to tedge-broker, and which do not
---

`tedge-broker` reads `tedge.toml`, not the mosquitto configuration.
The settings that %%te%% itself gives mosquitto carry over; anything added to mosquitto by hand does not.

## What carries over

| mosquitto | tedge-broker |
|---|---|
| The listener %%te%% configures (`mqtt.bind.address`, `mqtt.bind.port`) | Same settings, same port |
| A TLS listener for the %%te%% clients (`mqtt.client.port` and `mqtt.client.auth.*` pointing at a mosquitto `listener` with `certfile` and `keyfile`) | Served from `broker.mqtt.tls.*`, which `tedge broker use tedge-broker` sets up. See [below](#tls-listener) |
| The external listener for child devices (`mqtt.external.*`) | Same settings: TLS, client certificates and `bind.interface`. See [configuration](configuration.md#external-listener) |
| Cloud connections with the built-in bridge (`mqtt.bridge.built_in true`) | Unchanged: the bridge runs in the mappers |
| Password file (`password_file`, written by `mosquitto_passwd`) | Readable by `tedge-broker`, from a [configuration file](#passwords) |
| The MQTT message logger plugin | `broker.mqtt.message_log.path` writes the same files |
| Maximum packet size of 256 MiB | Same with `tedge.toml`; with a configuration file, set `max_payload` (see [configuration](configuration.md#config-file)) |

## What does not carry over

- **Persistent sessions and queued messages.** mosquitto keeps them in its own database (`mosquitto.db`),
  which `tedge-broker` does not read.
- **Retained messages, unless `tedge broker use` moves them.** `tedge-broker` does not read `mosquitto.db` and starts without them. This includes retained messages that %%te%% relies on,
  such as entity registrations, twin data and the capabilities of the agent.
  `tedge broker use tedge-broker` copies them from mosquitto to `tedge-broker`, and keeps a copy in a file
  (see [installation](install.md#systemd)). When switching by hand, the %%te%% services publish their own again when they restart,
  but entities registered by other clients, for example child devices, have to be registered again.
- **The mosquitto bridge** (`mqtt.bridge.built_in false`). `tedge-broker` has no bridge of its own; use the built-in bridge.
- **Custom mosquitto configuration.** Files in `/etc/mosquitto/mosquitto.conf`, `/etc/mosquitto/conf.d` and `/etc/tedge/mosquitto-conf` are not read.
  Other extra listeners, `allow_anonymous`, ACL files and plugins have to be configured again in a
  [configuration file](configuration.md#config-file), where the feature exists.
  Access control lists become `permissions` of users, on NATS subjects.
- **Queue limits.** mosquitto's `max_queued_messages` (1,000 by default) is not read. `tedge-broker` queues up to 10,000 messages per session by default; set `broker.mqtt.max_queued_messages` to change it (see [operations](operations.md#limits)).
- **`$SYS` topics.** They are not published (see [known limitations](limitations.md)).

## TLS listener for the thin-edge.io clients {#tls-listener}

When the %%te%% clients connect to mosquitto over TLS, as the [MQTT TLS configuration](../security/mqtt-tls-configuration.md) guide sets up,
`tedge broker use tedge-broker` checks that `tedge-broker` will serve the port they connect to (`mqtt.client.port`), before it stops mosquitto:

- If `tedge.toml` already sets up a listener on that port, the right way (TLS or not, client certificates or not), nothing changes.
- If a `listener` block of mosquitto (in `/etc/mosquitto/mosquitto.conf`, `/etc/mosquitto/conf.d` or `/etc/tedge/mosquitto-conf`)
  serves that port with `certfile` and `keyfile`, it is taken over: its certificate and key are copied to
  `/etc/tedge/device-local-certs/tedge-broker`, readable by the user of `system.toml` (the key by that user only),
  and `broker.mqtt.tls.*` is set to serve them on the same port and address. With `require_certificate true`, the CA (`cafile` or `capath`)
  is kept, so clients still need a certificate. mosquitto's own files stay as they are, for a switch back.
- Otherwise the switch is refused, with the settings to make.

After the services are switched, `tedge broker use` connects as the %%te%% clients do.
If that fails, it switches back to the previous broker.

When the certificate or key is renewed, copy the new files to `/etc/tedge/device-local-certs/tedge-broker` too,
or point `broker.mqtt.tls.cert_file` and `key_file` at files that the user of `system.toml` can read.

## Passwords {#passwords}

A mosquitto password file can be used as it is, in an `authorization` block:

```text title="file: /etc/tedge/tedge-broker.conf"
max_payload: 268435455

mqtt {
  listen: 127.0.0.1:1883
  authorization {
    password_file: "/etc/tedge/mosquitto-passwd"
  }
}

jetstream {
  store_dir: "/var/tedge/broker"
}
```

The `$7$` (PBKDF2-SHA512) and `$6$` hashes written by `mosquitto_passwd`, and bcrypt hashes, are accepted.
`argon2id` hashes are refused when the broker starts.

The broker runs as the `tedge` user (see [operations](operations.md#user)),
so copy the file to a place that user can read, as mosquitto's own files are usually readable only by the `mosquitto` user:

```sh
sudo install -m 600 -o tedge -g tedge /etc/mosquitto/passwd /etc/tedge/mosquitto-passwd
```

Then point `broker.config_file` at the configuration file and restart the broker.
The %%te%% components keep using `mqtt.client.auth.username` and `mqtt.client.auth.password_file` to log in.
