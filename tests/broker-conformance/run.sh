#!/bin/sh
# Run the conformance suite against one broker, keep the `go test -json`
# output and print a summary per tier.
#
#   ./run.sh <kind> <broker-binary> [<output-dir>]
#
#   ./run.sh nats ~/bin/nats-server
#   ./run.sh mosquitto "$(command -v mosquitto)"
#   ./run.sh tedge-broker ../../target/debug/tedge-broker
#
# Writes <output-dir>/<kind>.json (default output dir: ./results) and
# <output-dir>/<kind>.md, and exits non-zero if a test failed. BROKER_TIERS,
# BROKER_STRICT and GO_TEST_FLAGS (e.g. "-run MQTT -v") are passed through.
set -eu

if [ $# -lt 2 ]; then
    sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
fi
kind=$1
bin=$2
out=${3:-results}

case "$bin" in
    /*) ;;
    *) bin="$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")" ;;
esac
if [ ! -x "$bin" ]; then
    echo "broker binary not found or not executable: $bin" >&2
    exit 2
fi

cd "$(dirname "$0")"
mkdir -p "$out"
json="$out/$kind.json"

status=0
# shellcheck disable=SC2086 # GO_TEST_FLAGS is a list of flags
BROKER_KIND=$kind BROKER_BIN=$bin go test -count=1 -json -timeout "${GO_TEST_TIMEOUT:-15m}" ${GO_TEST_FLAGS:-} . > "$json" || status=$?

summary=0
go run ./cmd/summary -title "$kind" "$json" > "$out/$kind.md" || summary=$?
cat "$out/$kind.md"
if [ "$status" -ne 0 ] || [ "$summary" -ne 0 ]; then
    echo "conformance against $kind failed; broker logs are kept in the directory printed in $json" >&2
    exit 1
fi
