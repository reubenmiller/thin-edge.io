# tedge_broker

A message broker that speaks the [NATS client protocol](https://docs.nats.io/reference/reference-protocols/nats-protocol),
built into the `tedge` multi-call binary as `tedge-broker`.

It replaces mosquitto with a NATS-compatible broker that has JetStream
persistence and replay, and MQTT for existing clients. The user documentation is
in `docs/src/operate/tedge-broker`. It supports:

- core NATS: `PUB`, `HPUB`, `SUB`, `UNSUB` (including auto-unsubscribe), `PING`/`PONG`,
  `*` and `>` wildcards, queue groups, request/reply, headers, no-responders
- JetStream (`$JS.API`): streams with `max_msgs`/`max_bytes`/`max_age`/`max_msgs_per_subject`
  limits, discard old or new, work-queue retention, dedupe by `Nats-Msg-Id`,
  `Nats-Expected-*` headers, purge (whole or by subject), message get and direct get
- consumers: durable and ephemeral, pull and push, every deliver policy,
  `explicit`/`all`/`none` acks, redelivery after `ack_wait`, idle heartbeats,
  pull request limits, pause, flow control
- mirrors and sources, rollup headers, interest retention, deny flags, purge
  options, direct get batches
- key/value buckets and the object store through the standard client libraries
- MQTT 5, 3.1.1 and 3.1 on the same subjects and sessions: QoS 0, 1 and 2,
  retained messages, wills (with delay), persistent sessions with expiry,
  properties, reason codes, topic aliases, subscription options and
  identifiers, shared subscriptions (`$share/...`), message expiry
- NATS and MQTT over websockets (ws and wss)
- TLS (rustls) on every listener, client certificates (`verify`), users picked by
  client certificate (`verify_and_map`), users with plain, bcrypt or
  mosquitto `password_file` passwords, NKEYs, a token, `no_auth_user`,
  publish/subscribe permissions, `allow_responses`, accounts with exports and
  imports, and operator mode (JWTs), as in nats-server
- leaf node remotes to a NATS hub, with a JetStream domain

`COMPATIBILITY.md` lists each feature against nats-server and mosquitto, what
is missing (monitoring endpoints, `$SYS` events, auth callout, MQTT enhanced
authentication, hub mode for leaf nodes, among others) and how the conformance
suite in `tests/broker-conformance` checks it. Clustering is out of scope.

## TLS and authorization

The `tls` and `authorization` blocks follow nats-server. An `mqtt` block can have
its own `tls`, and its own `authorization`; without one, MQTT clients use the
broker's users.

```
tls {
  cert_file: "/etc/tedge/device-local-certs/server.pem"
  key_file: "/etc/tedge/device-local-certs/server.key"
  ca_file: "/etc/tedge/device-local-certs/ca.pem"
  verify_and_map: true          # the client certificate picks the user
}
authorization {
  users = [
    {user: "CN=tedge-agent"}    # matched against the certificate subject
    {user: device, password: "...", permissions: {
      publish: {allow: ["te.>"], deny: ["te.device.main.service.>"]}
      subscribe: ["te", "te.>", "_INBOX.>"]
    }}
  ]
}
no_auth_user: device             # clients without credentials
```

- With `verify_and_map`, a user's name is matched against the certificate's
  e-mail and DNS subject alternative names, then its subject (`CN=alice,O=Acme`).
- Permissions are NATS subjects. MQTT `te/#` is the two subjects `te` and `te.>`,
  so both must be allowed to subscribe to it.
- NATS clients get `-ERR 'Permissions Violation ...'` for a denied publish or
  subscription. MQTT clients get SUBACK failure (0x80) for a denied
  subscription, and a denied publish is acknowledged and dropped, as mosquitto does.
- Passwords are compared in plain text, so keep the configuration file readable only by the broker.

## MQTT

MQTT clients and NATS clients see the same messages. The topic `te/device/main/m/env`
is the subject `te.device.main.m.env`, mapped as nats-server does, which
refuses topics with spaces:

| MQTT | NATS |
|---|---|
| level separator `/` | token separator `.` |
| `.` inside a level | `//` |
| empty level (`a//b`) | token `/` (`a./.b`) |
| space | `/%20` (`my topic` is `my/%20topic`) |
| `+` and `#` | `*` and `>`; `a/#` subscribes to `a` and `a.>` |

So a JetStream stream on `te.>` stores what MQTT clients publish on `te/#`.
Messages from NATS clients reach MQTT subscribers at QoS 0.
Subjects that start with `$` (such as `$JS.API...`) are only delivered for MQTT
filters that start with `$` too, and subjects that are no valid MQTT topic, such
as `a.+`, are not sent to MQTT clients.
Topics have at most 200 level separators, as in mosquitto, and NATS subjects
at most 256 tokens.

With JetStream configured, MQTT QoS 1 and 2 survive a crash of the broker:

- A PUBACK (or PUBREC) is sent only once every stream that captures the topic
  has stored the message. PUBACKs keep the order of the publishes.
- QoS 1 and 2 messages for a persistent session are appended to a journal,
  `<store_dir>/mqtt-queue/`, before the publisher is acknowledged, and removed
  when the subscriber acknowledges them. On start, what is left is queued
  again for its session.
- Retained messages are kept in a log too, `<store_dir>/mqtt-retained/`:
  setting one appends a record and deletes the one it replaces, clearing one
  deletes its record, and the PUBACK waits for these writes. A client that
  subscribes gets them as it takes them: they are not queued for its session.
- Subscriptions of persistent sessions are saved to `<store_dir>/mqtt.dat`
  before the SUBACK.

A log frees a segment only once everything before it is deleted, so one
old record (a message owed to a device that stays offline, a retained
message that never changes) would keep all later segments. Both logs
therefore move their oldest record to the end once they span more than
twice the live records plus 1,024; moved records keep their original order.

Without `sync_interval: always`, "stored" survives a crash of the broker but
not a power cut. With it, the broker syncs to disk before acknowledging.

To spare flash storage, both logs have two tiers: a new record goes to a
directory in RAM (`runtime_dir`, by default `/run/tedge-broker` for the service
and `/run/tedge-run-broker` in `tedge run all`), and only what is still live
after half the sync interval moves to `store_dir`, which is then synced.
Messages delivered before that never reach the disk. A crash loses nothing, a
power cut what is younger than the interval. Without a tmpfs, or with
`sync_interval: always`, records go straight to `store_dir`.

Each session queues up to 10,000 messages and keeps up to 100 QoS 1/2
messages in flight. When the queue of a connected client is full, the
publishing connection (MQTT or NATS) stops reading until there is room, so
the publisher slows down instead of losing messages; its PUBACKs wait too.
If it reconnects meanwhile, what it sends then waits behind these messages.
A client that makes no room for 5 seconds is marked as lagging, and messages
for it are dropped until it empties its queue, so a stuck client cannot hold
up publishers for long: these 5 seconds are for everything a publisher sent at
once, however many clients are stuck. A client that takes no data for
60 seconds is disconnected; its QoS 1 and 2 messages are sent again when it
resumes its session. An offline session's queue is not drained, so new
messages for it are dropped once it is full (mosquitto's
`max_queued_messages`, 1,000 by default). It holds QoS 1 and 2 messages only.

What is queued also has limits in bytes, for each session and for all of them
together, which follow the RAM of the device (`src/limits.rs`), as do the buffers
of JetStream and of the journals. Offline sessions get three quarters of the sum
at most, and a connected client can always have a few messages waiting, so that
sessions left behind do not hold up the others.

Streams are stored under `store_dir` in `src/store/`'s format: append-only
segment files with a CRC per record, and recovery that truncates a write cut
short by a crash. `examples/store_tool.rs` drives the store on its own for
crash testing and benchmarks:

```sh
cargo run --release -p tedge_broker --example store_tool -- bench /tmp/s 1000 100000 128
```

## Running

```sh
tedge run tedge-broker           # configured by tedge.toml, as tedge run all
# or with a nats-server style configuration file
tedge run tedge-broker -c broker.conf
```

Without `-c`, the broker takes the same `tedge.toml` settings as `tedge run all`
with `broker.enable` (see below), including the TEDGE stream and the external
listener. SIGTERM, SIGINT and SIGQUIT stop it and save its state; SIGHUP reloads
the log levels from `system.toml`.

## Portability

Without its default `service` feature, the crate is the broker alone, with no
dependency on the rest of thin-edge.io or on Unix. It builds for Windows, where
CI runs its unit tests, and `examples/broker.rs` runs it:

```sh
cargo run -p tedge_broker --no-default-features --example broker -- -c broker.conf
```

`service` adds what `tedge-broker` and `tedge run all` need: tedge.toml, health
messages, signals and the switch to the `tedge` user.

## Running as tedge-broker

The binary can also run as `tedge-broker` through a symlink to `tedge`.

Any NATS client works against it, for example `nats sub '>'` and `nats pub te.demo hello` with the `nats` CLI.

Configuration file keys that are read: `listen`, `host`, `port`, `server_name`,
`max_payload`, `max_pending`, `max_connections`, in a `jetstream { }` block `store_dir`, `runtime_dir` and `sync_interval`
(`always`, or a duration such as `1m`; default `1m`), and in an `mqtt { }` block
`listen`, `host`, `port` (default 1883), `tls` and `authorization`. MQTT is off
without an `mqtt` block. Top level `tls`, `authorization` and `no_auth_user` are
described below. Other keys are logged and ignored, but the broker does not start
with one that restricts what clients may do, such as `auth_callout`.

```
listen: 127.0.0.1:4222
jetstream {
  store_dir: "/var/lib/tedge-broker"
  sync_interval: always
}
mqtt {
  listen: 127.0.0.1:1883
}
```

## Installing and running it in place of mosquitto

The `tedge` package installs the broker (as the `tedge-broker` symlink made by
`tedge init`), a disabled systemd service, configured by `tedge.toml`, and an
example configuration file, `/etc/tedge/tedge-broker.conf`, for `broker.config_file`.
The package never enables the `tedge-broker` or `tedge` services itself.
mosquitto may still be installed (by `tedge-full`, see below), so disable it when switching:

```sh
systemctl disable --now mosquitto
systemctl enable --now tedge-broker
```

`tedge connect`, `tedge disconnect`, `tedge reconnect` and `tedge refresh-bridges` restart
`tedge-broker` instead of mosquitto while it is running. Use the built-in
bridge (`mqtt.bridge.built_in true`): there is no mosquitto bridge, so these
commands refuse to run with `mqtt.bridge.built_in false`, and the broker warns
about it at start.

If the port is taken (for example mosquitto is still running), the broker exits
with status 255, which systemd does not restart, and `systemctl status` shows why.

`tedge run all` can run the broker in the same process as the agent and the
mappers, configured from `tedge.toml` (or `TEDGE_BROKER_*` variables):

| Setting | Default | |
|---|---|---|
| `broker.enable` | `false` | Run the broker in `tedge run all` |
| `broker.nats.bind.address` | `127.0.0.1` | NATS address. NATS has no authentication from `tedge.toml`, so open it to other hosts with care |
| `broker.nats.bind.port` | `4222` | NATS port |
| `broker.state.path` | `/var/tedge/broker` | Streams, MQTT sessions and retained messages |
| `broker.config_file` | none | A nats-server style file, used instead of the settings above |
| `broker.stream.enable` | `false` | Keep the messages on `mqtt.topic_root` (`te.>`) in the TEDGE stream, for `tedge nats replay` |
| `broker.stream.max_age` | `7d` | Drop stored messages older than this |
| `broker.stream.max_bytes` | `67108864` | Drop the oldest stored messages beyond this size |

MQTT is served on `mqtt.bind.address` and `mqtt.bind.port`, and, as with
mosquitto, on the external listener for child devices when `mqtt.external.bind.port`
is set: `mqtt.external.bind.address` (default `0.0.0.0`), with TLS from
`cert_file` and `key_file`, and client certificates checked against `ca_path` (a
file or a directory). Both listeners share sessions and retained messages.
`mqtt.external.bind.interface` binds the external listener to the interface's
address, as mosquitto's `bind_interface`. If it has none when the broker starts,
or the address or port cannot be used, the broker tries again until it can. The broker
warns and does not open the external listener when the TLS settings are
incomplete. With `broker.config_file`, that file configures the listeners.

Websocket listeners are off unless a port is set: `broker.nats.websocket.bind.port`
(NATS, and MQTT on paths ending in `/mqtt`) and `broker.mqtt.websocket.bind.port`
(MQTT on any path), each with `bind.address`, `cert_file`, `key_file`, `ca_path`
and `allowed_origins`. `broker.leaf.*` connects the broker to a NATS hub as a
leaf node; see `tedge config list --doc broker.leaf`.

`broker.mqtt.message_log.path` makes the broker record every MQTT message it
receives in that directory, as mosquitto's
[message logger plugin](https://github.com/thin-edge/mosquitto-log) does: one
JSON line per message in `mqtt-messages-YYYYMMDD.log`, which its `mqtt-log`
command reads. It is meant for tests and debugging, as the files are never
removed; the system tests use it in place of the plugin (see
`.github/system-tests/tedge-broker`).

MQTT packets can be as large as an eighth of the RAM by default, and at most as
the protocol allows (256 MiB), which is mosquitto's limit. A topic level that is
exactly `*` or `>` is refused, as it would be a NATS wildcard.

With `broker.stream.enable`, the TEDGE stream is created, or updated to the current limits, each time
`tedge run all` starts the broker; with `broker.config_file` the file's owner
manages the streams. Messages published over MQTT are stored too. Empty MQTT
topic levels become the token `/`, so `te/device/child1///m/env` is stored as
`te.device.child1././.m.env`; `tedge nats replay 'te.device.child1.>'` covers
both forms.

```sh
tedge config set broker.enable true
systemctl disable --now mosquitto tedge-agent tedge-mapper-c8y
systemctl enable --now tedge     # runs `tedge run all`
```

The `tedge` service (packaged, disabled by default) runs `tedge run all`, in
place of the separate `tedge-agent` and `tedge-mapper-*` services; it conflicts
with them. With `broker.enable`, `tedge connect` restarts and enables the
`tedge` service and never touches mosquitto; when you run `tedge run all` by
hand, restart it yourself after `tedge connect`. Upgrading the package does not
restart the `tedge` service (the agent inside it may be running the upgrade);
restart it to use the new binary.

Inside `tedge run all`:

- A service control `restart` of `tedge-agent` (from the cloud or
  `tedge service restart tedge-agent`) rebuilds only the agent; the broker and
  mappers stay up. Only after a self-update, when the `tedge` binary on disk has
  changed, does the whole process exit so that systemd starts the new one.
- A component that keeps crashing is retried every minute instead of being
  left down; SIGUSR1 restarts the mappers and retries such a component at once.
- `tedge service restart tedge-mapper-<cloud>` restarts the mappers (Linux
  only); `start`, `restart` and `is_active` of other components act on the
  `tedge` service, and `stop`, `enable` or `disable` of one component are refused.

The templated `tedge-mapper-*@` units conflict with the `tedge` service too.
An enabled `tedge-broker` or `tedge` service is used even when it is not
running (`is_enabled` in `system.toml`), so `tedge connect` never falls back to
mosquitto. The collectd mapper runs inside `tedge run all` when it is
configured. The systemd watchdog is opt-in: add `WatchdogSec=60` with
`systemctl edit tedge`, and `tedge run all` health-checks each of its own
components. Definitions for OpenRC, SysVinit, s6-overlay and runit are in
`configuration/init` (not packaged; stop the services they replace first).
On Debian, `tedge-full` accepts the `tedge-broker` package in place of
mosquitto; rpm uses a boolean dependency, and apk still needs mosquitto.

### Health status and diagnostics

Configured by `tedge.toml` (as the `tedge-broker` service or inside `tedge run all`),
the broker reports its health as the other thin-edge.io services do. It registers
itself as the service `tedge-broker` of the device (`mqtt.device_topic_id`, under
`mqtt.topic_root`), keeps its status retained on
`te/device/main/service/tedge-broker/status/health` (`up`, with `pid` and `time` in
`service.timestamp_format`, once it serves clients; `down` when it stops cleanly),
and answers health checks on `.../service/tedge-broker/cmd/health/check` and on the
device's `.../cmd/health/check`. Being the broker, it publishes these itself and has
no last will: after a crash, `up` stays retained until it is restarted. The mappers
report it to the cloud as any other service, and `tedge-watchdog` monitors it when
`tedge-broker.service` sets `WatchdogSec`; inside `tedge run all`, the watchdog of
the `tedge` service checks it with the other components. Started with `-c` (a
nats-server style file, without `tedge.toml`), it publishes no health status.

`tedge diag collect` runs `09_tedge_broker.sh`, which records which broker is active,
the `tedge-broker` journal (or `/var/log/tedge-broker.log`), the broker settings with
secrets redacted, the file sizes of `broker.state.path` (never its content), and, when
the broker runs, its health status and `tedge nats stream ls`.

The container image holds `/etc/tedge/tedge-broker.conf` for a broker
container; `containers/tedge/docker-compose.tedge-broker.yaml` runs the broker,
agent and Cumulocity mapper as separate containers, or all of them in one with
`tedge run all` (`--profile all`).

## Command-line client

`tedge nats` talks to the broker (or nats-server) over the NATS protocol, as
`tedge mqtt` does over MQTT. The client is `src/client.rs`; it needs no
extra dependencies.

```sh
# --ack waits for the stream's acknowledgement and fails if no stream stores
# the message; it is on whenever a Nats-* header is given
tedge nats pub te.device.child1.m.env '{"temp":21}' -H 'Nats-Msg-Id: c1-1'
tedge nats sub 'te.device.*.m.>' --count 10
tedge nats req '$JS.API.STREAM.INFO.DEVICES' ''

# Manage the streams that keep messages for replay
tedge nats stream ls
tedge nats stream add APP --subject 'app.>' --max-age 1d --max-bytes 10MiB
tedge nats stream info APP
tedge nats stream edit APP --max-age 7d     # keeps the settings not given
tedge nats stream purge APP --subject 'app.orders.>'
tedge nats stream rm APP

# Durable consumers remember how far a reader got: each message they hand
# out is delivered again until it is acknowledged, and readers sharing one
# consumer share its messages (a work queue)
tedge nats consumer add TEDGE alarms --filter 'te.*.*.*.*.a.>'
tedge nats consumer next TEDGE alarms --count 10       # take, print and ack
tedge nats consumer next TEDGE alarms --follow --answer nak
tedge nats consumer ls TEDGE
tedge nats consumer info TEDGE alarms
tedge nats consumer rm TEDGE alarms

# Replay what a stream holds for one device: everything, the last message
# of each subject, from a sequence number or a time, or follow new ones
tedge nats replay 'te.device.child1.>'
tedge nats replay 'te.device.child1.>' --last-per-subject
tedge nats replay 'te.device.child1.>' --since 1h --show-seq
tedge nats replay 'te.device.child1.>' --follow
```

Like `tedge mqtt`, it reads `tedge.toml`, so with no options it reaches the
local broker; each setting can also come from its flag or environment
variable, which take precedence:

| Setting | Default | Flag / variable |
|---|---|---|
| `broker.nats.client.host` | `mqtt.client.host` | `--server` / `NATS_URL` (whole URL) |
| `broker.nats.client.port` | `broker.nats.bind.port` | |
| `broker.nats.client.auth.username` | none | `--user` / `NATS_USER` |
| `broker.nats.client.auth.password_file` | none | `--password` / `NATS_PASSWORD` |
| `broker.nats.client.auth.token_file` | none | `--token` / `NATS_TOKEN` |
| `broker.nats.client.auth.ca_file` | none, and setting it turns on TLS | `--ca-file` |
| `broker.nats.client.auth.cert_file`, `key_file` | none | `--cert-file`, `--key-file` |

`replay` finds the stream that stores the subject (or takes `--stream`),
creates a temporary consumer filtered to the subject, pulls from it and
deletes it at the end. Replay works by subject, so messages for one device
can be replayed because thin-edge.io topics name the device; NATS does not
record which connection published a message.

## Design

- One tokio task per client connection, reading client operations and writing outbound messages.
  There is no separate writer task, which keeps idle connections small.
- Messages are routed by pushing a shared, reference-counted message into a bounded channel per subscriber connection.
  A client that lets that channel fill up is disconnected as a slow consumer.
- Subscriptions are kept in a trie of subject tokens (`sublist.rs`) with separate branches for `*` and `>`.
- JetStream runs on one thread that owns every stream and consumer, so the
  stores need no locks. Connections hand it API requests, acks and publishes
  to stream subjects. It handles everything queued, syncs once if
  `sync_interval: always`, and then sends all the publish acks: one fsync
  covers many publishes.
- MQTT connections (`src/mqtt/`) use the same subscription index and
  per-connection channels as NATS connections. A persistent session keeps its
  subscriptions and its channel while the client is offline, so messages for
  it queue up without any extra routing. Its subscriptions also write each
  QoS 1/2 delivery to the session journal as it is routed. An MQTT publish to
  a stream subject carries an internal reply subject, `$MQTT.ack.<id>.<n>`,
  so JetStream's publish ack comes back to the connection, which then sends
  the PUBACK.
- The broker reports nats-server version 2.11.0 in `INFO` because client
  libraries choose API variants by server version.
