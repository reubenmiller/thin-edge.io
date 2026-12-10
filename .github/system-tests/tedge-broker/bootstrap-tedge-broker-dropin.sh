#!/bin/bash
# Bootstrap a test device as /setup/bootstrap.sh does, then use tedge-broker as a
# drop-in replacement of mosquitto: the components keep their own services
# (tedge-agent, tedge-mapper-*), and only the broker changes.
#
# - tedge-broker.service runs in place of mosquitto, on the same ports: 1883, and
#   the secure listener that bootstrap.sh made for mosquitto on 8883 (its server
#   certificate, client certificates optional)
# - mosquitto.service is an alias of tedge-broker.service, so that tests which
#   stop, start or restart mosquitto act on tedge-broker
# - tedge-broker records the messages it receives in /var/log/mosquitto, in the
#   format of mosquitto's message logger plugin, so that mqtt-log (and so Should
#   Have MQTT Messages) works as with mosquitto
# - the cloud bridges are the built-in ones (tedge-broker has no mosquitto bridge)
set -e

/setup/bootstrap.sh "$@"

# Bootstrapped without installing thin-edge.io: nothing to switch
if ! command -v tedge >/dev/null 2>&1; then
    exit 0
fi

echo "Replacing mosquitto with tedge-broker"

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
fi

tedge config set mqtt.bridge.built_in true

# The message log, where mosquitto's plugin writes it
mkdir -p /var/log/mosquitto
chown tedge:tedge /var/log/mosquitto
tedge config set broker.mqtt.message_log.path /var/log/mosquitto

systemctl disable --now mosquitto >/dev/null 2>&1 || true

# tedge-broker.service, without its conflict with mosquitto, which becomes its alias
sed '/^Conflicts=mosquitto.service/d' /lib/systemd/system/tedge-broker.service \
    > /etc/systemd/system/tedge-broker.service
ln -sf /etc/systemd/system/tedge-broker.service /etc/systemd/system/mosquitto.service
systemctl daemon-reload
systemctl enable --now tedge-broker

port=$(tedge config get mqtt.bind.port)
i=0
until nc -z 127.0.0.1 "$port" 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -ge 60 ]; then
        echo "tedge-broker did not open MQTT port $port" >&2
        systemctl status tedge-broker --no-pager >&2 || true
        journalctl -u tedge-broker -n 100 --no-pager >&2 || true
        exit 1
    fi
    sleep 1
done

# Retained messages were mosquitto's: let running components publish theirs again
systemctl try-restart tedge-agent 'tedge-mapper-*' >/dev/null 2>&1 || true

echo "tedge-broker is serving MQTT on port $port in place of mosquitto"
