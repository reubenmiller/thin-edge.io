#!/usr/bin/env bash
# Full-disk test for tedge-broker: whatever it acknowledged while the disk was
# full must still be there afterwards, and it must keep running and start.
#
#   sudo ./fulldisk.sh <tedge-binary> [<sync interval>] [<seconds per phase>]
#
#   sudo ./fulldisk.sh /usr/bin/tedge 1m 5
#   sudo ./fulldisk.sh /usr/bin/tedge always 5
#
# Needs Linux, root, /run on a tmpfs, and the powercut binary (go build
# ./cmd/powercut) in $POWERCUT or next to this script. The state directory is
# a 16 MiB tmpfs, which runs out of space as a disk does.
#
# Phases, each with a publisher over NATS (to a stream) and over MQTT (QoS 1,
# to an offline persistent session):
#   1. there is space
#   2. the disk is full; then the broker is killed, and started on the full disk
#   3. it is still full
#   4. there is space again, without a restart; then the broker is killed
# After each start, and at the end, every acknowledged message must be readable.
set -euo pipefail

if [ $# -lt 1 ]; then
    sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
fi
bin=$(readlink -f "$1")
sync_interval=${2:-1m}
seconds=${3:-5}
here=$(cd "$(dirname "$0")" && pwd)
powercut=${POWERCUT:-$here/powercut}
[ -x "$powercut" ] || { echo "build the checker first: go build -o $powercut ./cmd/powercut" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 2; }
[ "$(stat -f -c %T /run)" = tmpfs ] || { echo "/run is not a tmpfs" >&2; exit 2; }

work=$(mktemp -d /tmp/fulldisk.XXXXXX)
disk=$work/disk
run=$(mktemp -d /run/fulldisk.XXXXXX)
nats=nats://127.0.0.1:${NATS_PORT:-14222}
mqtt=tcp://127.0.0.1:${MQTT_PORT:-11883}
broker_pid=
failed=0

cleanup() {
    if [ -n "$broker_pid" ]; then kill -9 "$broker_pid" 2>/dev/null || true; fi
    umount "$disk" 2>/dev/null || true
    rm -rf "$run"
    echo "logs and acknowledgement records are in $work"
}
trap cleanup EXIT

mkdir -p "$disk"
mount -t tmpfs -o size=16m tmpfs "$disk"
ln -sf "$bin" "$work/tedge-broker"
printf 'user = "root"\ngroup = "root"\n' > "$work/system.toml"
cat > "$work/broker.conf" <<EOF
server_name: fulldisk
listen: ${nats#nats://}
jetstream {
  store_dir: "$disk/store"
  runtime_dir: "$run"
  sync_interval: $sync_interval
}
mqtt {
  listen: ${mqtt#tcp://}
  max_queued_messages: 1000000
  max_queued_bytes: 0
  max_total_queued_bytes: 0
}
EOF

start_broker() {
    "$work/tedge-broker" -c "$work/broker.conf" --config-dir "$work" >> "$work/broker.log" 2>&1 &
    broker_pid=$!
    for _ in $(seq 100); do
        if (exec 3<>"/dev/tcp/127.0.0.1/${MQTT_PORT:-11883}") 2>/dev/null; then return; fi
        sleep 0.1
    done
    echo "the broker did not start:" >&2
    tail -n 20 "$work/broker.log" >&2
    exit 1
}

kill_broker() {
    kill -9 "$broker_pid"
    wait "$broker_pid" 2>/dev/null || true
    broker_pid=
}

fill() { dd if=/dev/zero of="$disk/filler" bs=4k >/dev/null 2>&1 || true; }

# Publishes with numbers of its own, so that no phase repeats those of another
phase() {
    echo "== $1"
    "$powercut" write -nats "$nats" -mqtt "$mqtt" -acked "$work/acked.log" \
        -duration "${seconds}s" -from "$2" 2>&1 | sed 's/^/   /'
    kill -0 "$broker_pid" 2>/dev/null || { echo "the broker stopped" >&2; exit 1; }
    printf '   acknowledged so far: %s in the stream, %s over MQTT; %s KiB resident\n' \
        "$(grep -c '^js ' "$work/acked.log" || true)" "$(grep -c '^mqtt ' "$work/acked.log" || true)" \
        "$(awk '/VmRSS/ { print $2 }' "/proc/$broker_pid/status")"
}

check() {
    # What a check receives is no longer owed to the session: it is remembered
    "$powercut" verify -nats "$nats" -mqtt "$mqtt" -acked "$work/acked.log" -seen "$work/seen.log" 2>&1 | sed 's/^/   /' || {
        echo "   FAILED: $1" >&2
        failed=$((failed + 1))
    }
}

start_broker
"$powercut" prepare -nats "$nats" -mqtt "$mqtt"
phase "there is space" 0
fill
phase "the disk is full" 10000000
kill_broker
start_broker
check "after a crash, and a start on the full disk"
phase "the disk is still full" 20000000
rm "$disk/filler"
phase "there is space again" 30000000
check "once there is space again"
kill_broker
start_broker
check "after a second crash"
kill "$broker_pid"
wait "$broker_pid" || { echo "   FAILED: the broker did not stop cleanly" >&2; failed=$((failed + 1)); }
broker_pid=

lines=$(grep -c "ERROR\|WARN" "$work/broker.log" || true)
echo "== $lines warnings and errors logged"
grep "ERROR\|WARN" "$work/broker.log" | cut -c1-200 | head -n 12 | sed 's/^/   /' || true
[ "$lines" -le 60 ] || { echo "   FAILED: the log is flooded" >&2; failed=$((failed + 1)); }
[ "$failed" -eq 0 ] && echo "no acknowledged message lost"
