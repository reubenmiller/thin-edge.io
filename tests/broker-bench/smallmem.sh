#!/usr/bin/env bash
# tedge-broker with little memory, under more load than it can queue
# (cmd/smallmem): it must drop what does not fit and stay responsive.
#
#   sudo ./smallmem.sh <tedge-binary> <memory> [<line for the mqtt block>...]
#
#   sudo ./smallmem.sh /usr/bin/tedge 24M
#   # A device of which Linux gets 33 MiB and the broker about 12
#   sudo ./smallmem.sh /usr/bin/tedge 12M "max_queued_bytes: 540672" "max_total_queued_bytes: 1081344"
#   # How it was without limits that fit: this one is to fail
#   sudo ./smallmem.sh /usr/bin/tedge 12M "max_queued_bytes: 0" "max_total_queued_bytes: 0"
#
# Needs Linux with cgroup v2, systemd, root, /run on a tmpfs, and the smallmem
# binary (go build ./cmd/smallmem) in $SMALLMEM or next to this script.
#
# The broker runs in a control group without swap. Its limit covers the
# broker's memory, the pages of its program and its files in /run, as the RAM of
# a device does. Without limits of its own, the broker goes by that of the group.
set -euo pipefail

if [ $# -lt 2 ]; then
    sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
fi
bin=$(readlink -f "$1")
memory=$2
shift 2
here=$(cd "$(dirname "$0")" && pwd)
smallmem=${SMALLMEM:-$here/smallmem}
[ -x "$smallmem" ] || { echo "build the load first: go build -o $smallmem ./cmd/smallmem" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 2; }
[ "$(stat -f -c %T /run)" = tmpfs ] || { echo "/run is not a tmpfs" >&2; exit 2; }

work=$(mktemp -d /tmp/smallmem.XXXXXX)
run=$(mktemp -d /run/smallmem.XXXXXX)
unit=smallmem-${run##*.}
port=${MQTT_PORT:-11883}

cleanup() {
    systemctl stop "$unit.service" 2>/dev/null || true
    rm -rf "$run"
}
trap cleanup EXIT

# A copy, whose pages count for the group that reads them first
cp "$bin" "$work/tedge-broker"
printf 'user = "root"\ngroup = "root"\n' > "$work/system.toml"
{
    echo "server_name: smallmem"
    echo "listen: 127.0.0.1:${NATS_PORT:-14222}"
    echo "jetstream { store_dir: \"$work/store\", runtime_dir: \"$run\" }"
    echo "mqtt {"
    echo "  listen: 127.0.0.1:$port"
    for line in "$@"; do echo "  $line"; done
    echo "}"
} > "$work/broker.conf"
sync
echo 3 > /proc/sys/vm/drop_caches

systemd-run --quiet --unit="$unit" --property=MemoryMax="$memory" --property=MemorySwapMax=0 \
    --property=StandardOutput="append:$work/broker.log" --property=StandardError="append:$work/broker.log" \
    "$work/tedge-broker" -c "$work/broker.conf" --config-dir "$work"
for _ in $(seq 100); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then break; fi
    sleep 0.1
done
group=/sys/fs/cgroup$(systemctl show --property=ControlGroup --value "$unit.service")

status=0
"$smallmem" -mqtt "127.0.0.1:$port" -duration "${DURATION:-30s}" || status=$?
grep -m 1 "Limits of the MQTT queues" "$work/broker.log" || true
if [ -r "$group/memory.events" ]; then
    awk '$1 == "anon" || $1 == "shmem" || $1 == "file" { printf "%s %.1f MiB, ", $1, $2 / 1048576 } END { print "at the end" }' "$group/memory.stat"
    echo "waited for memory: $(grep '^full' "$group/memory.pressure" 2>/dev/null || echo unknown)"
    killed=$(awk '$1 == "oom_kill" { print $2 }' "$group/memory.events")
    [ "$killed" = 0 ] || { echo "the kernel killed the broker"; status=1; }
else
    echo "the broker is gone: $(systemctl show --property=Result --value "$unit.service")"
    status=1
fi
[ "$status" = 0 ] && echo "PASS with $memory" || echo "FAIL with $memory; the broker's log is in $work"
exit "$status"
