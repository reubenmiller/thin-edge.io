#!/bin/sh

# Mocks a service monitored by tedge-watchdog
# Respond to health check command with a given response

set -e

SERVICE_NAME=${SERVICE_NAME:-"tedge-agent"}

HEALTH_CHECK_TOPIC="te/device/main/service/$SERVICE_NAME/cmd/health/check"
HEALTH_STATUS_TOPIC="te/device/main/service/$SERVICE_NAME/status/health"

# used to control whether this service responds to healthcheck requests or not
echo "Respond: $RESPOND"

while true; do
    # tedge mqtt connects as configured in tedge.toml (port, TLS), as the real service does
    tedge mqtt sub --count 1 "$HEALTH_CHECK_TOPIC"
    echo "got check"
    if [ "$RESPOND" != 0 ]; then
        message=$(echo '{"status":"up"}' | jq -c --argjson pid $$ --argjson time "$(date +%s)" '. + {pid: $pid, time: $time}')
        tedge mqtt pub "$HEALTH_STATUS_TOPIC" "$message"
        echo "sent response" "$message"
    fi
done
