#!/bin/sh
# Measures what a broker writes to the disk under the load of a gateway.
#
# usage: flashwear.sh tedge-broker|mosquitto <binary> [duration] [tedge.toml lines]
#
# The broker's state is on an ext4 file system of its own, on a loop device, so
# that nothing else writes to it. RATE is the messages per second of each of 10
# devices (default 1). Exits with an error above MAX_KIB_PER_MIN, if set.
# Needs root, and ./flashwear (go build -o flashwear ./cmd/flashwear).
set -eu

kind=$1
bin=$(realpath "$2")
duration=${3:-2m}
extra=${4:-}
rate=${RATE:-1}
port=${PORT:-21883}
here=$(cd "$(dirname "$0")" && pwd)

work=$(mktemp -d)
loop=
pid=
cleanup() {
    [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
    [ -z "$pid" ] || wait "$pid" 2>/dev/null || true
    umount "$work/run" 2>/dev/null || true
    umount "$work/state" 2>/dev/null || true
    [ -z "$loop" ] || losetup -d "$loop" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT INT TERM

mkdir "$work/state" "$work/run" "$work/config"
truncate -s 300M "$work/img"
mkfs.ext4 -q -E lazy_itable_init=0,lazy_journal_init=0 "$work/img"
loop=$(losetup -f --show "$work/img")
mount "$loop" "$work/state"
mount -t tmpfs tmpfs "$work/run"

case "$kind" in
mosquitto)
    # It drops root for its own user
    chmod 755 "$work"
    chmod 777 "$work/state"
    printf 'listener %s 127.0.0.1\nallow_anonymous true\npersistence true\npersistence_location %s/\n' \
        "$port" "$work/state" > "$work/config/mosquitto.conf"
    "$bin" -c "$work/config/mosquitto.conf" > "$work/log" 2>&1 &
    ;;
tedge-broker)
    ln -s "$bin" "$work/tedge-broker"
    printf 'user = "root"\ngroup = "root"\n' > "$work/config/system.toml"
    cat > "$work/config/tedge.toml" <<EOF
mqtt.bind.port = $port
broker.nats.bind.port = $((port + 1000))
broker.state.path = "$work/state/broker"
run.path = "$work/run"
$extra
EOF
    "$work/tedge-broker" --config-dir "$work/config" > "$work/log" 2>&1 &
    ;;
*)
    echo "unknown broker: $kind" >&2
    exit 2
    ;;
esac
pid=$!
sleep 4

"$here/flashwear" -mqtt "127.0.0.1:$port" -device "${loop#/dev/}" -rate "$rate" \
    -duration "$duration" -label "$kind" > "$work/result" || {
    cat "$work/log" >&2
    exit 1
}
echo "| run | sent | received | writes/min | flushes/min | KiB/min | GiB/day |"
echo "|---|---|---|---|---|---|---|"
cat "$work/result"

if [ -n "${MAX_KIB_PER_MIN:-}" ]; then
    awk -F'|' -v max="$MAX_KIB_PER_MIN" '
        NF > 7 { seen = 1; if ($7 + 0 > max || $4 + 0 < $3 + 0) bad = 1 }
        END { exit !seen || bad }' "$work/result" || {
        echo "wrote more than $MAX_KIB_PER_MIN KiB/min, or lost messages" >&2
        exit 1
    }
fi
