---
title: Built-in Message Broker
tags: [Operate, MQTT, NATS, tedge-broker]
sidebar_position: 7
description: Using tedge-broker, the message broker built into %%te%%, in place of mosquitto
---

import DocCardList from '@theme/DocCardList';

`tedge-broker` is a message broker built into the `tedge` binary.
It can be used in place of mosquitto as the local MQTT broker of a %%te%% device.
It serves:

- MQTT 3.1, 3.1.1 and 5 on the usual MQTT port (1883 by default), for the %%te%% components and any other MQTT client
- the [NATS](https://nats.io) client protocol (port 4222 by default, on the loopback interface)
- [JetStream](https://docs.nats.io/nats-concepts/jetstream) streams, which keep the messages published on their subjects on disk, so they can be read again later

MQTT and NATS clients share the same messages: what is published on the MQTT topic `te/device/main///m/env`
is received by a NATS subscriber of the subject `te.device.main././.m.env`, and the other way around
(see [topics and subjects](nats.md#topics-and-subjects)).

`tedge-broker` can run in two ways:

- as the `tedge-broker` service, in place of the mosquitto service, next to the usual `tedge-agent` and `tedge-mapper-*` services
- inside `tedge run all`, which runs the agent, the mappers and the broker in one process (`broker.enable true`)

## When to use it

Consider `tedge-broker` when you need one of the following:

- **Messages kept on disk for replay.** With `broker.stream.enable true`, every message on the %%te%% topics is kept in a stream named `TEDGE`
  (up to 7 days or 64 MiB), and can be read back with [`tedge nats replay`](nats.md#replay).
- **Acknowledged messages that survive a crash of the broker.** An MQTT QoS 1 or 2 publish is acknowledged only after the message is stored,
  and the queues of persistent sessions and retained messages are written as they change, not on an autosave interval.
  See [persistence and durability](persistence.md).
- **One process for all of %%te%%.** With `tedge run all`, the broker, the agent and the mappers share one process.
- **NATS clients.** Applications on the device can use NATS client libraries, key/value buckets and work queues.
- **No separate broker package.** The broker comes with the `tedge` package, so mosquitto does not have to be installed
  (on deb and rpm based systems; see [installation](install.md#packages)).

Keep mosquitto when:

- **Memory is tight.** `tedge-broker` uses more memory than mosquitto when idle,
  as it is part of the larger `tedge` binary. Inside `tedge run all` that cost is shared with the other components.
- **You rely on the mosquitto bridge.** `tedge-broker` has no MQTT bridge of its own.
  The %%te%% built-in bridge (`mqtt.bridge.built_in true`, the default) must be used to connect to the cloud.
- **You customized mosquitto.** Files in `/etc/mosquitto/conf.d` and `/etc/tedge/mosquitto-conf` are not read.
  Some settings have an equivalent (see [migrating from mosquitto](migrate-from-mosquitto.md)), others, such as mosquitto plugins, do not.
- **You need a feature listed in the [known limitations](limitations.md)**, such as `$SYS` topics.

<DocCardList />
