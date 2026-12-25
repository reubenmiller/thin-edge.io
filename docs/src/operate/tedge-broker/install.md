---
title: Switching to tedge-broker
tags: [Operate, Installation, MQTT, tedge-broker]
sidebar_position: 1
description: How to run tedge-broker in place of mosquitto, and how to switch back
---

`tedge-broker` is part of the `tedge` package, so there is nothing more to install.
It is not started by default: a device keeps using mosquitto until you switch.

Only one broker can listen on the MQTT port (`mqtt.bind.port`, 1883 by default),
so mosquitto has to be stopped and disabled before `tedge-broker` starts.

Before switching, check that the built-in bridge is in use, as `tedge-broker` cannot run the mosquitto bridge:

```sh
tedge config get mqtt.bridge.built_in
```

If it prints `false`, set it to `true` and reconnect to the cloud first:

```sh
sudo tedge config set mqtt.bridge.built_in true
sudo tedge reconnect c8y
```

`tedge connect`, `tedge disconnect`, `tedge reconnect` and `tedge refresh-bridges` refuse to run
with `mqtt.bridge.built_in false` while `tedge-broker` is the local broker.

Also read [migrating from mosquitto](migrate-from-mosquitto.md) to see which mosquitto settings and data carry over.

## As a service, in place of mosquitto (systemd) {#systemd}

The `tedge-broker` service runs the broker on its own, next to the `tedge-agent` and `tedge-mapper-*` services.
It is configured by `tedge.toml` (see [configuration](configuration.md)).

```sh
sudo tedge broker use tedge-broker
```

This:

1. checks that `tedge-broker` can take over: `mqtt.bridge.built_in` must be `true`, and clients must not be able to do more
   than with mosquitto (see [restrictions of mosquitto](migrate-from-mosquitto.md#access))
2. saves the retained messages of mosquitto (entity registrations, twin data, capabilities, ...)
   to a file, `<data.path>/broker-retained-<time>.jsonl` by default (`--backup <file>` to choose another).
   If mosquitto runs but its messages cannot be read, or [not all of them](#many-retained), the command fails and changes nothing
3. stops mosquitto and starts `tedge-broker`
4. publishes the saved retained messages on `tedge-broker`, and checks that it has them.
   If `tedge broker use` has switched away from `tedge-broker` before, it clears the retained messages that `tedge-broker` still has from then
   and mosquitto has no more, such as those of cleared alarms or removed child devices. It cannot do so if mosquitto was not running.
   What clients publish on `tedge-broker`, or clear, before this step is kept, such as the status of a command that has just finished.
   To tell it from old messages, the command relies on having done all the switches itself:
   if you start and stop the brokers by hand in between, `tedge-broker` may keep messages that are older than those of mosquitto
5. enables `tedge-broker` and disables mosquitto
6. restarts the running %%te%% services (agent, mappers, plugins) so that they connect to the new broker

If a step from 3 to 5 fails, mosquitto is started and enabled again with its retained messages, `tedge.toml` is as before, and the command fails.
If mosquitto does not start again either, for example because its configuration was changed since it last started, the message says so.
Repair and start it, then publish the saved messages with `sudo tedge broker restore-retained <file>`.
Pressing Ctrl-C or losing the terminal does not interrupt the steps from 3 on.

The file is kept, readable by root only. Delete it when you no longer need it.
A second file, `<data.path>/last-retained-mosquitto.jsonl`, is for the switch back:
it tells which messages mosquitto had already, so that those that are outdated by then can be cleared. Keep it.
Persistent sessions, the messages mosquitto queued for offline clients, are not moved.
When you go back to a broker that was used before, it still has the persistent sessions of that time, and delivers what was queued in them.

If `tedge-broker` already runs, for example because you started it with `systemctl start`, the command makes it the broker that starts at boot.

Check the result:

```sh
tedge broker status
tedge mqtt sub 'te/#' --retained-only --duration 2s
```

While the `tedge-broker` service is running or enabled, `tedge connect`, `tedge disconnect`,
`tedge reconnect` and `tedge refresh-bridges` restart `tedge-broker` instead of mosquitto.
The `tedge-broker` unit declares `Conflicts=mosquitto.service`, so starting one stops the other.

### Devices with many retained messages {#many-retained}

mosquitto sends a new subscriber only as many retained messages as fit into its queue, `max_queued_messages` (1,000 by default), and drops the others.
`tedge broker use` therefore reads them several times if needed, and compares their number with the one that mosquitto publishes on
`$SYS/broker/retained messages/count` (it cannot do that with `sys_interval 0`).
If some are still missing at the end of `--timeout` (30 seconds by default), it says how many, and does not switch.
If mosquitto dropped them, remove the limit in its configuration, and try again:

```sh
echo "max_queued_messages 0" | sudo tee /etc/mosquitto/conf.d/max-queued-messages.conf
sudo systemctl restart mosquitto
```

mosquitto has to be restarted for that: reloading its configuration does not change the limit.
It keeps its retained messages over a restart only with `persistence true`, as the packages of Debian and Ubuntu set it.

mosquitto also counts retained messages that it does not let %%te%% see: those that an ACL forbids to read,
and those on topics that start with `$` (other than `$SYS`), which a subscription to `#` does not include.
More queue space does not help then. Let the clients read them, or go on without them:

```sh
sudo tedge broker use tedge-broker --allow-missing-retained
```

## Inside tedge run all {#tedge-run-all}

`tedge run all` runs the agent and the mappers in one process.
With `broker.enable true`, it runs the broker in that process too, before the other components start.
The `tedge` service (packaged, disabled by default) runs `tedge run all`,
in place of the separate `tedge-agent` and `tedge-mapper-*` services, which it conflicts with.

```sh
sudo tedge config set broker.enable true
sudo systemctl disable --now mosquitto tedge-agent tedge-mapper-c8y
sudo systemctl enable --now tedge
```

Disable the services of every mapper you use (for example `tedge-mapper-aws` or `tedge-mapper-az` as well).
`tedge run all` runs every mapper configured in `tedge.toml`.

With `broker.enable true`:

- `tedge connect` restarts and enables the `tedge` service, and never starts mosquitto.
  If you run `tedge run all` by hand instead of as a service, restart it yourself after `tedge connect`.
- A restart of `tedge-agent` from the cloud restarts only the agent: the broker and the mappers stay up.
  `tedge service restart tedge-agent` on the device restarts the whole `tedge` service, with the broker, so its clients have to reconnect.
- Upgrading the `tedge` package does not restart the `tedge` service, since the agent inside it may be running the upgrade.
  Restart the service to use the new binary.

The systemd watchdog is off for the `tedge` service by default.
To turn it on, add `WatchdogSec=60` to the `[Service]` section with `sudo systemctl edit tedge`.

## Other init systems {#other-init-systems}

The `tedge-broker` and `tedge` services are packaged for systemd only.
Definitions for OpenRC, SysVinit, s6-overlay and runit are in the
[`configuration/init`](https://github.com/thin-edge/thin-edge.io/tree/main/configuration/init) folder of the %%te%% repository,
next to a README that describes them. Install them as the other [tedge-services](../installation/init-systems.md) definitions are installed.

These init systems do not stop a conflicting service, so the definitions refuse to start while the other broker is in use:

| Init system | What is checked |
|---|---|
| OpenRC, SysVinit | a running `mosquitto` process; stop and disable mosquitto first |
| runit | the same; runit starts services in parallel at boot, so enable only one broker |
| s6-overlay | `tedge-broker` starts only with `SERVICE_TEDGE_BROKER=1`, and refuses to start unless `SERVICE_MOSQUITTO=0` |

`tedge connect` and `tedge disconnect` find which broker is in use with the `is_enabled` action of
`/etc/tedge/system.toml` (see [init system configuration](../../references/init-system-configuration.md)).
Without it, only `is_active` is used, and a `tedge-broker` or `tedge` service that is enabled but not running is not detected.

## Packages {#packages}

The `tedge` package installs:

- the broker itself, run as `tedge-broker` (a symbolic link to `tedge` created by `tedge init`) or as `tedge run tedge-broker`
- the `tedge-broker` and `tedge` systemd services, disabled (deb and rpm packages)
- an example configuration file, `/etc/tedge/tedge-broker.conf`, which is used only when `broker.config_file` points to it

The `tedge-full` and `tedge-minimal` packages depend on mosquitto, or on the `tedge-broker` package, which is a virtual package
that depends only on `tedge`. Installing it lets you remove mosquitto, and keep `tedge-full` or `tedge-minimal` installed:

```sh tab={"label":"Debian/Ubuntu"}
sudo apt-get install tedge-broker
sudo apt-get remove mosquitto
```

```sh tab={"label":"RHEL/Fedora"}
sudo dnf install tedge-broker
sudo dnf remove mosquitto
```

Installing the `tedge-broker` package does not switch the broker: follow the steps above for that.
mosquitto is the first alternative, so apt installs it by default: on a new device, install `tedge-broker` before `tedge-full` to do without mosquitto.
The rpm dependency is a boolean dependency, which needs rpm 4.13 or later (RHEL 8 and later).
When no repository has mosquitto, for example on RHEL without EPEL, `dnf` installs `tedge-broker` for it:
the device then has no broker until you run `sudo tedge broker use tedge-broker`.

```sh tab={"label":"Alpine"}
sudo apk add tedge-broker
```

:::note
On Alpine, installing the `tedge-broker` package removes mosquitto at once, if it was only installed for `tedge-full` or `tedge-minimal`.
Install the OpenRC definition of `tedge-broker` described above first, and start it right after,
as the device has no broker in between. `sudo apk del tedge-broker` installs mosquitto again.
:::

## Switching back to mosquitto {#switch-back}

From the `tedge-broker` service:

```sh
sudo tedge broker use mosquitto
```

It moves the retained messages back to mosquitto, as in the other direction.

From `tedge run all`:

```sh
sudo systemctl disable --now tedge
sudo tedge config set broker.enable false
sudo systemctl enable --now mosquitto
sudo tedge reconnect c8y
```

Then enable the separate services again, unless you keep using `tedge run all` with mosquitto:

```sh
sudo systemctl enable --now tedge-agent tedge-mapper-c8y
```

If you removed mosquitto, install it again first. The messages, sessions and streams stored by `tedge-broker`
stay in `broker.state.path` (`/var/tedge/broker` by default) and are not moved to mosquitto. Delete that directory once you no longer need them.

On Debian and Ubuntu, purging the `tedge` package (`apt-get purge tedge`) deletes `/var/tedge/broker` and the saved retained messages in `/var/tedge`.
Removing it does not, and neither deletes a `broker.state.path` or `data.path` of your own.
