---
title: Persistence and Durability
tags: [Operate, MQTT, NATS, tedge-broker]
sidebar_position: 4
description: What tedge-broker stores on disk, when it acknowledges a message, and what survives a crash or a power cut
---

`tedge-broker` stores its state in `broker.state.path` (`/var/tedge/broker` by default),
or in the `store_dir` of the `jetstream` block of a [configuration file](configuration.md#config-file):

| Path | Content |
|---|---|
| `jetstream/` | The streams, such as `TEDGE`, and their consumers |
| `mqtt-queue/` | QoS 1 and 2 messages queued for persistent MQTT sessions |
| `mqtt-retained/` | Retained MQTT messages |
| `mqtt.dat` | The subscriptions of persistent MQTT sessions |
| `store_id` | Names this directory, for the messages held in `/run/tedge-broker` |

Messages that are not synced to disk yet are in `/run/tedge-broker`, which is in RAM; see [flash wear](#flash-wear).

Records are appended to segment files, each with a checksum. When the broker starts after a crash,
it discards a record whose write was cut short, and restores everything before it.

## When a message is acknowledged

With storage configured (always the case with `tedge.toml`), an MQTT QoS 1 or 2 publish is acknowledged
(PUBACK, or PUBREC for QoS 2) only after it is stored:

- in every stream that captures its topic, such as the `TEDGE` stream for the %%te%% topics;
- in the queue of every offline or online persistent session that subscribed to it with QoS 1 or 2;
- in the retained message log, for a retained message (setting or clearing it).

Acknowledgements are sent in the order of the publishes. A subscription of a persistent session
is stored before the SUBACK is sent. A queued message is deleted once the subscriber acknowledges it.

A NATS client that publishes to a stream gets the same guarantee from the stream's publish acknowledgement
(for example with `tedge nats pub --ack`).

## Crashes and power cuts

"Stored" depends on `sync_interval`:

| `sync_interval` | Before acknowledging, the message is | Survives a crash of the broker | Survives a power cut |
|---|---|---|---|
| a duration, `1m` by default | written to a file in RAM, or given to the operating system; synced to disk within the interval | yes | everything except the messages acknowledged since the last sync |
| `always` | synced to disk | yes | yes |

With `tedge.toml`, set it with `broker.state.sync_interval` (`1m` by default), then restart the broker:

```sh
sudo tedge config set broker.state.sync_interval always
```

With a [configuration file](configuration.md#config-file), set `sync_interval` in its `jetstream` block.
With `always`, publishes that arrive together share one sync, so the cost per message stays small under load,
but each acknowledgement waits for the disk.

A crash of the broker (or of `tedge run all`) loses no acknowledged message, because what is not on the disk yet stays in `/run/tedge-broker` for the next start.
Stopping the broker, or shutting down the device, writes everything to the disk.
A power cut, a kernel crash or a reset of the device can lose what was not yet synced to disk.

The QoS 0 messages queued for a session are not stored, nor are QoS 0 deliveries in progress.
Without a `jetstream` block in a configuration file, nothing is stored: sessions and retained messages are kept in memory only.

### Consumers

The position of a durable consumer, and the acknowledgements it got, are saved each time the streams are synced to the disk,
but at most every 10 seconds, and only if something changed. This also applies with `sync_interval always`.
An acknowledgement that the client asks the broker to confirm (a "double ack") is saved before it is confirmed.

After a crash or a power cut, a consumer delivers the messages again that were acknowledged since its position was last saved.
Messages that wait for an acknowledgement keep the rest of their ack wait over a restart.

Ephemeral consumers are only saved when the broker is stopped, to spare the flash: they continue after a restart,
unless they were created with `mem_storage`. After a crash or a power cut they are gone, and the client has to create them again.

### When the disk is full or fails

A message that can not be stored is refused: a NATS client gets the error 503 (code 10077), and an MQTT 5 client a reason code.
The broker logs the error when it starts, repeats it every 5 minutes while it lasts, and logs when it works again.

A stream that can not be opened when the broker starts is left as it is on the disk, and the reason is logged.
No other stream can be created with its name until the problem is solved, or its directory is moved away and the broker restarted.

If the storage engine itself fails, the broker stops with an error, so that the service manager starts it again.
With `tedge run all`, this restarts the agent and the mappers too.

## Flash wear {#flash-wear}

Flash storage wears out with each write, so the broker writes to the disk only what has to be there:

- A queued or retained message is first kept in `/run/tedge-broker`, which is in RAM (tmpfs).
  It is written to the disk only if it is still needed after half of `broker.state.sync_interval`.
  Most messages are delivered long before that, and never reach the disk.
- A retained message that is published again unchanged is not written again.
- An idle broker writes nothing.

Three settings make the broker write more:

- **`broker.state.sync_interval always`** writes and syncs every message before acknowledging it.
- **A shorter `broker.state.sync_interval`** writes more of the messages that are soon delivered.
- **`broker.stream.enable true`** writes every message on the %%te%% topics, once, to the `TEDGE` stream.
  Any other stream does the same for its subjects.

If `run.path` (`/run`) is not a tmpfs, the broker logs that at start and writes every queued message to the disk,
still synced only once per interval.

## The TEDGE stream

The `TEDGE` stream keeps a history of the messages for [`tedge nats replay`](nats.md#replay).
It is off by default, as it writes every message to the disk. To enable it, then restart the broker:

```sh
sudo tedge config set broker.stream.enable true
```

When `tedge-broker` is configured by `tedge.toml`, it then creates or updates a stream named `TEDGE` each time it starts:

| | |
|---|---|
| Subjects | `te.>`, every message on the %%te%% topics (`mqtt.topic_root`) |
| Storage | file, in `broker.state.path` |
| Limits | `broker.stream.max_age` (`7d`) and `broker.stream.max_bytes` (64 MiB); the oldest messages are dropped first |

Every message is stored, whatever its QoS, including those published by NATS clients.
Read it back with [`tedge nats replay`](nats.md#replay).
As the stream captures every %%te%% topic, QoS 1 and 2 publishes on them are acknowledged only once stored in it.

Each start resets the limits to the `tedge.toml` settings, so change them with `tedge config set`, not with `tedge nats stream edit`.
When `broker.stream.enable` is set back to `false`, the `TEDGE` stream is then no longer updated, but it is not deleted (use `tedge nats stream rm TEDGE` for that).
No other stream can store subjects that the `TEDGE` stream stores.
