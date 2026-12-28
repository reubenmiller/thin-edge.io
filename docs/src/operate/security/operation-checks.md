---
title: Operation Checks
tags: [Operate, Security, Cumulocity]
description: Checking the operations received from Cumulocity before they are run
---

Anybody who can create an operation in Cumulocity can run commands on a device,
update its software or change its configuration.
By default, a device trusts all the operations it receives.

The Cumulocity mapper can ask external programs, named *checks*, to accept each operation before acting on it.
%%te%% does not provide any check, only the mechanism to run them.

## Enabling the checks

1. Install the checks as executables in `/usr/share/tedge/operation-checks`.
   Only root should be able to modify this directory and these files.

2. List the checks to run, in this order, and restart the mapper:

   ```sh
   sudo tedge config set c8y.operations.checks my-check
   sudo systemctl restart tedge-mapper-c8y
   ```

An operation is run once all the checks have accepted it.
It is refused as soon as a check refuses it, fails, is missing
or does not answer within `c8y.operations.check_timeout`, which is 30 seconds by default.

The checks also apply to the operations of the child devices and of the services.
Each [cloud profile](../c8y/cloud-profiles.md) has its own list of checks.

:::caution
A mistake in this configuration refuses all the operations, including remote access.
Make sure that you can access the device by other means before enabling a check.
:::

To stop checking the operations:

```sh
sudo tedge config unset c8y.operations.checks
sudo systemctl restart tedge-mapper-c8y
```

## Writing a check

A check is run once for each operation, by the user of the mapper.
It reads the operation as JSON on its standard input:

```json
{
  "version": 1,
  "device": "dev01",
  "name": "c8y_Command",
  "operation": { "id": "1235", "c8y_Command": { "text": "uptime" } }
}
```

| Field | Content |
|--|--|
| `version` | The version of this format |
| `device` | The external id of the device or service the operation is sent to |
| `name` | The name of the operation |
| `operation` | The operation, as received from Cumulocity |
| `smartrest` | The line received from Cumulocity, in place of `operation`, for an operation received as SmartREST |

The check accepts the operation by exiting with `0`.
With any other exit code, the operation is refused,
and the last line written to the standard error is given as the reason.

For example, this check only accepts restarts and log requests:

```sh title="file: /usr/share/tedge/operation-checks/my-check"
#!/bin/sh
name=$(jq -r .name) || exit 1
case "$name" in
    c8y_Restart | c8y_LogfileRequest) exit 0 ;;
esac
echo "$name is not allowed on this device" >&2
exit 1
```

A check should refuse what it does not understand, as the device might still act on it.

## Refused operations

A refused operation is set to failed in Cumulocity, with the reason given by the check.
The mapper also raises an event of type `operation_refused` and an alarm of type `operation_refused_<name>`,
on the device the operation was sent to.

The refusal and the start of the operation are written to the log of the mapper too:

```sh
sudo journalctl -u tedge-mapper-c8y | grep Refused
```

An attacker who controls the Cumulocity tenant can clear the alarms and delete the events there,
so forward this log to another system.

## Limits

- `c8y-firmware-plugin` receives its operations without the mapper.
  It does not start when checks are configured, and has to be restarted if it was already running.
- A custom bridge rule can send a message from Cumulocity directly to the topic of a command,
  which is then not checked.
- Any client of the local MQTT broker can publish a command,
  so [restrict the access to the broker](mqtt-tls-configuration.md).
