#!/bin/sh
# Install the command-guard operation check on this device, or stop using it.
#
#   install.sh DIR          DIR holds: command-guard, roles.json, allowed_signers
#                           and, optionally, config.json
#   install.sh --uninstall
#
# Run it on the main device: its mapper also checks the operations of the child devices.
# To protect another cloud profile, set TEDGE_CLOUD_PROFILE to its name, as for `tedge config`.
# Nothing is deleted: --uninstall lists the files which are no longer used.
set -eu

CONFIG=/etc/command-guard
CHECKS_DIR=/usr/share/tedge/operation-checks
KEY=c8y.operations.checks
CHECK=command-guard-signature
# The scoring of the commands was part of command-guard, before suspicious-command replaced it
OLD_CHECK=command-guard-score
MAPPER=tedge-mapper-c8y${TEDGE_CLOUD_PROFILE:+@$TEDGE_CLOUD_PROFILE}

# The checks which do not belong to command-guard, separated by spaces
other_checks() {
    for check in $(tedge config get $KEY | tr -d '"[]' | tr ',' ' '); do
        case $check in "$CHECK" | "$OLD_CHECK") ;; *) printf '%s ' "$check" ;; esac
    done
}

configure() {
    checks=$(echo "$@" | tr ' ' ',')
    if [ -n "$checks" ]; then tedge config set $KEY "$checks"; else tedge config unset $KEY; fi
}

# The first versions of command-guard were steps of the workflows, which are restored
restore_workflows() {
    backup=$CONFIG/backup
    [ -d "$backup" ] || return 0
    for saved in "$backup"/*.toml "$backup"/c8y_RemoteAccessConnect; do
        [ -e "$saved" ] || continue
        case $saved in
            *.toml) target=/etc/tedge/operations/$(basename "$saved") ;;
            *) target=/etc/tedge/operations/c8y/$(basename "$saved") ;;
        esac
        # Restored only once, as the workflows can be updated afterwards
        if grep -q command-guard "$target" 2>/dev/null; then
            cp -p "$saved" "$target"
            echo "Restored $target, which does not need to be modified anymore"
            restored=1
        fi
    done
}

if [ "${1:-}" = --uninstall ]; then
    # shellcheck disable=SC2046 # one argument for each check
    configure $(other_checks)
    restore_workflows
    systemctl restart "$MAPPER"
    if [ -n "${restored:-}" ]; then systemctl restart tedge-agent; fi
    echo "The operations are no longer checked by command-guard. These files are no longer used:"
    echo "  $CHECKS_DIR/$CHECK /usr/bin/command-guard $CONFIG /var/tedge/command-guard"
    exit 0
fi

src=${1:?"Usage: install.sh DIR | --uninstall"}
# Checked before anything is changed
tedge config get $KEY >/dev/null 2>&1 || {
    echo "Error: This version of thin-edge.io does not support operation checks" >&2
    exit 1
}
if systemctl is-enabled c8y-firmware-plugin >/dev/null 2>&1 ||
    systemctl is-active c8y-firmware-plugin >/dev/null 2>&1; then
    echo "Error: c8y-firmware-plugin updates child devices without any check. Disable it first with:" >&2
    echo "  systemctl disable --now c8y-firmware-plugin" >&2
    exit 1
fi
[ -x /usr/bin/ssh-keygen ] || { echo "Error: /usr/bin/ssh-keygen is required" >&2; exit 1; }
for name in command-guard roles.json allowed_signers; do
    [ -r "$src/$name" ] || { echo "Error: $src/$name is missing" >&2; exit 1; }
done

install -d -m 755 "$CONFIG" "$CHECKS_DIR"
for name in roles.json allowed_signers config.json; do
    if [ -e "$src/$name" ]; then install -m 644 "$src/$name" "$CONFIG/$name"; fi
done
# Replaced at once, as it can be running
install -m 755 "$src/command-guard" /usr/bin/command-guard.new
mv /usr/bin/command-guard.new /usr/bin/command-guard
ln -sf /usr/bin/command-guard "$CHECKS_DIR/$CHECK"
case $(tedge config get $KEY) in
    *$OLD_CHECK*) echo "command-guard no longer detects suspicious commands. Install suspicious-command to do so" ;;
esac
# The operations are checked before the workflows stop doing it.
# The signature comes first, so a command which is refused is not reported as suspicious too
# shellcheck disable=SC2046 # one argument for each check
configure $CHECK $(other_checks)
systemctl restart "$MAPPER"
restore_workflows
if [ -n "${restored:-}" ]; then systemctl restart tedge-agent; fi
echo "Installed command-guard. Every operation now needs a signature or an approval"
