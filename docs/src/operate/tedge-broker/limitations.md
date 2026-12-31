---
title: Known Limitations
tags: [Operate, MQTT, NATS, tedge-broker]
sidebar_position: 7
description: Features of mosquitto and nats-server that tedge-broker does not have
---

`tedge-broker` covers what %%te%% needs from an MQTT broker, and a large part of nats-server.
It does not have the following. [All features compared](https://github.com/thin-edge/tedge-broker/blob/main/COMPATIBILITY.md) are listed in the repository of the broker.

## Compared with mosquitto

- **No MQTT bridge.** Use the %%te%% built-in bridge (`mqtt.bridge.built_in true`, the default).
- **No `$SYS` topics.**
- **No plugins**, and no mosquitto configuration files. See [migrating from mosquitto](migrate-from-mosquitto.md).
- **MQTT 5 enhanced authentication (AUTH) is refused** with reason code 0x8C (bad authentication method),
  as mosquitto does without an authentication plugin.
- **MQTT 5 request/response information and server reference** are not sent; they are optional in MQTT 5.
- **Topic levels `*` and `>`** are refused, as they would be NATS wildcards.
- **QoS 2 after a crash**: a message whose exchange was not finished, or only just before the broker crashed, can be delivered twice.
  Reconnecting clients, and stopping and starting the broker, do not cause duplicates.
- **argon2id password hashes** in a mosquitto password file are refused.
- **Higher memory use when idle**, as the broker is part of the `tedge` binary. Inside `tedge run all`, that cost is shared with the agent and the mappers.
- **More memory on riscv64 over time**: its packages are linked with zig, whose memory allocator keeps freed memory. In a test
  with that allocator on arm64, the process grew from 6 to 27 MB in 20 minutes of heavy load, and stayed at 4 MB with the
  allocator of musl, which the packages for the other processors use.

## Compared with nats-server

- **No monitoring endpoints** (`/varz`, `/connz` and the others) and no `$SYS` system account events.
- **No auth callout.**
- **A single server**: no clusters, superclusters or gateways. A stream keeps one copy, whatever its number of replicas says.
- **Leaf nodes: remotes only.** The broker can connect to a hub as a leaf node (`broker.leaf.*`), but does not accept leaf nodes itself (hub mode).
  Websocket remotes, compression and a per-remote `account` are not supported.
- **JetStream**:
  - file storage only; memory streams are refused;
  - JetStream in at most one account;
  - no stream subject transforms, republish, per-message TTL, counters or scheduling;
  - no atomic or fast batch publishing;
  - no consumer `rate_limit_bps` or priority groups, no replay at the original pace, and no `flow_control` ack policy: a consumer asking for one is refused;
  - no backup and restore of streams, no resetting of consumers, and no advisories or metrics (`$JS.EVENT.>`, so `sample_freq` has no effect);
  - `compression` is accepted, but messages are stored uncompressed;
  - mirrors and sources only from streams of the same server, and not from streams with work-queue or interest retention;
  - ephemeral consumers survive a restart of the broker, but not a crash or a power cut.
- **Accounts and operator mode**: no activation tokens, no account or user limits, and account updates
  need a restart (no `nats push`). Users can not log in when the broker can not enforce what their JWT, or the template of their scoped signing key, asks for:
  a source address, a time of day, a connection type, a proxy, or permissions with a template such as `{{name()}}`.
  Neither can the users of an account with an auth callout, except its `auth_users`.
  The broker does not start with an export that has an `account_token_position`.
- **Permissions for a queue group** (`"subject queue"`) are not supported: the broker does not start with them.
- **Configuration file**: no `include` and no variables.
- **Subjects have at most 256 tokens.**
- **Lame duck mode** and cluster `connect_urls` are not supported: clients reconnect after a restart.
- **Websockets**: no compression (clients fall back to uncompressed frames), and a client certificate is never mapped to a user.

## With the `nats` command line tool

The [`nats` CLI](https://github.com/nats-io/natscli) works with `tedge-broker` for publishing, subscribing, requests and services,
and for managing streams, consumers, key-value buckets and object stores. These commands do not work:

| Command | Why |
|---|---|
| `nats server list`, `info`, `report` and others, `nats account report`, `nats top` | They need the `$SYS` account |
| `nats backup`, `nats stream backup` and `restore`, `nats account backup` | Streams can not be backed up over the network. To back up the broker, stop it and copy its data directory |
| `nats consumer reset`, `nats consumer unpin` | Not supported |
| `nats events`, `nats trace` | The broker sends no events and does not trace messages: `events` shows nothing, and `trace` times out |
| `nats bench js pub atomic` and `fast`, `nats counter` | They need features of newer nats-server versions |

`nats server check jetstream` reports a stream created with more than one replica as unhealthy, as the broker only keeps one copy.
`nats stream info` and `report` show smaller sizes than for nats-server, because the broker counts the subject, headers and payload of a message, without the overhead of storing it.
The limit `max_bytes` counts the same way.

## Packaging

- The `tedge-broker` and `tedge` services are packaged for systemd only; definitions for other init systems are provided but not packaged.
  See [switching to tedge-broker](install.md#other-init-systems).
