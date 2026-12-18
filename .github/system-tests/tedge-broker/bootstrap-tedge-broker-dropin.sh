#!/bin/bash
# Bootstrap a test device as /setup/bootstrap.sh does, then use tedge-broker as a
# drop-in replacement of mosquitto: the components keep their own services
# (tedge-agent, tedge-mapper-*), and only the broker changes.
#
# - tedge-broker.service runs in place of mosquitto, on its port (1883), and
#   serves the secure listener that bootstrap.sh adds to mosquitto
#   (conf.d/secure-listener.conf, port 8883, which the local clients use) from
#   broker.mqtt.listener.*, with copies of its certificate and key that the user of
#   system.toml can read, as `tedge broker use tedge-broker` sets it up
# - it runs as the user of /etc/tedge/system.toml, as the components do (it
#   switches to it itself, so a custom user needs no override)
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

# The user and group of thin-edge.io (system.toml can set others than tedge)
system_toml_value() {
    sed -n -E "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*\"([^\"]*)\".*/\\1/p" /etc/tedge/system.toml 2>/dev/null | head -n 1
}
TEDGE_USER=$(system_toml_value user)
TEDGE_GROUP=$(system_toml_value group)
TEDGE_USER=${TEDGE_USER:-tedge}
TEDGE_GROUP=${TEDGE_GROUP:-tedge}

# mosquitto's secure listener for the local clients (bootstrap.sh's gen_certs)
SECURE_LISTENER=/etc/mosquitto/conf.d/secure-listener.conf
if [ -f "$SECURE_LISTENER" ]; then
    listener_value() {
        sed -n -E "s/^[[:space:]]*$1[[:space:]]+([^[:space:]]+).*/\\1/p" "$SECURE_LISTENER" | head -n 1
    }
    CERTS=/etc/tedge/device-local-certs/tedge-broker
    mkdir -p "$CERTS"
    install -m 644 -o "$TEDGE_USER" -g "$TEDGE_GROUP" "$(listener_value certfile)" "$CERTS/server.crt"
    install -m 600 -o "$TEDGE_USER" -g "$TEDGE_GROUP" "$(listener_value keyfile)" "$CERTS/server.key"
    tedge config set broker.mqtt.listener.bind.address 0.0.0.0
    tedge config set broker.mqtt.listener.bind.port "$(listener_value listener)"
    tedge config set broker.mqtt.listener.cert_file "$CERTS/server.crt"
    tedge config set broker.mqtt.listener.key_file "$CERTS/server.key"
fi

tedge config set mqtt.bridge.built_in true

# The message log, where mosquitto's plugin writes it
mkdir -p /var/log/mosquitto
chown "$TEDGE_USER:$TEDGE_GROUP" /var/log/mosquitto
tedge config set broker.mqtt.message_log.path /var/log/mosquitto

systemctl disable --now mosquitto >/dev/null 2>&1 || true

# tedge-broker.service, without its conflict with mosquitto, which becomes its alias
sed '/^Conflicts=mosquitto.service/d' /lib/systemd/system/tedge-broker.service \
    > /etc/systemd/system/tedge-broker.service
ln -sf /etc/systemd/system/tedge-broker.service /etc/systemd/system/mosquitto.service
systemctl daemon-reload
systemctl enable --now tedge-broker

port=$(tedge config get mqtt.client.port)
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
