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
| `store_id` | Names this directory, for the messages held in RAM |
| `format` | The version of the file format, see [after a downgrade](#downgrade) |
| `lock` | Locked while a broker uses the directory: a second one refuses to start |

Only the user of the broker can read the messages.

Messages that are not synced to disk yet are in `/run/tedge-broker`, or `/run/tedge-run-broker` for the broker inside `tedge run all`,
which is in RAM; see [flash wear](#flash-wear).

Records are appended to segment files, each with a checksum. When the broker starts after a crash,
it discards a record whose write was cut short, and restores everything before it.
Files in which most messages are deleted are removed or rewritten, so the disk space used stays in proportion to what is stored.

## When a message is acknowledged

With storage configured (always the case with `tedge.toml`), an MQTT QoS 1 or 2 publish is acknowledged
(PUBACK, or PUBREC for QoS 2) only after it is stored:

- in every stream that captures its topic, such as the `TEDGE` stream for the %%te%% topics;
- in the queue of every offline or online persistent session that subscribed to it with QoS 1 or 2;
- in the retained message log, for a retained message (setting or clearing it).

Acknowledgements are sent in the order of the publishes. A subscription of a persistent session
is stored before the SUBACK is sent. A queued message is deleted once the subscriber acknowledges it.

If JetStream is so far behind that it has no room for a message, the message is not acknowledged as stored:
an MQTT 5 client gets a PUBACK (or PUBREC) with the reason code 0x97 (quota exceeded),
and an MQTT 3.1.1 client, which cannot be told, is disconnected and sends the message again when it reconnects.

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

A crash of the broker (or of `tedge run all`) loses no acknowledged message, because what is not on the disk yet stays in RAM, in `/run`, for the next start.
Stopping the broker, or shutting down the device, writes everything to the disk, unless the [disk is full](#full-disk).
A power cut, a kernel crash or a reset of the device can lose what was not yet synced to disk.

QoS 0 messages are neither stored nor kept for a client that is offline.
Which QoS 2 messages a client has already received is saved when the broker stops, but not while it runs, to spare the flash:
after a crash or a power cut, a QoS 2 message that was being delivered, or was delivered just before, can arrive twice.
Without a `jetstream` block in a configuration file, nothing is stored: sessions and retained messages are kept in memory only.

## Consumers of streams

The position of a durable consumer, and the acknowledgements it got, are saved each time the streams are synced to the disk,
but at most every 10 seconds, and only if something changed. This also applies with `sync_interval always`.
An acknowledgement that the client asks the broker to confirm (a "double ack") is saved before it is confirmed.

After a crash or a power cut, a consumer delivers the messages again that were acknowledged since its position was last saved.
Messages that wait for an acknowledgement keep the rest of their ack wait over a restart.

Ephemeral consumers are only saved when the broker is stopped, to spare the flash: they continue after a restart,
unless they were created with `mem_storage`. After a crash or a power cut they are gone, and the client has to create them again.

## Full disk and disk errors {#full-disk}

When the disk is full, or fails, the broker keeps running. It logs an error when it starts, repeats it every 5 minutes for streams, and says when it is over.
What is on the disk stays intact. Until writing works again:

| | Default (`sync_interval` is a duration) | `sync_interval` is `always` |
|---|---|---|
| MQTT QoS 1 and 2 publishes | acknowledged, and kept in `/run/tedge-broker` or in memory | not acknowledged |
| MQTT publishes to a topic of a stream | acknowledged; an MQTT 5 client gets a reason code | not acknowledged |
| NATS publishes to a stream | answered with the error 503 (code 10077) | the same |

An MQTT client whose message is not acknowledged is disconnected, and sends it again when it reconnects.

With the default, messages are still delivered as usual, but those queued in the meantime would be lost in a power cut.
This is what mosquitto does as well. The broker writes them to the disk by itself once there is space.

Free some space before you restart the device: messages that are only in RAM are lost then.
They survive stopping and starting the broker, which logs an error when it could not write them to the disk.

If a file is damaged, only the messages in the damaged part are lost, and the broker logs an error that names the file.
If a file cannot be read at all, for example because a block of the flash is bad, its messages are lost (up to 1 MiB of them).
The broker renames it, to a name that ends in `.damaged`, and does not use it again. Delete it once you do not need it.
A stream that can not be opened when the broker starts is left as it is on the disk, and the reason is logged.
No other stream can be created with its name until the problem is solved, or its directory is moved away and the broker restarted.

If the storage engine itself fails, the broker stops with an error, so that the service manager starts it again.
With `tedge run all`, this restarts the agent and the mappers too.

## After a downgrade {#downgrade}

An earlier version of the broker may not be able to read the files of a later one.
If so, it logs an error, moves them into a directory such as `/var/tedge/broker/format-2`, and starts without them:
queued and retained messages, sessions and streams are then missing, but the device stays connected.
To use them again, install the later version, stop the broker, and move them back.

## Flash wear {#flash-wear}

Flash storage wears out with each write, so the broker writes to the disk only what has to be there:

- A queued or retained message is first kept in `/run`, which is in RAM (tmpfs).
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

The age of a message is the time since it was stored, by the clock of the device.
On a device without a real-time clock, messages stored before the clock is set get the time of the last message before them.
If the stream is empty, they get a time in 1970, so they are deleted once the clock is set.
A message stored while the clock was ahead stays, with those after it, until it has reached its age or the size limit is reached.

Every message is stored, whatever its QoS, including those published by NATS clients.
Read it back with [`tedge nats replay`](nats.md#replay).
As the stream captures every %%te%% topic, QoS 1 and 2 publishes on them are acknowledged only once stored in it.

Each start resets the limits to the `tedge.toml` settings, so change them with `tedge config set`, not with `tedge nats stream edit`.
When `broker.stream.enable` is set back to `false`, the `TEDGE` stream is then no longer updated, but it is not deleted (use `tedge nats stream rm TEDGE` for that).
No other stream can store subjects that the `TEDGE` stream stores.
