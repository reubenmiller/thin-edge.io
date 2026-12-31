#!/usr/bin/env bash
# Power-cut test for a broker's durability: everything the broker
# acknowledged must still be there after the power is cut. See POWER-CUT.md.
#
#   sudo ./powercut.sh <kind> <broker-binary> [<cycles>] [<seconds per cycle>]
#
#   sudo ./powercut.sh tedge-broker /usr/bin/tedge 20 15
#   sudo ./powercut.sh nats /usr/local/bin/nats-server 20 15
#
# SYNC_INTERVAL (default always) sets the JetStream sync interval; set it to
# e.g. 1s for a control run, which should lose messages.
#
# Needs Linux, root, device-mapper (dmsetup, the dm-flakey target),
# losetup, mkfs.ext4 and a powercut binary (go build ./cmd/powercut) in
# $POWERCUT or next to this script. Run it in a throw-away VM: it creates
# loop devices and device-mapper targets, and cleans them up on exit.
#
# Each cycle cuts the power after a random time: the dm-flakey target
# switches to drop_writes, so nothing written after that instant reaches the
# disk, and the broker is killed. What the page cache held but had not
# synced is lost, as in a real power cut. The file system is then mounted
# again from what the disk holds, the broker restarted on it, and every
# message it acknowledged before the cut must be readable.
set -euo pipefail

if [ $# -lt 2 ]; then
    sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
fi
kind=$1
bin=$(readlink -f "$2")
cycles=${3:-10}
seconds=${4:-15}
here=$(cd "$(dirname "$0")" && pwd)
powercut=${POWERCUT:-$here/powercut}
[ -x "$powercut" ] || { echo "build the checker first: go build -o $powercut ./cmd/powercut" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 2; }
modprobe dm-flakey 2>/dev/null || true

work=$(mktemp -d /tmp/powercut.XXXXXX)
mnt=$work/mnt
dm=powercut$$
nats_port=${NATS_PORT:-14222}
# The JetStream sync interval. Anything but "always" is a control run, which
# is expected to lose acknowledged messages (see POWER-CUT.md)
sync_interval=${SYNC_INTERVAL:-always}
mqtt_port=${MQTT_PORT:-11883}
mkdir -p "$mnt"
truncate -s 1G "$work/disk.img"
loop=$(losetup --find --show "$work/disk.img")
sectors=$(blockdev --getsz "$loop")
broker_pid=

cleanup() {
    if [ -n "$broker_pid" ]; then kill -9 "$broker_pid" 2>/dev/null || true; fi
    umount "$mnt" 2>/dev/null || true
    dmsetup remove "$dm" 2>/dev/null || true
    losetup -d "$loop" 2>/dev/null || true
    echo "logs and acknowledgement records are in $work"
}
trap cleanup EXIT

# A table that passes every write through, and one that drops them all
table_up="0 $sectors flakey $loop 0 86400 0"
table_cut="0 $sectors flakey $loop 0 0 86400 1 drop_writes"

dmsetup create "$dm" --table "$table_up"
mkfs.ext4 -q "/dev/mapper/$dm"

start_broker() {
    store=$mnt/store
    mkdir -p "$store"
    case "$kind" in
        tedge-broker|nats)
            # Every acknowledgement waits for fsync: the setting a device
            # that must survive power cuts runs with
            cat > "$work/broker.conf" <<EOF
server_name: powercut
listen: 127.0.0.1:$nats_port
jetstream {
  store_dir: "$store"
  sync_interval: $sync_interval
}
mqtt {
  listen: 127.0.0.1:$mqtt_port
}
EOF
            if [ "$kind" = tedge-broker ]; then
                ln -sf "$bin" "$work/tedge-broker"
                # Started as root (for device-mapper), tedge-broker switches to the
                # user of system.toml; root keeps root, as this test is about storage
                printf 'user = "root"\ngroup = "root"\n' > "$work/system.toml"
                # Keep every message of a cycle (10,000 by default, which a fast
                # cycle can pass): the test is about storage, not the queue limits
                sed -i 's/^  listen: 127.0.0.1:'"$mqtt_port"'$/&\n  max_queued_messages: 1000000\n  max_queued_bytes: 0\n  max_total_queued_bytes: 0/' "$work/broker.conf"
                "$work/tedge-broker" -c "$work/broker.conf" --config-dir "$work" >> "$work/broker.log" 2>&1 &
            else
                "$bin" -c "$work/broker.conf" >> "$work/broker.log" 2>&1 &
            fi
            nats_url=nats://127.0.0.1:$nats_port
            ;;
        mosquitto)
            # mosquitto saves its state only every autosave_interval and at
            # exit, so acknowledged messages are expected to be lost
            printf 'listener %s 127.0.0.1\nallow_anonymous true\npersistence true\npersistence_location %s/\nautosave_interval 1\n' \
                "$mqtt_port" "$store" > "$work/mosquitto.conf"
            "$bin" -c "$work/mosquitto.conf" >> "$work/broker.log" 2>&1 &
            nats_url=
            ;;
        *) echo "unknown kind $kind" >&2; exit 2 ;;
    esac
    broker_pid=$!
    i=0
    until (exec 3<>"/dev/tcp/127.0.0.1/$mqtt_port") 2>/dev/null; do
        i=$((i + 1))
        [ $i -lt 100 ] || { echo "broker did not start; see $work/broker.log" >&2; exit 1; }
        sleep 0.1
    done
}

mount "/dev/mapper/$dm" "$mnt"
start_broker
"$powercut" prepare -nats "$nats_url" -mqtt "tcp://127.0.0.1:$mqtt_port"
failed=0
cycle=1
while [ $cycle -le "$cycles" ]; do
    acked=$work/acked-$cycle.log
    "$powercut" write -nats "$nats_url" -mqtt "tcp://127.0.0.1:$mqtt_port" -acked "$acked" \
        -duration "$((seconds + 5))s" &
    writer=$!
    # Cut the power at a random moment of the cycle
    sleep "$(awk -v s="$seconds" 'BEGIN { srand(); printf "%.2f", 1 + rand() * (s - 1) }')"
    # The broker dies with the power: killed while the device is suspended, it
    # cannot run on after the cut, when dm-flakey drops writes but reports them
    # done (fsync succeeds), and acknowledge messages that never reached the disk.
    # Its writes queued by the suspension are dropped on resume; SIGKILL is taken
    # on the way back from the system call, before anything reaches user space.
    dmsetup suspend --noflush --nolockfs "$dm"
    kill -9 "$broker_pid"
    dmsetup load "$dm" --table "$table_cut"
    dmsetup resume "$dm"
    wait "$broker_pid" 2>/dev/null || true
    broker_pid=
    kill "$writer" 2>/dev/null || true
    wait "$writer" 2>/dev/null || true
    # Drop the page cache: the file system now holds only what reached the disk
    umount "$mnt"
    blockdev --flushbufs "/dev/mapper/$dm" 2>/dev/null || true
    echo 3 > /proc/sys/vm/drop_caches
    dmsetup suspend --noflush --nolockfs "$dm"
    dmsetup load "$dm" --table "$table_up"
    dmsetup resume "$dm"
    mount "/dev/mapper/$dm" "$mnt"

    start_broker
    if "$powercut" verify -nats "$nats_url" -mqtt "tcp://127.0.0.1:$mqtt_port" -acked "$acked"; then
        echo "cycle $cycle: no acknowledged message lost"
    else
        echo "cycle $cycle: FAILED" >&2
        failed=$((failed + 1))
    fi
    # The next cycle starts from the recovered store, with a fresh stream and session
    "$powercut" prepare -nats "$nats_url" -mqtt "tcp://127.0.0.1:$mqtt_port"
    cycle=$((cycle + 1))
done
kill "$broker_pid" 2>/dev/null || true
wait "$broker_pid" 2>/dev/null || true
broker_pid=
echo "$failed of $cycles cycles lost acknowledged messages"
[ "$failed" -eq 0 ]
