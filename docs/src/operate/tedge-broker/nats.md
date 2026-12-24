---
title: Using NATS and JetStream
tags: [Operate, NATS, tedge-broker]
sidebar_position: 5
description: Publishing, subscribing and replaying messages over NATS with tedge nats
---

Besides MQTT, `tedge-broker` serves the [NATS](https://docs.nats.io/nats-concepts/overview) client protocol,
with [JetStream](https://docs.nats.io/nats-concepts/jetstream) streams.
Any NATS client works with it: the [`tedge nats`](../../references/cli/tedge-nats.md) command,
the `nats` CLI, or a NATS client library in an application.

`tedge nats` does over NATS what `tedge mqtt` does over MQTT. It reads `tedge.toml`, so it needs no options on the device itself.

## Topics and subjects {#topics-and-subjects}

MQTT and NATS clients see the same messages. An MQTT topic is a NATS subject, mapped as nats-server does (which refuses topics with spaces):

| MQTT | NATS |
|---|---|
| level separator `/` | token separator `.` |
| `+` and `#` wildcards | `*` and `>` wildcards; `a/#` matches the subjects `a` and `a.>` |
| empty level, as in `te/device/main///m/env` | token `/`: `te.device.main././.m.env` |
| `.` inside a level | `//` |
| space inside a level | `/%20`: `my topic` is `my/%20topic` |

Most %%te%% topics have empty levels, so their subjects have `/` tokens:

| MQTT topic | NATS subject |
|---|---|
| `te/device/main///m/env` | `te.device.main././.m.env` |
| `te/device/child1///a/temp_high` | `te.device.child1././.a.temp_high` |
| `te/device/main/service/tedge-agent/status/health` | `te.device.main.service.tedge-agent.status.health` |

A filter that ends in `>`, such as `te.device.child1.>`, catches both forms.
To filter on the kind of message, give each level a wildcard: `te.*.*.*.*.m.>` matches the measurements of every entity.

Messages published by NATS clients reach MQTT subscribers with QoS 0, so they are not kept for an MQTT client that is offline.
An MQTT topic level that is exactly `*` or `>` is refused, as it would be a NATS wildcard.
A subject that is not a valid MQTT topic, because it contains `+` or `#`, is not sent to MQTT clients.
Subjects that start with `$` reach only MQTT clients whose filter starts with `$` too.

## Publish, subscribe and request

```sh
# Publish a measurement of the main device
tedge nats pub te.device.main././.m.env '{"temperature":21.3}'

# Wait for a stream to store the message, and fail if it does not
tedge nats pub te.device.main././.m.env '{"temperature":21.3}' --ack

# Subscribe to the measurements of every entity, and exit after 10 messages
tedge nats sub 'te.*.*.*.*.m.>' --count 10

# Send a request and print the first reply
tedge nats req '$JS.API.INFO' ''
```

`--ack` prints the stream and sequence number that stored the message. It is on whenever a `Nats-*` header is given,
for example `-H 'Nats-Msg-Id: m-1'`, which makes the stream drop a second message with the same id.

## Replay {#replay}

`tedge nats replay` reads back what a stream holds on a subject.
Messages on the %%te%% topics are only stored with [`broker.stream.enable true`](persistence.md#the-tedge-stream).
It finds the stream that stores the subject (or takes `--stream`), and exits at the end of the stream unless `--follow` is given.

```sh
# Everything stored for a child device
tedge nats replay 'te.device.child1.>'

# The last message of each topic, such as the latest value of every measurement type
tedge nats replay 'te.>' --last-per-subject

# Messages of the last hour, with their sequence numbers and times
tedge nats replay 'te.device.child1.>' --since 1h --show-seq

# From a sequence number, then keep printing new messages
tedge nats replay 'te.>' --seq 42 --follow
```

Replay works by subject. NATS does not record which connection published a message:
"all the messages of one device" works because the %%te%% topics name the device.

## Streams {#streams}

A stream keeps the messages published on its subjects, up to its limits.
The [`TEDGE` stream](persistence.md#the-tedge-stream) is created by the broker if `broker.stream.enable` is `true`; create others for your own subjects:

```sh
tedge nats stream add APP --subject 'app.>' --max-age 1d --max-bytes 10MiB
tedge nats stream ls
tedge nats stream info APP
tedge nats stream edit APP --max-age 7d     # keeps the settings that are not given
tedge nats stream purge APP --subject 'app.orders.>'
tedge nats stream rm APP
```

A stream cannot store subjects that another stream already stores, so a new stream cannot take subjects under `te.>` while the `TEDGE` stream exists.
Streams are stored on disk only: `--storage memory` is refused.

## Durable consumers

A durable consumer remembers how far its readers got in a stream. Each message it hands out is delivered again
until it is acknowledged, and readers sharing a consumer share its messages, as in a work queue.

```sh
# A consumer of the alarms of every entity
tedge nats consumer add TEDGE alarms --filter 'te.*.*.*.*.a.>'

# Take the next 10 messages, print and acknowledge them
tedge nats consumer next TEDGE alarms --count 10

# Keep taking messages as they come; hand each one back to be delivered again
tedge nats consumer next TEDGE alarms --follow --answer nak

tedge nats consumer ls TEDGE
tedge nats consumer info TEDGE alarms
tedge nats consumer rm TEDGE alarms          # the stream's messages are kept
```

A message that is not answered is delivered again after the ack wait (`--ack-wait`, 30 seconds by default).

## Connecting to a NATS server (leaf node) {#leaf}

The broker can connect to a nats-server (the hub) as a leaf node, so that the hub's clients get what the device publishes:

```sh
sudo tedge config set broker.leaf.url tls://hub.example.com:7422
sudo tedge config set broker.leaf.credentials_file /etc/tedge/device-certs/leaf.creds
sudo systemctl restart tedge-broker
```

The port is the one of the hub's `leafnodes` block, not the one for clients.

| Setting | Description |
|---|---|
| `broker.leaf.name` | The name the hub knows the device by, by default the device id. It has to be unique: the hub drops the connection of a leaf node when another one connects with its name |
| `broker.leaf.imports` | The subjects received from the hub, none by default. Replies to requests are always received |
| `broker.leaf.deny_exports` | The subjects never sent to the hub, such as `c8y.>` |
| `broker.leaf.jetstream_domain` | Gives the hub's clients access to the streams of the device, as `$JS.<domain>.API` |

### Keeping devices apart {#leaf-isolation}

:::warning
Leaf nodes in the same account of the hub share one subject space: what one device publishes reaches every other device that subscribes to it.
All devices use the same topics for themselves, such as `te/device/main/#` and `c8y/#`. So with `te.>` in `broker.leaf.imports`,
a restart command of one device restarts all of them, and with `c8y.>`, a device sends the measurements of the others to the cloud as its own.
:::

For this reason the broker receives nothing from the hub by default. To send messages to devices, either:

- import subjects that name the device, for example `sudo tedge config set broker.leaf.imports 'fleet.device01.>'`, or
- give each device an account of its own on the hub, which also keeps devices from reading each other's messages.
  Only then import the thin-edge.io topics (`te.>`):

```text title="nats-server configuration of the hub"
accounts {
  DEVICE01: { users: [ { user: app01, password: "..." } ] }
  DEVICE02: { users: [ { user: app02, password: "..." } ] }
}
leafnodes {
  listen: 0.0.0.0:7422
  authorization {
    users: [
      { user: device01, password: "...", account: DEVICE01 }
      { user: device02, password: "...", account: DEVICE02 }
    ]
  }
}
```

With `broker.leaf.jetstream_domain`, any client in the account, other devices included, can read and delete the streams of the device.

With a [configuration file](configuration.md#config-file), the `leafnodes` block works as in nats-server: everything is received from the hub,
except the subjects of a remote's `deny_imports`, and the name is `server_name`.

## Connecting from other clients

| Setting | Default | `tedge nats` flag or variable |
|---|---|---|
| `broker.nats.client.host` | `mqtt.client.host` | `--server` or `NATS_URL` (the whole URL, such as `nats://127.0.0.1:4222` or `tls://...`) |
| `broker.nats.client.port` | `broker.nats.bind.port` | |
| `broker.nats.client.auth.username` | none | `--user` or `NATS_USER` |
| `broker.nats.client.auth.password_file` | none | `--password` or `NATS_PASSWORD` |
| `broker.nats.client.auth.token_file` | none | `--token` or `NATS_TOKEN` |
| `broker.nats.client.auth.ca_file` | none; setting it turns on TLS | `--ca-file` |
| `broker.nats.client.auth.cert_file`, `key_file` | none | `--cert-file`, `--key-file` |

Flags and environment variables take precedence over `tedge.toml`.

The broker reports itself as nats-server 2.11.0, so client libraries choose the API variants of that version.
JetStream key/value buckets and the object store work through the client libraries.
Only file storage and a single server are supported: see the [known limitations](limitations.md).
