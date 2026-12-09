#!/bin/sh
# Bootstrap a system-test device that runs thin-edge.io as a single `tedge`
# service (`tedge run all`) with the embedded broker (broker.enable), instead
# of mosquitto and a service per component.
#
# It runs the image's usual /setup/bootstrap.sh with the same arguments, then
# switches the device over. The Robot Framework tests pick it with
#   DOCKER_CONFIG_BOOTSTRAP_SCRIPT=/setup/bootstrap-tedge-broker.sh
# (see README.md next to this file).
set -e

/setup/bootstrap.sh "$@"

if ! command -v tedge >/dev/null 2>&1; then
    # bootstrap.sh was told not to install thin-edge.io
    exit 0
fi

echo "Switching to tedge run all with the embedded broker (tedge-broker)"

# The secure listener bootstrap.sh set up for mosquitto (port 8883, server
# certificate, client certificates optional) is served by tedge-broker as its
# external listener. mosquitto's copy is owned by the mosquitto user.
MOSQUITTO_CERTS=/etc/mosquitto/ca_certificates
if [ -f "$MOSQUITTO_CERTS/server.crt" ] && [ -f "$MOSQUITTO_CERTS/server.key" ]; then
    BROKER_CERTS=/etc/tedge/device-local-certs/tedge-broker
    mkdir -p "$BROKER_CERTS"
    cp "$MOSQUITTO_CERTS/server.crt" "$MOSQUITTO_CERTS/server.key" "$BROKER_CERTS/"
    chown -R tedge:tedge "$BROKER_CERTS"
    chmod 600 "$BROKER_CERTS/server.key"
    tedge config set mqtt.external.bind.port 8883
    tedge config set mqtt.external.cert_file "$BROKER_CERTS/server.crt"
    tedge config set mqtt.external.key_file "$BROKER_CERTS/server.key"
    # Like mosquitto's `require_certificate false`: no mqtt.external.ca_path
fi

tedge config set broker.enable true
tedge config set mqtt.bridge.built_in true

# mosquitto must not hold the MQTT ports; masking it also makes a test that
# tries to use it fail clearly instead of fighting over port 1883
systemctl disable --now mosquitto >/dev/null 2>&1 || true
systemctl mask mosquitto

# The components run inside `tedge run all`. Masking (rather than disabling)
# stops `tedge connect` from starting the per-component services again.
systemctl stop tedge-agent 'tedge-mapper-*' >/dev/null 2>&1 || true
systemctl mask tedge-agent \
    tedge-mapper-c8y tedge-mapper-aws tedge-mapper-az tedge-mapper-local tedge-mapper-collectd \
    tedge-mapper-c8y@ tedge-mapper-aws@ tedge-mapper-az@
systemctl daemon-reload
systemctl enable --now tedge

# Wait for the broker before the test registers and connects the device
port=$(tedge config get mqtt.bind.port)
i=0
until nc -z 127.0.0.1 "$port" 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -ge 60 ]; then
        echo "tedge-broker did not open MQTT port $port" >&2
        systemctl status tedge --no-pager >&2 || true
        journalctl -u tedge -n 100 --no-pager >&2 || true
        exit 1
    fi
    sleep 1
done
echo "tedge run all is serving MQTT on port $port"
