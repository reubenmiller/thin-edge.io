---
title: Known Limitations
tags: [Operate, MQTT, NATS, tedge-broker]
sidebar_position: 7
description: Features of mosquitto and nats-server that tedge-broker does not have
---

`tedge-broker` covers what %%te%% needs from an MQTT broker, and a large part of nats-server.
It does not have the following.

## Compared with mosquitto

- **No MQTT bridge.** Use the %%te%% built-in bridge (`mqtt.bridge.built_in true`, the default).
- **No `$SYS` topics.**
- **No plugins**, and no mosquitto configuration files. See [migrating from mosquitto](migrate-from-mosquitto.md).
- **MQTT 5 enhanced authentication (AUTH) is refused** with reason code 0x8C (bad authentication method),
  as mosquitto does without an authentication plugin.
- **MQTT 5 request/response information and server reference** are not sent; they are optional in MQTT 5.
- **Topic levels `*` and `>`** are refused, as they would be NATS wildcards.
- **argon2id password hashes** in a mosquitto password file are refused.
- **Higher memory use when idle**, as the broker is part of the `tedge` binary. Inside `tedge run all`, that cost is shared with the agent and the mappers.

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
  - no consumer `backoff`, `rate_limit_bps`, `sample_freq` or priority groups, and no replay at the original pace;
  - mirrors and sources only from streams of the same server.
- **Accounts and operator mode**: no activation tokens, no account or user limits, and account updates
  need a restart (no `nats push`).
- **Lame duck mode** and cluster `connect_urls` are not supported: clients reconnect after a restart.
- **Websockets**: no compression (clients fall back to uncompressed frames), and a client certificate is never mapped to a user.

## Packaging

- The `tedge-broker` and `tedge` services are packaged for systemd only; definitions for other init systems are provided but not packaged.
  See [switching to tedge-broker](install.md#other-init-systems).
- On Alpine (apk), `tedge-full` and `tedge-minimal` always install mosquitto. See [packages](install.md#packages).
