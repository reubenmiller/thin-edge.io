#!/bin/sh
# Install the suspicious-command operation check on this device, or stop using it.
#
#   install.sh DIR          DIR holds suspicious-command and, optionally, config.json
#                           and model.bin, which replaces the built-in model
#   install.sh --uninstall
#
# Run it on the main device: its mapper also checks the operations of the child devices.
# To watch another cloud profile, set TEDGE_CLOUD_PROFILE to its name, as for `tedge config`.
# Nothing is deleted: --uninstall lists the files which are no longer used.
set -eu

CONFIG=/etc/suspicious-command
CHECKS_DIR=/usr/share/tedge/operation-checks
KEY=c8y.operations.checks
CHECK=suspicious-command
# This program replaces that check, which was part of command-guard
OLD_CHECK=command-guard-score
MAPPER=tedge-mapper-c8y${TEDGE_CLOUD_PROFILE:+@$TEDGE_CLOUD_PROFILE}

# The checks which do not belong to suspicious-command, separated by spaces
other_checks() {
    for check in $(tedge config get $KEY | tr -d '"[]' | tr ',' ' '); do
        case $check in "$CHECK" | "$OLD_CHECK") ;; *) printf '%s ' "$check" ;; esac
    done
}

configure() {
    checks=$(echo "$@" | tr ' ' ',')
    if [ -n "$checks" ]; then tedge config set $KEY "$checks"; else tedge config unset $KEY; fi
}

if [ "${1:-}" = --uninstall ]; then
    # shellcheck disable=SC2046 # one argument for each check
    configure $(other_checks)
    systemctl restart "$MAPPER"
    echo "Suspicious commands are no longer detected. These files are no longer used:"
    echo "  $CHECKS_DIR/$CHECK /usr/bin/suspicious-command $CONFIG"
    exit 0
fi

src=${1:?"Usage: install.sh DIR | --uninstall"}
# Checked before anything is changed
tedge config get $KEY >/dev/null 2>&1 || {
    echo "Error: This version of thin-edge.io does not support operation checks" >&2
    exit 1
}
[ -r "$src/suspicious-command" ] || { echo "Error: $src/suspicious-command is missing" >&2; exit 1; }

install -d -m 755 "$CONFIG" "$CHECKS_DIR"
for name in config.json model.bin; do
    if [ -e "$src/$name" ]; then install -m 644 "$src/$name" "$CONFIG/$name"; fi
done
# Replaced at once, as it can be running
install -m 755 "$src/suspicious-command" /usr/bin/suspicious-command.new
mv /usr/bin/suspicious-command.new /usr/bin/suspicious-command
ln -sf /usr/bin/suspicious-command "$CHECKS_DIR/$CHECK"
# It comes last, so a command refused by another check is not reported as suspicious too
# shellcheck disable=SC2046 # one argument for each check
configure $(other_checks) $CHECK
systemctl restart "$MAPPER"
echo "Installed suspicious-command. An alarm is now raised for each suspicious command"
