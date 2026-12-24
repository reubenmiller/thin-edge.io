#!/bin/sh
set -e

# Collect what helps to debug tedge-broker, the MQTT and NATS broker built into tedge
# that replaces mosquitto: which broker is active, its logs, its settings (secrets redacted),
# the size of its state (never the data itself), and its health and streams when it runs.
#
# Nothing is changed on the device. The plugin succeeds whether tedge-broker is used or not,
# so that the report always tells which broker the device uses.

OUTPUT_DIR=""
COMMAND=""
TEDGE_CONFIG_DIR=${TEDGE_CONFIG_DIR:-/etc/tedge}

# Parse arguments
while [ $# -gt 0 ]; do
    case "$1" in
        --output-dir)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --config-dir)
            TEDGE_CONFIG_DIR="$2"
            shift 2
            ;;
        collect)
            COMMAND="collect"
            shift
            ;;
        *)
            shift
            ;;
    esac
done

# Check if the output directory exists
if [ -n "$OUTPUT_DIR" ] && [ ! -d "$OUTPUT_DIR" ]; then
    echo "Error: Output directory does not exist: $OUTPUT_DIR" >&2
    exit 1
fi

SERVICE=tedge-broker
LOG_FILE=/var/log/tedge-broker.log

# Runs a command for at most 15 seconds, when the timeout command is available
bounded() {
    if command -V timeout >/dev/null 2>&1; then
        timeout 15 "$@"
    else
        "$@"
    fi
}

tedge_config_get() {
    tedge config get --config-dir "$TEDGE_CONFIG_DIR" "$1" 2>/dev/null
}

# Hides the values of secrets: settings named like a password, token, key, secret or
# credentials, and the user and password of URLs (up to the last @, as they may contain a /)
redact() {
    sed -E \
        -e 's/^([^=]*(password|passwd|token|secret|credential|key|nkey|seed)[^=]*)=.+/\1=<redacted>/' \
        -e 's#(://)[^[:space:]]+@#\1<redacted>@#g'
}

# Hides the values of secrets in a nats-server style configuration file, wherever they are
# in a line: { user: a, password: "b" }. Also JWTs, NKEY seeds and hashes of passwords
# without such a name, as in resolver_preload
redact_conf() {
    # busybox sed needs [:space:] last in a list
    sep='("?[[:space:]]*[:=][[:space:]]*|"?[[:space:]]+)'
    value="(\"([^\"\\\\]|\\\\.)*\"?|'[^']*'?|[^][,;{}\"'[:space:]]+)"
    sed -E \
        -e 's#(://)[^[:space:]]+@#\1<redacted>@#g' \
        -e "s/([A-Za-z_]*(pass|token|secret|credential|nkey|seed|jwt|operator)[A-Za-z_]*$sep)$value/\1<redacted>/Ig" \
        -e 's/eyJ[A-Za-z0-9_.-]+|S[ACNOUX][A-Z2-7]{40,}|\$[0-9a-z]+\$[^[:space:]"]+/<redacted>/g'
}

is_running() {
    if command -V pgrep >/dev/null 2>&1; then
        pgrep "$@" >/dev/null 2>&1
    else
        return 1
    fi
}

# Which broker is active: the tedge-broker service, tedge-broker inside tedge run all
# (broker.enable), or mosquitto
active_broker() {
    BROKER_ENABLE=$(tedge_config_get broker.enable ||:)
    {
        echo "broker.enable: ${BROKER_ENABLE:-<unknown>}"
        if command -V systemctl >/dev/null 2>&1; then
            for unit in tedge-broker mosquitto tedge; do
                echo "systemctl is-active $unit: $(systemctl is-active "$unit" 2>/dev/null ||:)"
                echo "systemctl is-enabled $unit: $(systemctl is-enabled "$unit" 2>/dev/null ||:)"
            done
            # In some setups, mosquitto.service is an alias of tedge-broker.service
            echo "mosquitto.service is: $(systemctl show -p Id --value mosquitto.service 2>/dev/null ||:)"
        fi
        echo
        echo "Broker processes:"
        # ps shows their user and uptime too, which pgrep does not
        # shellcheck disable=SC2009
        if ps -eo pid,user,etime,args >/dev/null 2>&1; then
            ps -eo pid,user,etime,args | awk 'NR == 1 || $4 ~ /(^|\/)(tedge-broker|mosquitto)$/ || ($4 ~ /(^|\/)tedge$/ && $5 == "run" && $6 == "all")' ||:
        else
            # shellcheck disable=SC2009
            ps | grep -E 'tedge-broker|mosquitto|tedge run all' | grep -v grep ||:
        fi
        echo
        if is_running -x tedge-broker; then
            BROKER="tedge-broker"
            echo "Active broker: tedge-broker (its own service)"
        elif [ "$BROKER_ENABLE" = "true" ] && is_running -f 'tedge run all'; then
            BROKER="tedge-broker"
            echo "Active broker: tedge-broker (inside tedge run all, broker.enable = true)"
        elif is_running -x mosquitto; then
            BROKER="mosquitto"
            echo "Active broker: mosquitto"
        else
            BROKER=""
            echo "Active broker: none is running"
        fi
    } > "$OUTPUT_DIR/tedge-broker-active.txt" 2>&1
    cat "$OUTPUT_DIR/tedge-broker-active.txt" >&2
}

broker_journal() {
    if command -V journalctl >/dev/null 2>&1; then
        journalctl -u "$SERVICE" -n 1000 --no-pager > "$OUTPUT_DIR/tedge-broker-journal.log" 2>&1 ||:
    fi
}

broker_log() {
    # Written by the init systems without a journal (OpenRC, SysVinit)
    if [ -f "$LOG_FILE" ]; then
        # The file could be very large without log rotation: only its end is copied
        echo "tedge-broker log file details:" >&2
        ls -l "$LOG_FILE" >&2 ||:
        tail -n 1000 "$LOG_FILE" > "$OUTPUT_DIR/tedge-broker.log" ||:
    else
        echo "$LOG_FILE not found" >&2
    fi
}

broker_config() {
    {
        # The settings of the broker, and the MQTT settings it uses
        tedge config list --all --config-dir "$TEDGE_CONFIG_DIR" 2>/dev/null \
            | grep -E '^(broker\.|mqtt\.(bind|external|topic_root|device_topic_id|bridge\.built_in)|service\.)' \
            | redact ||:
    } > "$OUTPUT_DIR/tedge-broker-config.txt" 2>&1

    # A nats-server style configuration file, used instead of the broker.* settings when set
    config_file=$(tedge_config_get broker.config_file ||:)
    if [ -n "$config_file" ] && [ -f "$config_file" ]; then
        redact_conf < "$config_file" > "$OUTPUT_DIR/tedge-broker.conf" ||:
    fi

    if [ -f /lib/systemd/system/tedge-broker.service ]; then
        cp /lib/systemd/system/tedge-broker.service "$OUTPUT_DIR/" ||:
    fi
    if [ -f /etc/systemd/system/tedge-broker.service ]; then
        cp /etc/systemd/system/tedge-broker.service "$OUTPUT_DIR/tedge-broker.service.override" ||:
    fi
}

# The files of the broker's state, with their sizes, but not their content
broker_state() {
    state_dir=$(tedge_config_get broker.state.path ||:)
    message_log=$(tedge_config_get broker.mqtt.message_log.path ||:)
    {
        for dir in "$state_dir" "$message_log"; do
            [ -n "$dir" ] || continue
            echo "== $dir"
            if [ -d "$dir" ]; then
                ls -la "$dir" ||:
                echo
                echo "Sizes (KiB):"
                du -k -d 3 "$dir" 2>/dev/null || du -k "$dir" ||:
                echo
                echo "Free space:"
                df -k "$dir" ||:
            else
                echo "does not exist"
            fi
            echo
        done
    } > "$OUTPUT_DIR/tedge-broker-state.txt" 2>&1
}

# The health status of the broker, and its streams, read from the running broker
broker_status() {
    topic_root=$(tedge_config_get mqtt.topic_root ||:)
    topic_root=${topic_root:-te}
    {
        echo "tedge mqtt sub '$topic_root/+/+/service/tedge-broker/#' --retained-only"
        # The registration and the retained health status of the service
        bounded tedge mqtt sub --config-dir "$TEDGE_CONFIG_DIR" "$topic_root/+/+/service/tedge-broker/#" \
            --retained-only --duration 2s --connection-timeout 5s ||:
    } > "$OUTPUT_DIR/tedge-broker-health.log" 2>&1

    {
        echo "tedge nats stream ls"
        bounded tedge nats stream ls --config-dir "$TEDGE_CONFIG_DIR" --connection-timeout 5s ||:
    } > "$OUTPUT_DIR/tedge-nats-stream-ls.log" 2>&1
}

collect() {
    if ! command -V tedge >/dev/null 2>&1; then
        echo "tedge not found" > "$OUTPUT_DIR/tedge-broker-active.txt"
        echo "tedge not found: tedge-broker is not installed" >&2
        return
    fi
    if ! tedge_config_get broker.enable >/dev/null; then
        echo "tedge-broker is not supported by this version of tedge" > "$OUTPUT_DIR/tedge-broker-active.txt"
        echo "tedge-broker is not supported by this version of tedge" >&2
        return
    fi

    active_broker
    broker_journal
    broker_log
    broker_config
    broker_state
    if [ "$BROKER" = "tedge-broker" ]; then
        broker_status
    else
        echo "tedge-broker is not running: not reading its health status or streams" >&2
    fi
}

case "$COMMAND" in
    collect)
        collect
        ;;
    *)
        echo "Unknown command" >&2
        exit 1
        ;;
esac

exit 0
