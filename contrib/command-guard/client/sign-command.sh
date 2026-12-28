#!/usr/bin/env bash
# Sign a command for a device, and print the text to send as a c8y_Command operation.
#
#   sign-command.sh -k ~/.ssh/id_ed25519.pub -d DEVICE_ID [-t SECONDS] [-s] 'uptime'
#   sign-command.sh -k ~/.ssh/id_ed25519.pub -d DEVICE_ID [-t SECONDS] [-s] -f script.sh
#
# With -s, the command is sent to the device instead, and its output is printed once it has run.
# This uses the current session of go-c8y-cli, and jq.
# With -f, the content of a file is signed, or the standard input if FILE is `-`.
# The device runs it with its own shell (`shell.path` in the tedge config), whatever its first line is.
# DEVICE_ID is the external id of the device the operation is sent to.
# For the main device, this is its `device.id` in the tedge config.
# With a public key or a certificate, the private key is taken from the file next to it, or from the ssh-agent.
set -euo pipefail

usage() { sed -n '2,13s/^# \{0,1\}//p' "$0" >&2; exit 2; }

key="" device="" file="" validity=600 send=""
while getopts "k:d:t:f:sh" opt; do
    case "$opt" in
        k) key=$OPTARG ;;
        d) device=$OPTARG ;;
        t) validity=$OPTARG ;;
        f) file=$OPTARG ;;
        s) send=yes ;;
        *) usage ;;
    esac
done
shift $((OPTIND - 1))
if [ -z "$key" ] || [ -z "$device" ]; then usage; fi

if [ -n "$file" ]; then
    [ $# -eq 0 ] || usage
    [ "$file" != - ] || file=/dev/stdin
    command=$(cat -- "$file")
    # The device does not look at the first line, which is only a comment for a shell
    case ${command%%$'\n'*} in
        '#!/bin/sh'* | '#!/usr/bin/env sh'*) ;;
        '#!'*) echo "Warning: The device ignores '${command%%$'\n'*}', and uses its own shell" >&2 ;;
    esac
else
    [ $# -eq 1 ] || usage
    command=$1
fi
[ -n "$command" ] || { echo "Error: There is nothing to sign" >&2; exit 1; }
# A browser changes these line endings when the text is pasted, which would make the signature invalid
case $command in *$'\r'*) echo "Error: The command has Windows line endings" >&2; exit 1 ;; esac

# The device escapes these characters in the approval it proposes, so somebody else has added them.
# Some are invisible, change the order of the text or look like another letter.
if (LC_ALL=C; case $command in 'command-guard approve '*[!\ -~$'\n\t']*) ;; *) exit 1 ;; esac); then
    echo "Error: The approval has characters which can be misleading, and is not the one of the device" >&2
    exit 1
fi

# The device runs the command along with its signature, which is a comment.
# It must be on a line of its own not to be taken for the end of a here-document, for instance.
case $command in *$'\n'* | *\\) command+=$'\n' ;; esac

if [ -n "$send" ]; then
    for tool in c8y jq; do
        command -v "$tool" >/dev/null || { echo "Error: $tool is needed to send the command" >&2; exit 1; }
    done
    # Checked before signing, as the session can be the one of another tenant
    # The standard input can be the script, so c8y must not read it
    id=$(c8y identity get --nullInput --name "$device" --select managedObject.id --output csv) ||
        { echo "Error: Failed to find the device '$device' in Cumulocity" >&2; exit 1; }
fi

# ssh-keygen only asks for it when not quiet
if grep -qs '^sk-' "$key"; then echo "Touch the security key when it blinks" >&2; fi

expires=$(($(date +%s) + validity))
nonce=$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')

# Must be the same as `statement` in device/src/signature.rs
signature=$(printf 'thin-edge-command-v1\ndevice:%s\nexpires:%s\nnonce:%s\n\n%s' "$device" "$expires" "$nonce" "$command" |
    ssh-keygen -q -Y sign -n c8y-command -f "$key" | grep -v '^-----' | tr -d '\n')
[ -n "$signature" ] || { echo "Error: Failed to sign the command" >&2; exit 1; }

# The signature holds the public key or the certificate, which makes most of its length.
# The device already knows the key when it is an Ed25519 one, so only its first bytes are sent.
hex=$(printf '%s' "$signature" | base64 --decode | od -An -v -tx1 | tr -d ' \n')
# "SSHSIG", version 1, then a public key of 51 bytes of type "ssh-ed25519"
ed25519=5353485349470000000100000033$(printf '\0\0\0\013ssh-ed25519\0\0\0\040' | od -An -v -tx1 | tr -d ' \n')
if [[ $hex == "$ed25519"* ]]; then
    hex=$(printf '%08x' "$expires")$nonce${hex:${#ed25519}:8}${hex: -128}
    # shellcheck disable=SC2059 # the format is made of escaped bytes only
    token=v2:$(printf "$(printf '%s' "$hex" | sed 's/../\\x&/g')" | base64 | tr -d '\n')
else
    token=v1:$expires.$nonce.$signature
fi
signed="$command #sshsig:$token"
if [ -z "$send" ]; then
    printf '%s\n' "$signed"
    exit
fi

operation=$(c8y operations create --nullInput --device "$id" --description "Signed command" \
    --template "$(jq -n --arg text "$signed" '{c8y_Command: {text: $text}}')" --select id --output csv)
[ -n "$operation" ] || { echo "Error: Failed to create the operation" >&2; exit 1; }
# The device refuses the command once the signature has expired.
# The status is read afterwards, whether this has succeeded or not.
c8y operations wait --nullInput --id "$operation" --status SUCCESSFUL --status FAILED \
    --duration "${validity}s" >/dev/null 2>&1 || true
operation=$(c8y operations get --nullInput --id "$operation" --output json --view off)
case $(jq -r .status <<<"$operation") in
    SUCCESSFUL) jq -j '.c8y_Command.result // ""' <<<"$operation" ;;
    FAILED) jq -r '"Failed: \(.failureReason)"' <<<"$operation" >&2; exit 1 ;;
    *) jq -r '"The operation \(.id) is still \(.status)"' <<<"$operation" >&2; exit 1 ;;
esac
