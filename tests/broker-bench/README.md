# Broker benchmark

Measures the footprint and speed of tedge-broker (crate
`crates/core/tedge_broker`) next to nats-server and mosquitto, with the
official client libraries, and writes a Markdown table. Every broker gets
the same nats-server style configuration file as in the conformance suite
(`tests/broker-conformance`) and runs on free ports on 127.0.0.1 in a
temporary directory, so a broker already running on the machine is not
touched.

## Running it

On the machine itself (macOS gives RSS only; Linux also anonymous memory
and threads):

```sh
cargo build --release -p tedge
cd tests/broker-bench
TEDGE=../../target/release/tedge \
NATS_SERVER=/path/to/nats-server \
MOSQUITTO=$(command -v mosquitto) \
./run.sh                       # writes results/results.md and results.json
./run.sh results -- -runs 5 -only idle,conns   # brokerbench flags after --
```

On Linux with musl, as on a device, in a container (`containers/broker-bench`):

```sh
tests/broker-bench/docker.sh                                 # this machine's architecture
CPUS=2 MEMORY=512m tests/broker-bench/docker.sh              # limit the container like a small device
PLATFORMS="linux/arm64 linux/amd64" tests/broker-bench/docker.sh
```

`docker.sh` cross-compiles `tedge` with `cargo zigbuild --release` (the
packaged release profile) for each platform, builds nats-server from its
tagged Go module and installs Alpine's mosquitto, then writes
`results/<arch>/results.md`. A foreign platform runs under QEMU: its memory
figures hold, its throughput figures do not.

Throughput depends on the client as much as on the broker: the load runs
in one Go process on the same machine. Compare brokers within one table, not
across machines, and run on an otherwise idle machine; `-runs` (default 3)
reports the median.

## What is measured

| Row | How |
|---|---|
| Idle RSS, idle anonymous memory, threads | 3 s after start, no clients. Anonymous memory (Linux `RssAnon`) leaves out the pages of the binary and shared libraries. |
| Memory per NATS / MQTT client | 500 clients with 5 wildcard subscriptions each; growth of anonymous memory divided by 500 |
| NATS publish, no subscriber | 1,000,000 128-byte messages from one connection; until a PING after the last is answered |
| NATS 1 publisher, 1 subscriber / 4 subscribers | messages received per second, all subscribers together |
| NATS request/reply | sequential round trips through a responder |
| JetStream async publish | 100,000 messages to a file stream, at most 1,024 unacknowledged |
| JetStream replay | the same 100,000 read back with an ordered consumer, 1,000 per fetch |
| MQTT QoS 0 / QoS 1 | 200,000 / 50,000 messages, one publisher, one subscriber, clean sessions |
| MQTT QoS 1, stored in a stream | as QoS 1, with a stream capturing the topic, so each PUBACK waits for the store |
| MQTT messages dropped | messages a broker dropped for the subscriber (mosquitto's `max_queued_messages`) |
| Peak RSS | sampled every 50 ms during the throughput runs |
| `tedge-run-all` column | `tedge run all` with `broker.enable`: the broker in one process with the agent (no cloud configured), idle |

| MQTT QoS 0 / QoS 1, raw client | 1,000,000 messages with a minimal MQTT client (`mqttraw`), from 1 and from 10 publishers. The Paho client is the limit in the rows above; here it is the broker |
| ..., persistent session / stored in a stream | as QoS 1 with 10 publishers, for a subscriber with a persistent session, and with a stream capturing the topic |

JetStream stores use each broker's default sync interval (tedge-broker `1m`,
nats-server `2m`); MQTT on nats-server needs JetStream, so it is on for both.

## Flash wear

`flashwear.sh` runs a broker with its state on a file system of its own, under
the steady load of a gateway (`cmd/flashwear`: devices publishing QoS 1 to a
mapper and a bridge with persistent sessions), and reads what reached the block
device from `/sys/block`. It needs root, as it mounts a loop device:

```sh
go build -o flashwear ./cmd/flashwear
sudo ./flashwear.sh tedge-broker /path/to/tedge 2m
sudo ./flashwear.sh mosquitto /usr/sbin/mosquitto 2m
```

With `MAX_KIB_PER_MIN` set, it fails if the broker writes more than that.

## Little memory

`smallmem.sh` runs the broker with a limit on its memory, as a small device has,
while clients publish far more for sessions that are offline than it can queue
(`cmd/smallmem`). It must drop what does not fit, answer within seconds all the
time, and lose nothing for a client that is connected. It needs root and systemd:

```sh
go build -o smallmem ./cmd/smallmem
sudo ./smallmem.sh /path/to/tedge 24M
```

`vdevice.sh` does the same on a virtual device: an emulated board with one
Cortex-A7 core, 33 MiB of memory for Linux and a disk as slow as an SD card. The
kernel, the program and the broker's files share that memory, as on a real one.
It needs QEMU, but no root, and runs on macOS, too:

```sh
./vdevice.sh /path/to/tedge-for-armv7
# A board of which Linux gets 21 MiB
MEMORY=42 ./vdevice.sh /path/to/tedge-for-armv7
# Without limits: the kernel ends the broker, as it runs out of memory
./vdevice.sh /path/to/tedge-for-armv7 "max_queued_bytes: 0" "max_total_queued_bytes: 0"
```

It shows what fits into the memory, not how fast a real device is.

`smallmem -mqtt <address>` puts the same load on a broker on a real device.

## Power cuts

`powercut.sh` and `cmd/powercut` check that every acknowledged message
survives a power cut; see [POWER-CUT.md](POWER-CUT.md).

`fulldisk.sh` fills the disk under load, kills the broker, starts it on the
full disk and frees the space again. The broker must keep running, and every
message it acknowledged on the way must be there at the end.
