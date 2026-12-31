---
title: Migrating from mosquitto
tags: [Operate, MQTT, tedge-broker]
sidebar_position: 3
description: Which mosquitto settings and data carry over to tedge-broker, and which do not
---

`tedge-broker` reads `tedge.toml`, not the mosquitto configuration.
The settings that %%te%% itself gives mosquitto carry over; anything added to mosquitto by hand does not.
Where that would let clients do more than before, `tedge broker use tedge-broker` [refuses the switch](#access).

## What carries over

| mosquitto | tedge-broker |
|---|---|
| The listener %%te%% configures (`mqtt.bind.address`, `mqtt.bind.port`) | Same settings, same port |
| A listener for the %%te%% clients (`mqtt.client.port` and `mqtt.client.auth.*` pointing at a mosquitto `listener`, with TLS, client certificates or a password file) | Served from `broker.mqtt.listener.*`, which `tedge broker use tedge-broker` sets up. See [below](#tls-listener) |
| The external listener for child devices (`mqtt.external.*`) | Same settings: TLS, client certificates and `bind.interface`. See [configuration](configuration.md#external-listener) |
| Cloud connections with the built-in bridge (`mqtt.bridge.built_in true`) | Unchanged: the bridge runs in the mappers |
| Password file (`password_file`, written by `mosquitto_passwd`) | Readable by `tedge-broker`, from a [configuration file](#passwords) |
| The MQTT message logger plugin | `broker.mqtt.message_log.path` writes the same files |
| Maximum packet size of 256 MiB | An eighth of the device's memory, 256 MiB at most: set `broker.mqtt.max_packet_size` to change it. With a configuration file, set `max_payload` (see [configuration](configuration.md#config-file)) |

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
- **Queue limits.** mosquitto's `max_queued_messages` (1,000 by default) is not read. `tedge-broker` queues up to 10,000 messages per session by default; set `broker.mqtt.max_queued_messages` to change it (see [operations](operations.md#limits)). As in mosquitto, `0` means no limit. The bytes queued are limited too, by default depending on the device's [memory](configuration.md#memory).
  With more retained messages than mosquitto's limit, see [devices with many retained messages](install.md#many-retained) before switching.
- **Fewer rights on the other listeners.** Clients of a second listener, the external listener and websockets can not publish to
  `$SYS/#` and `$JS/API/#` (see [configuration](configuration.md#extra-listeners)).
- **`$SYS` topics.** They are not published (see [known limitations](limitations.md)).

## Restrictions of mosquitto {#access}

`tedge broker use tedge-broker` reads mosquitto's configuration (`/etc/mosquitto/mosquitto.conf`, the directories it includes,
`/etc/mosquitto/conf.d` and `/etc/tedge/mosquitto-conf`) before it changes anything. It refuses the switch when mosquitto restricts clients
in a way that `tedge-broker`, as `tedge.toml` configures it, would not. It names the file, the line, and what to use instead:

| mosquitto | Instead |
|---|---|
| `acl_file`, `plugin`, `auth_plugin`, `global_plugin` | Users with `permissions` in a [configuration file](configuration.md#config-file) |
| `password_file`, or `allow_anonymous false`, on `mqtt.bind.port` | The same, or a listener with `broker.mqtt.listener.password_file` on another port |
| `require_certificate true` on `mqtt.bind.port` | `broker.mqtt.listener.ca_path` or `mqtt.external.ca_path`, on another port |
| `psk_file`, `psk_hint` | Client certificates |
| `bind_interface` | The address of the interface |
| A port that only clients on the device can connect to | The address `127.0.0.1` in `tedge.toml` |
| `crlfile`, `mount_point`, `clientid_prefixes` | Nothing: `tedge-broker` has no such setting |

Plugins that restrict nothing (the message logger, persistence) and the password file plugin on a listener that is taken over are no obstacle.
`tedge-broker` always serves the clients on the device without a password, on `mqtt.bind.port` and, for NATS, on `broker.nats.bind.port`,
unless a configuration file says otherwise. So the switch is also refused when mosquitto asks every client for a password or a certificate.

To switch regardless, add `--allow-wider-access`: the same list is then printed as a warning.
With `broker.config_file`, the listeners and users are the ones of that file, which `tedge broker use` does not compare with mosquitto's:
it lists the restrictions of mosquitto for you to check.

Listeners of mosquitto on ports that `tedge-broker` does not serve are listed as warnings. Their clients cannot connect after the switch.

## The listener for the thin-edge.io clients {#tls-listener}

When the %%te%% clients connect to a listener added to mosquitto, over TLS as the [MQTT TLS configuration](../security/mqtt-tls-configuration.md) guide sets up,
or with a user name and password, `tedge broker use tedge-broker` checks that `tedge-broker` will serve the port they connect to (`mqtt.client.port`), before it stops mosquitto:

- If `tedge.toml` already sets up a listener on that port, the right way (TLS or not, client certificates or not), nothing changes.
- If a `listener` block of mosquitto (in `/etc/mosquitto/mosquitto.conf`, `/etc/mosquitto/conf.d` or `/etc/tedge/mosquitto-conf`)
  serves that port, it is taken over: its certificate, key and password file (`password_file`, or `plugin_opt_password_file`
  of the password file plugin) are copied to `/etc/tedge/device-local-certs/tedge-broker`, readable by the user of `system.toml`
  (the key and passwords by that user only), and `broker.mqtt.listener.*` is set to serve them on the same port and address.
  With `require_certificate true`, the CA (`cafile` or `capath`) is kept, so clients still need a certificate.
  mosquitto's own files stay as they are, for a switch back.
- Otherwise the switch is refused, with the settings to make.

After the services are switched, `tedge broker use` connects as the %%te%% clients do.
If that fails, it switches back to the previous broker, and restores `broker.mqtt.listener.*` in `tedge.toml`.

When mosquitto's listener changes, for example when its certificate is renewed or a user is added to its password file,
run `sudo tedge broker use tedge-broker` again: when `tedge-broker` is already the broker, it takes over the listener again
and restarts `tedge-broker` if anything changed. It does so only while `broker.mqtt.listener.*` still points at its copies;
a listener set up by hand is left alone.

`tedge-broker` writes a line to its log for each client that connects or disconnects, in mosquitto's words
(`New client connected from ... as ...`, `Received DISCONNECT from ...`), so scripts that look for them in the log keep working
with `journalctl -u tedge-broker`.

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
As with mosquitto, a password file without users lets nobody in.

The broker runs as the `tedge` user (see [operations](operations.md#user)),
so copy the file to a place that user can read, as mosquitto's own files are usually readable only by the `mosquitto` user:

```sh
sudo install -m 600 -o tedge -g tedge /etc/mosquitto/passwd /etc/tedge/mosquitto-passwd
```

Then point `broker.config_file` at the configuration file and restart the broker.
The %%te%% components keep using `mqtt.client.auth.username` and `mqtt.client.auth.password_file` to log in.
