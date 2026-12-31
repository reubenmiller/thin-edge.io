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
| MQTT | **5.0** (protocol level 5), **3.1.1** (level 4) and **3.1** (level 3), on the same listeners and sessions |
| Reference MQTT broker | mosquitto from Ubuntu 24.04 (2.0.x) for MQTT 3.1.1 and MQTT 5 behaviour (nats-server has no MQTT 5); nats-server for the MQTT/NATS mapping |
| Configuration | a subset of the nats-server configuration file format, or `tedge.toml` (see README.md); the case of keys does not matter; keys that are not read are logged and ignored, except those that restrict what clients may do (such as `auth_callout`, or a misspelled key in `authorization`, `permissions` or `tls`): with one of these the broker does not start. `include` and `$VARIABLES` are refused too; `max_payload`, `max_pending` and `max_connections` take units (`64K`, `16MB`) |
| Clients | tested with the official clients: nats.go (and so the `nats` CLI), Eclipse Paho Go (MQTT 3.1.1) and Eclipse paho.golang (MQTT 5); other official NATS clients choose the same API variants from the reported server version |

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
| Slow consumer handling | supported | a client with more than `max_pending` bytes waiting for it (by default a 64th of the RAM, 512 KiB to 16 MiB, nats-server 64 MiB; one message always fits), or 65,536 messages, is disconnected with `-ERR 'Slow Consumer'`; publishers are slowed down before that; tier `robust` |
| `max_connections` | supported | for the clients of all listeners together; by default as many as the open file limit allows, less some for the broker's own files (nats-server: 65,536). NATS clients above it get `-ERR 'maximum connections exceeded'`; others are disconnected. A listener has at most 128 clients that have not logged in; more wait to be accepted; tier `robust` |
| Malformed or hostile input | supported | the client gets nats-server's `-ERR` and loses only its own connection. A message to an invalid subject, such as `a..b`, is dropped, with an error for `pedantic` clients only (nats-server delivers it to `>` for others); one with a reply subject of the broker (`$JS.`, `_R_.` or `$MQTT.`) is refused; tier `robust`, and the fuzz targets below |
| Lame duck mode, `connect_urls` | not supported | single server; clients reconnect after a restart |
| Monitoring endpoints (`/varz`, `/connz`, ...) | not supported | |
| `$SYS` system account events | not supported | |
| Websockets (`websocket` block) | partial | ws and wss, `verify`, `same_origin`, `allowed_origins`, `handshake_timeout`, MQTT on paths ending in `/mqtt`; the broker's users and tokens apply, but a client certificate is never mapped to a user, even with the top-level `verify_and_map` (as nats-server). Compression is refused (clients fall back to uncompressed frames); its own `authorization`, `no_auth_user` and `verify_and_map` are refused at start; cookie logins (`jwt_cookie` and others) are ignored. Tier `websocket` |

## Security

| Feature | Status | Notes |
|---|---|---|
| TLS on the NATS and MQTT listeners | supported | rustls; tier `secure` |
| Client certificates (`verify`) | supported | tier `secure` |
| Users from client certificates (`verify_and_map`) | supported | e-mail and DNS SANs, then the subject |
| Users with plain text passwords, a single `token` | supported | tier `secure` |
| `no_auth_user` | supported | |
| Publish/subscribe permissions (allow/deny) | supported | a published subject is matched literally, also one with a `*` or `>` token; NATS: `-ERR 'Permissions Violation ...'`; MQTT: SUBACK 0x80, denied publishes dropped as mosquitto does |
| bcrypt-hashed passwords and tokens | supported | `$2a$`, `$2b$`, `$2x$`, `$2y$`, as `nats server passwd` and `htpasswd -B` write them; NATS and MQTT; tier `auth` |
| `default_permissions` | supported | for users without their own permissions, also those of a password file |
| Permissions with a queue group (`"foo queue"`) | not supported | refused at start |
| `authorization` without users | differs | nobody can log in, also with an empty `password_file` (as mosquitto); nats-server lets everybody in |
| `$MQTT.>` | differs | clients may not publish to it |
| `allow_responses` | supported | `true` or `{max, expires}`, nats-server defaults (1 response within 2 minutes); tier `auth` |
| NKEY users | supported | ed25519 signature of the INFO nonce; tier `auth` |
| Accounts (`accounts`, `system_account`) | partial | subject isolation, stream and service exports and imports (`prefix`, `to`, `accounts`, `response_type`, `response_threshold`), `no_auth_user` in an account; tier `accounts`. Missing: activation tokens, `$N` subject mapping references, `share`, service latency tracking, account limits, `$SYS` services |
| JetStream per account | partial | JetStream serves at most one account: `$G` without accounts, otherwise the account with `jetstream: enabled` (several such accounts are refused at start). Other accounts get error 10039, or reach it through a service import of `$JS.API.>`; streams store imported subjects. MQTT clients use that account; users of other accounts are refused on MQTT; tier `accounts` |
| Operator mode (JWTs) | partial | operator, account and user JWTs, operator and account signing keys (also scoped, and `strict_signing_key_usage`), revocations, bearer tokens (also as the MQTT password), expiry (also of connections that are open, and of accounts), exports and imports and JetStream from account JWTs; `resolver: MEMORY` with `resolver_preload`, or `resolver { dir }` read at start; tier `jwt`. Missing: account updates through `$SYS` (`nats push`; restart to apply), activation tokens, account and user limits, ML-DSA keys. Users can not log in if their JWT, or the template of their scoped signing key, restricts `src`, `times` or connection types, sets `proxy_required`, or has permissions with a queue group or a template function (`{{name()}}`), or if the account has an auth callout and they are not among its `auth_users`. Exports with an `account_token_position` are refused at start |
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
| `Nats-Expected-Stream`, `-Last-Sequence`, `-Last-Subject-Sequence` (also with `-Last-Subject-Sequence-Subject`) | supported | |
| `Nats-Expected-Last-Msg-Id` | supported | |
| Purge | supported | whole stream or by subject, with `keep` or `seq` |
| `deny_delete`, `deny_purge`, `sealed` | supported | |
| Message get, direct get, message delete | supported | direct get batches, `multi_last` and `start_time` end with `204 EOB`; `last_by_subj` may hold wildcards |
| Rollup headers (`Nats-Rollup`) | supported | `sub` and `all`, with `allow_rollup_hdrs` |
| Mirrors and sources | supported | streams of the same server, with filters and subject transforms; `external` (other domains or accounts) is not supported; origins with work-queue or interest retention are refused with error 10052 (nats-server consumes from them), and if such an origin is created later, the mirror or source reports the error and takes nothing; tier `js-advanced` |
| Stream subject transforms, republish, per-message TTL, counters, scheduling | not supported | refused with error 10052; features of newer nats-server versions than the one reported |
| Atomic and fast batch publish | not supported | `allow_atomic` and `allow_batched` are taken off the configuration, as clients set them for any server version; a message of an atomic batch is refused with error 10174 |
| Backup and restore (`STREAM.SNAPSHOT`, `STREAM.RESTORE`), `CONSUMER.RESET` | not supported | error 10003 |
| Advisories and metrics (`$JS.EVENT.>`), message tracing | not supported | |
| First sequence of a stream (`first_seq`), `deleted_details` | supported | at most 100,000 deleted sequences are listed; tier `js-parity` |
| Consumers: durable and ephemeral, pull and push | supported | an ephemeral consumer survives a clean restart, but not a crash, as it is saved on shutdown only (nats-server saves it all the time); the state of a durable one is saved with each sync of the streams, at most every 10s; a `deliver_subject` under `$MQTT.` is refused with error 10112; tiers `js`, `js-parity` |
| Deliver policies: all, last, new, by start sequence, by start time, last per subject | supported | |
| Ack policies: explicit, all, none; `ack_wait` redelivery, `max_deliver`, `max_ack_pending` | supported | |
| Replay policy `instant` | supported | `original` (replay at the original pace) is refused with error 10012 |
| `backoff`, negative acks with a delay | supported | tier `js-parity` |
| Filter subjects (one or several), `headers_only`, idle heartbeats | supported | |
| Pull request limits: `max_waiting`, `max_batch`, `max_expires`, `max_bytes` | supported | 409 and 408 statuses as nats-server sends them; tier `js-advanced` |
| Flow control for push consumers | supported | asks for an answer after about 1 MiB, stops at 2 MiB until answered |
| Pausing consumers (`pause_until`, `CONSUMER.PAUSE`) | supported | |
| `rate_limit_bps`, priority groups, ack policy `flow_control` | not supported | refused with error 10012 |
| `sample_freq` | ignored | it only asks for metrics |
| Key/value buckets (through client libraries) | supported | tier `kv` |
| Object store (through client libraries) | supported | tier `objstore` |
| Clustering, replicas > 1, leader election | out of scope | an edge broker runs as one server; a stream keeps one copy whatever `num_replicas` says (nats-server without a cluster refuses replicas > 1) |

## MQTT

| Feature | Status | Notes |
|---|---|---|
| MQTT 3.1.1 and 3.1 | supported | tier `mqtt` |
| QoS 0, 1 and 2 | supported | QoS 2 is exactly-once for a session that is kept, in both directions, also when the client reconnects or the broker is stopped and started. The packet ids in use are saved only on a clean stop, to spare the flash: after a crash, a QoS 2 message whose exchange was not finished, or only just before the crash, can be delivered twice, but is not lost. mosquitto has the same limit; tier `mqtt` |
| Retained messages | supported | survive a crash once acknowledged; tier `mqtt-restart`. A client that subscribes gets all that match, however many there are and whatever the limits of its queue; they are read as it takes them. One that changes before the client got it is sent only as the new message, or also as the retained one if the client's queue was full meanwhile, as the new message may have been dropped. A client that reconnects before it got all of them gets the rest when it resumes its session, or all of them when it subscribes again; after a restart of the broker, only when it subscribes again |
| Last will | supported | also sent for the clients that are connected when the broker stops, as by mosquitto; tier `mqtt-restart` |
| Persistent sessions (`clean session` 0), session takeover | supported | queued QoS 1/2 messages survive a crash; QoS 0 messages are not kept for an offline client, as in mosquitto by default (`queue_qos0_messages false`). When a session is resumed, the permissions of the user who connects apply: subscriptions and queued messages that it may not have are dropped; tier `mqtt-restart` |
| Keep alive | supported | `max_keepalive` in the `mqtt` block, as mosquitto's: MQTT 5 clients get it as Server Keep Alive, MQTT 3.1.1 clients asking for more are refused; tier `mqtt5` |
| Flow control towards slow subscribers | supported | the publisher is slowed, for 5 seconds at most, instead of losing QoS 1 messages; tier `mqtt-flow` (mosquitto drops beyond `max_queued_messages`). A client that takes no data at all for 60 seconds is disconnected, or earlier by its keep alive |
| MQTT and NATS sharing one namespace (`a/b` = `a.b`) | supported | mapping as nats-server; tier `interop` |
| Streams storing MQTT publishes, PUBACK after storage | supported | tier `interop`, `mqtt-restart` |
| Maximum packet size | supported | 256 MiB, as mosquitto, on a device with 2 GiB of RAM, and an eighth of the RAM with less; with a smaller `max_payload` the limit is `max_payload` + 64 KiB, sent to MQTT 5 clients in CONNACK. Messages larger than an MQTT 5 client's own Maximum Packet Size are not sent to it; tier `mqtt5` |
| External listener for child devices (`mqtt.external.*` in tedge.toml), `bind.interface` | supported | bound to an address of the interface when the broker starts, as mosquitto's `bind_interface`; a `bind.address` that is not one of them is refused, as in mosquitto. One address is used (IPv4 first) where mosquitto opens one per address family. If the address or port of `mqtt.external.*` cannot be used, the broker starts and tries again, where mosquitto exits; tier `external-listener` |
| Topics with spaces | supported | as in mosquitto (nats-server refuses them); NATS clients see them escaped, `my topic` as `my/%20topic`; tier `mqtt`. Control characters such as tabs are refused, as in mosquitto |
| Client ids and user names with control characters | refused | as in mosquitto: CONNACK 0x85 and 0x86 (2 and 4 for MQTT 3.1.1) |
| Topics and filters with many levels | supported | up to 200 level separators (`/`), as mosquitto: a client that publishes on a deeper topic is disconnected. A deeper filter gets a failure in the SUBACK, where mosquitto disconnects. NATS subjects have at most 256 tokens, where nats-server has no limit; tier `mqtt-robust` |
| Topics that start with `$` | supported | not matched by filters that start with a wildcard |
| Subjects of NATS clients that are no valid MQTT topic (with `+`, `#` or control characters, or not UTF-8) | not sent | an MQTT client would have to disconnect |
| Topic levels `*` or `>` | not supported | refused, as in nats-server, since they are NATS wildcards |
| MQTT over websockets | supported | on the NATS `websocket` listener (`/mqtt`, as nats-server), or on its own listener for any path with subprotocol `mqtt` or `mqttv3.1`, as mosquitto (`mqtt { websocket { } }`, or `broker.mqtt.websocket.*` in tedge.toml); ws and wss. Clients log in with the MQTT listener's users and passwords; a client certificate is never mapped to a user, even with `mqtt.tls` `verify_and_map`, where nats-server maps it whichever CA signed it. Tier `websocket` |
| mosquitto password files (`password_file`) | supported | in an `authorization` block, e.g. `mqtt { authorization { password_file: ... } }`; `$7$` (PBKDF2-SHA512) and `$6$` hashes from `mosquitto_passwd`, and bcrypt; `argon2id` is refused at start; tier `mqtt-passwd` |
| MQTT 5 | supported | tier `mqtt5`, against mosquitto; the rows below |
| MQTT 5 properties: user properties, content type, payload format indicator, response topic, correlation data | supported | passed on unchanged, also through retained messages and session queues, across a restart and a crash |
| MQTT 5 reason codes on every ack, server DISCONNECT with a reason | supported | PUBACK 0x10 without subscribers, 0x87 not authorized, 0x97 when a stream that discards new messages is full or JetStream has no room for more requests (MQTT 3.1.1 clients are disconnected in the latter case), 0x80 for other stream errors; DISCONNECT 0x8E (taken over), 0x8D (keep alive), 0x8B (shutting down), 0x81/0x82 (malformed, protocol error), 0x94 (topic alias), 0x95 (packet too large) |
| MQTT 5 session expiry interval, Clean Start, DISCONNECT changing the interval | supported | expiring sessions end that long after a restart too |
| MQTT 5 message expiry interval | supported | expired messages are dropped from queues and retained messages; subscribers get what is left of the interval |
| MQTT 5 topic aliases | supported | from the client: up to 10 (`Topic Alias Maximum`, as mosquitto); to the client: up to its maximum, at most 10, for topics longer than 4 bytes |
| MQTT 5 Receive Maximum, Maximum Packet Size | supported | the broker sends a client at most its Receive Maximum (and at most 100) QoS 1/2 messages at a time; it sets no Receive Maximum of its own (65,535) |
| MQTT 5 subscription options: No Local, Retain As Published, Retain Handling | supported | |
| MQTT 5 subscription identifiers | supported | a message matching several subscriptions of a client is sent once per subscription, each with its identifier |
| Shared subscriptions (`$share/<group>/<filter>`) | supported | for MQTT 5 and, as mosquitto allows, MQTT 3.1.1 clients; each message goes to one member, chosen at random; no retained messages. It is a NATS queue group named `$share/<group>/<filter>`, which NATS clients can join |
| MQTT 5 will delay interval, will properties | supported | a delayed will is sent when the delay or the session ends, unless the client comes back; when the broker stops, it is sent right away, as by mosquitto |
| MQTT 5 assigned client identifier | supported | for an empty client id, also without Clean Start |
| MQTT 5 enhanced authentication (AUTH) | not supported | CONNACK 0x8C (bad authentication method), as mosquitto without an authentication plugin |
| MQTT 5 request/response information, server reference | not supported | optional in MQTT 5; not sent |
| MQTT 5 properties for NATS clients | supported | user properties are NATS headers (and back), the response topic is the reply subject, so MQTT 5 and NATS clients can answer each other's requests; other properties use `Nmqtt-` headers (see `src/mqtt/meta.rs`). A user property such as `Nats-Msg-Id` reaches JetStream as that header |
| Bridges to other MQTT brokers | not supported | use the thin-edge.io built-in bridge (`mqtt.bridge.built_in`) |
| `$SYS` topics | not supported | |
| Malformed or unfinished packets | supported | the client is disconnected without a reply, as mosquitto does; tier `mqtt-robust` |

## Server topologies

| Feature | Status | Notes |
|---|---|---|
| Single server | supported | |
| Leaf node remotes | partial (tier `leaf`) | `leafnodes { remotes: [...] }` or `broker.leaf.*` in tedge.toml: interest in both directions (NATS and MQTT subscribers), queue groups across both sides (local members first), headers, request/reply, `deny_imports`/`deny_exports`, reconnect (`leafnodes.reconnect`, 1s), TLS with client certificates (`tls`, `handshake_first`), user/password or token in the URL, credentials files (JWT + nkey), the permissions the hub gives a limited leaf user (INFO `import`/`export`: subscriptions and messages outside them are not sent, as nats-server does), and nats-server's 10s write deadline (a hub that takes no data for 10s is dropped as a slow consumer). At most 8 MiB of messages wait for a hub; beyond that, messages for it are dropped with a warning (nats-server does not bound it). Missing: queue-specific permission entries (`"subject queue"`), compression (sent as `compression: off`), websocket remotes, a remote `account` setting: remotes always serve the home account (the one with JetStream and MQTT, `$G` without `accounts`), so subscribers and publishers of other accounts are not seen by the hub, the `$LDS` loop-detection subject, and the hub's discovered `leafnode_urls`. Local streams do not announce their subjects, so a message published on the hub is stored by a leaf stream only if a client of the leaf also subscribes to it |
| JetStream domain | supported (tier `leaf`) | `jetstream { domain }` or `broker.leaf.jetstream_domain`: the hub reaches the broker's JetStream as `$JS.<domain>.API` (streams, consumers, fetch and acks), the domain is in `INFO`, and `$JS.API` stays local in both directions. The leaf announces `$JS.ACK.>` rather than one subject per consumer, so the hub also sends it acks for its own consumers, which are ignored |
| Accepting leaf nodes (hub mode) | not supported | `leafnodes { listen }` is ignored with a warning |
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
- A message stored in a stream before the clock of the device is set (before
  2001) gets the time of the one before it, so that `max_age` does not remove
  it once the clock is set; nats-server keeps the wrong time.
- MQTT 5 sessions, with their subscription options and identifiers, and the
  properties of queued and retained messages survive a crash; mosquitto saves
  them only on autosave or shutdown, and only for sessions that did not
  connect with Clean Start.

Where MQTT 5 lets a broker choose, tedge-broker follows the specification and
the suite accepts either: DISCONNECT 0x94 for a topic alias of 0 (mosquitto
0x82), PUBCOMP 0x92 for an unknown packet id (mosquitto 0x00), and a will
keeps its content type (mosquitto 2.1 drops it). Like mosquitto, it does not
check that a payload marked as UTF-8 is UTF-8, and does not disconnect a
client that sends more QoS 2 messages at once than its Receive Maximum.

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
- **Fuzzing.** Every parser of untrusted input (the NATS and MQTT protocols,
  the configuration file, TLS files and certificates, the JetStream API, the
  MQTT topic mapping, and the store and MQTT state files) has a cargo-fuzz
  target in `crates/core/tedge_broker/fuzz`. The `broker-fuzz` workflow
  runs each one nightly and keeps the crashing input as an artifact.
- **System tests.** The Robot Framework system tests can run the core suites
  against a device running `tedge run all` with `broker.enable` (manual runs of
  `build-workflow` with `system_test_setup: tedge-broker`), see
  `.github/system-tests/tedge-broker/README.md`.

When a "partial", "in progress" or "not supported" entry changes, add its tests
to the suite (a new tier file) and update this table in the same change.
