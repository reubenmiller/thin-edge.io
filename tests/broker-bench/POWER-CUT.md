# Power-cut test

tedge-broker acknowledges a JetStream publish, an MQTT QoS 1 PUBACK or an MQTT
QoS 2 PUBREC only after the message is stored. With `sync_interval: always`,
"stored" means synced to disk, so an acknowledged message must survive a
power cut. A crash of the broker process (`kill -9`) is covered by the
conformance suite (tiers `js-restart` and `mqtt-restart`). A power cut also
loses the page cache and whatever the disk had not yet been told to flush, so
it cannot be simulated by killing the process. This procedure simulates it
with device-mapper on Linux, and describes how to repeat it on a real device.

## What is checked

`cmd/powercut` publishes, until it is stopped:

- JetStream publishes to a file stream `PC` (subject `pc.js`), each after the
  previous one's publish ack;
- MQTT QoS 1 publishes on `pc/q`, which a persistent session (`powercut-sub`,
  clean session off, subscribed at QoS 1, offline) is owed.

Each message is appended to an acknowledgement log, and the log fsynced,
only once the broker acknowledged it. The log lives on a disk that is not cut.
After the cut and a restart, `powercut verify` reads the whole stream and
resumes the MQTT session, and fails if any message in the log is missing.
Messages that were stored but not acknowledged may or may not be there; both
are correct.

## In a Linux VM with dm-flakey

`powercut.sh` does everything below in a loop. It needs root, `dmsetup` with
the `dm-flakey` target (`modprobe dm-flakey`; part of most distribution
kernels), `losetup` and `mkfs.ext4`. Use a throw-away VM, for example
`multipass launch 24.04` or a cloud instance; containers cannot create
device-mapper targets.

```sh
# on the VM, from a checkout of thin-edge.io
cd tests/broker-bench
go build -o powercut ./cmd/powercut
# tedge built for the VM (cargo zigbuild --release --target x86_64-unknown-linux-musl -p tedge)
sudo ./powercut.sh tedge-broker /path/to/tedge 20 15    # 20 cuts, up to 15 s apart
# the reference, same procedure
sudo ./powercut.sh nats /path/to/nats-server 20 15
```

Each cycle:

1. A 1 GiB loop device sits under a `flakey` device-mapper target that passes
   all I/O through. The store directory is on ext4 on that target.
2. The broker runs with `jetstream { sync_interval: always }`, and
   `powercut write` publishes.
3. After a random time the device is suspended, the broker is killed, and
   the target is switched to `drop_writes`: from that instant no write
   reaches the disk, as when the power fails. The broker must die before the
   device resumes: `drop_writes` reports dropped writes (and fsync) as done,
   so a broker still running would acknowledge messages that never reached
   the disk, which a real power cut cannot do. The writer is then stopped.
4. The file system is unmounted (its last writes are dropped too), the
   block device's cache is flushed and the page cache dropped, so nothing
   survives that was not on the disk at the cut. The target is switched back,
   ext4 replays its journal on mount, the broker starts on the recovered
   store and `powercut verify` checks every acknowledged message.

`SYNC_INTERVAL=1s` runs the same cycles with another sync interval. That is
the control: it shows the procedure does detect lost messages.

The script prints one line per cycle and exits non-zero if any cycle lost an
acknowledged message; the broker log and the acknowledgement logs stay in the
directory it prints.

Expected results:

| Broker | Settings | Expected |
|---|---|---|
| tedge-broker | `sync_interval: always` | no loss |
| nats-server | `sync_interval: always` | no loss |
| tedge-broker or nats-server | default (tedge-broker `1m`, nats-server `2m`) | loss of up to the last interval: acknowledged means written to the OS, not to the disk |
| mosquitto | any | loss: it saves its state only every `autosave_interval` and at exit |

### Finer-grained: dm-log-writes

dm-flakey cuts at one instant per cycle. `dm-log-writes` records every write
and flush to a second device, and `replay-log` (from
<https://github.com/josefbacik/log-writes>, also used by xfstests) can then
rebuild the disk as it was at every flush or FUA, so every possible cut
point of one run is checked. To use it, put the store on a `log-writes`
target (`dmsetup create lw --table "0 $sectors log-writes $data_dev $log_dev"`),
run `powercut write` with marks (`dmsetup message lw 0 mark <n>`) between
phases, then for each entry: `replay-log --log $log_dev --replay $scratch_dev
--limit <entry>`, mount the scratch device, start the broker on it and run
`powercut verify` with the acknowledgement log cut to the messages acked
before that entry's mark.

## On a real device

device-mapper only models a disk that honours flushes. SD cards and cheap
eMMC may acknowledge a flush before the data is safe, and then no software
setting helps. To test the whole device:

1. Put the store on the device's own storage (`broker.state.path`, or
   `store_dir` in the configuration file) with `sync_interval: always`.
2. Run the checker from another machine, so the acknowledgement log is
   written on a disk that keeps power:
   `powercut prepare` once, then `powercut write -nats nats://<device>:4222
   -mqtt tcp://<device>:1883 -acked acked.log -duration 10m`. Expose the
   NATS port to the network for the test only (`broker.nats.bind.address`).
3. Cut the power with a switchable socket or relay at a random time while it
   writes; repeat after each boot.
4. After each boot, run `powercut verify` with the same options and log.

Run at least 50 cuts per storage type; a failure on real hardware with
`sync_interval: always` points at the storage, which the same run against
nats-server confirms.
