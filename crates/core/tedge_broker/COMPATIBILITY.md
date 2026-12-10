# tedge-broker compatibility

What clients can expect from `tedge-broker` compared with
[nats-server](https://github.com/nats-io/nats-server) and
[mosquitto](https://mosquitto.org/), and how that is checked.

## Support statement

| | |
|---|---|
| NATS client protocol | as nats-server; `INFO` reports `version` **2.11.0** (`COMPATIBLE_NATS_VERSION` in `src/server.rs`), `proto` 1, `headers` true |
| JetStream API | API level **1** (`$JS.API.INFO` reports `api.level: 1`, the level of nats-server 2.11), file storage only, single server |
| Reference nats-server | behaviour is tested against nats-server **2.15.3**, and weekly against the latest release |
| MQTT | **3.1.1** (protocol level 4) and **3.1** (level 3); MQTT 5 is in progress |
| Reference MQTT broker | mosquitto from Ubuntu 24.04 (2.0.x) for MQTT 3.1.1 behaviour; nats-server for the MQTT/NATS mapping |
| Configuration | a subset of the nats-server configuration file format, or `tedge.toml` (see README.md); keys that are not read are logged and ignored |
| Clients | tested with the official clients: nats.go (and so the `nats` CLI) and Eclipse Paho Go; other official NATS clients choose the same API variants from the reported server version |

The server version tells client libraries which API variants they can use, so
tedge-broker reports the oldest nats-server version whose client-visible
behaviour it covers, not the version it is tested against.

"Supported" below means the feature has black-box tests in
`tests/broker-conformance` that pass against the reference broker and against
tedge-broker. "Partial" lists what is missing. "In progress" is being added now;
until it lands, treat it as not supported.

## Core NATS

| Feature | Status | Notes |
|---|---|---|
| `CONNECT`, `INFO`, `PING`/`PONG`, `-ERR` | supported | `verbose`, `echo` and `no_responders` options honoured |
| `PUB`, `SUB`, `UNSUB`, auto-unsubscribe | supported | tier `core` |
| `*` and `>` wildcards | supported | tier `core` |
| Queue groups | supported | tier `core` |
| Request/reply, no-responders status | supported | tier `core` |
| Headers (`HPUB`, `HMSG`) | supported | tier `core` |
| `max_payload` | supported | default 1 MiB, as nats-server |
| Slow consumer handling | supported | a client whose outbound queue fills is disconnected with `-ERR 'Slow Consumer'` |
| Lame duck mode, `connect_urls` | not supported | single server; clients reconnect after a restart |
| Monitoring endpoints (`/varz`, `/connz`, ...) | not supported | |
| `$SYS` system account events | not supported | |
| Websockets | in progress | |

## Security

| Feature | Status | Notes |
|---|---|---|
| TLS on the NATS and MQTT listeners | supported | rustls; tier `secure` |
| Client certificates (`verify`) | supported | tier `secure` |
| Users from client certificates (`verify_and_map`) | supported | e-mail and DNS SANs, then the subject |
| Users with plain text passwords, a single `token` | supported | tier `secure` |
| `no_auth_user` | supported | |
| Publish/subscribe permissions (allow/deny) | supported | NATS: `-ERR 'Permissions Violation ...'`; MQTT: SUBACK 0x80, denied publishes dropped as mosquitto does |
| bcrypt-hashed passwords | in progress | |
| `allow_responses` | in progress | |
| NKEYs, JWTs, accounts, operator mode | in progress | |
| Auth callout | not supported | |

## JetStream

| Feature | Status | Notes |
|---|---|---|
| Stream create, update, info, delete, names, list | supported | tier `js` |
| Limits: `max_msgs`, `max_bytes`, `max_age`, `max_msgs_per_subject`, `max_msg_size`, `max_consumers` | supported | discard old or new, `discard_new_per_subject`; lowering `max_msgs_per_subject` trims what is stored; tier `js-advanced` |
| Limits retention | supported | |
| Work-queue retention | supported | consumer rules (explicit ack, deliver all, no overlapping filters) checked with nats-server's error codes; tier `js-advanced` |
| Interest retention | supported | messages nobody is interested in are not stored; tier `js-advanced` |
| File storage, `sync_interval` (`always` or a period) | supported | stores survive restarts and crashes; tier `js-restart` |
| Memory storage | not supported | refused with error 10028, as nats-server without memory reserved for JetStream |
| Publish acks, dedupe with `Nats-Msg-Id` and `duplicate_window` | supported | |
| `Nats-Expected-Stream`, `-Last-Sequence`, `-Last-Subject-Sequence` | supported | |
| `Nats-Expected-Last-Msg-Id` | supported | |
| Purge | supported | whole stream or by subject, with `keep` or `seq` |
| `deny_delete`, `deny_purge`, `sealed` | supported | |
| Message get, direct get, message delete | supported | direct get batches, `multi_last` and `start_time` end with `204 EOB`; `last_by_subj` may hold wildcards |
| Rollup headers (`Nats-Rollup`) | supported | `sub` and `all`, with `allow_rollup_hdrs` |
| Mirrors and sources | supported | streams of the same server, with filters and subject transforms; `external` (other domains or accounts) is not supported; tier `js-advanced` |
| Stream subject transforms, republish, per-message TTL, counters, scheduling | not supported | refused with error 10052; features of newer nats-server versions than the one reported |
| Consumers: durable and ephemeral, pull and push | supported | tier `js` |
| Deliver policies: all, last, new, by start sequence, by start time, last per subject | supported | |
| Ack policies: explicit, all, none; `ack_wait` redelivery, `max_deliver`, `max_ack_pending` | supported | |
| Replay policy `instant` | supported | `original` (replay at the original pace) is not supported: messages are delivered at once |
| Filter subjects (one or several), `headers_only`, idle heartbeats | supported | |
| Pull request limits: `max_waiting`, `max_batch`, `max_expires`, `max_bytes` | supported | 409 and 408 statuses as nats-server sends them; tier `js-advanced` |
| Flow control for push consumers | supported | asks for an answer after about 1 MiB, stops at 2 MiB until answered |
| Pausing consumers (`pause_until`, `CONSUMER.PAUSE`) | supported | |
| `backoff`, `rate_limit_bps`, `sample_freq`, pinned or overflow priority groups | not supported | |
| Key/value buckets (through client libraries) | supported | tier `kv` |
| Object store (through client libraries) | supported | tier `objstore` |
| Clustering, replicas > 1, leader election | out of scope | an edge broker runs as one server; a stream keeps one copy whatever `num_replicas` says (nats-server without a cluster refuses replicas > 1) |

## MQTT

| Feature | Status | Notes |
|---|---|---|
| MQTT 3.1.1 and 3.1 | supported | tier `mqtt` |
| QoS 0, 1 and 2 | supported | QoS 2 exactly-once to the subscriber |
| Retained messages | supported | survive a crash once acknowledged; tier `mqtt-restart` |
| Last will | supported | |
| Persistent sessions (`clean session` 0), session takeover | supported | queued QoS 1/2 messages survive a crash; tier `mqtt-restart` |
| Keep alive | supported | |
| Flow control towards slow subscribers | supported | the publisher is slowed instead of losing QoS 1 messages; tier `mqtt-flow` (mosquitto drops beyond `max_queued_messages`) |
| MQTT and NATS sharing one namespace (`a/b` = `a.b`) | supported | mapping as nats-server; tier `interop` |
| Streams storing MQTT publishes, PUBACK after storage | supported | tier `interop`, `mqtt-restart` |
| Maximum packet size | supported | 256 MiB, as mosquitto |
| Topic levels `*` or `>` | not supported | refused, as in nats-server, since they are NATS wildcards |
| MQTT 5 | in progress | |
| MQTT over websockets | in progress | |
| Bridges to other MQTT brokers | not supported | use the thin-edge.io built-in bridge (`mqtt.bridge.built_in`) |
| `$SYS` topics | not supported | |

## Server topologies

| Feature | Status | Notes |
|---|---|---|
| Single server | supported | |
| Leaf nodes | in progress | connecting the edge broker to a nats-server hub |
| Clusters, superclusters, gateways | out of scope | |

## Known differences from the references

Some guarantees go beyond the reference brokers, and the conformance suite
relaxes those checks for the reference only (`knownDeviation` in the suite):

- Acknowledged MQTT QoS 1/2 messages for offline persistent sessions and
  retained messages survive a crash; mosquitto saves them only on autosave
  or shutdown.
- A retained message cleared just before a crash stays cleared; nats-server
  can bring it back.
- A slow MQTT subscriber slows the publisher down rather than losing QoS 1
  messages; mosquitto drops them beyond `max_queued_messages`.

## How compatibility is kept

- **Conformance suite.** `tests/broker-conformance` is a Go module that runs the
  same black-box tests, with the official nats.go and Paho clients, against
  nats-server, mosquitto and tedge-broker. Each feature's tests have to pass
  against the reference first. See its README to run it locally.
- **Every change.** The `broker-conformance` workflow
  (`.github/workflows/broker-conformance.yml`) runs on pull requests and pushes
  that touch the broker, `tedge`, the suite or `Cargo.lock`: nats-server
  2.15.3 (pinned, checksum verified) for every tier, mosquitto for the MQTT
  tiers, and tedge-broker for every tier. Any failure fails the run.
- **Upstream drift.** Weekly, and on manual runs, the same matrix runs against
  the latest nats-server release with nats.go and Paho updated to their latest
  versions, so a behaviour change upstream shows up as a red run.
- **Client updates.** Dependabot proposes new nats.go and Paho versions for the
  suite as pull requests, which the workflow tests.
- **System tests.** The Robot Framework system tests can run the core suites
  against a device running `tedge run all` with `broker.enable` (manual runs of
  `build-workflow` with `system_test_setup: tedge-broker`), see
  `.github/system-tests/tedge-broker/README.md`.

When a "partial", "in progress" or "not supported" entry changes, add its tests
to the suite (a new tier file) and update this table in the same change.
