---
title: "tedge broker"
tags: [Reference, CLI, MQTT, tedge-broker]
sidebar_position: 10
---

# The tedge broker command

`tedge broker` shows which MQTT broker serves the device, and switches between mosquitto and
[tedge-broker](../../operate/tedge-broker/index.md), moving the retained messages from one to the other.
See [installing tedge-broker](../../operate/tedge-broker/install.md#systemd) for what a switch does.

```text command="tedge broker --help" title="tedge broker"
Show the local MQTT broker, or switch between mosquitto and tedge-broker

Usage: tedge broker [OPTIONS] <COMMAND>

Commands:
  status            Show which MQTT broker serves this device
  use               Switch the local MQTT broker between mosquitto and tedge-broker
  restore-retained  Publish retained messages saved by `tedge broker use` on the current broker
  help              Print this message or the help of the given subcommand(s)

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

  -h, --help
          Print help (see a summary with '-h')
```

```text command="tedge broker status --help" title="tedge broker status"
Show which MQTT broker serves this device

Usage: tedge broker status [OPTIONS]

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

  -h, --help
          Print help (see a summary with '-h')
```

```text command="tedge broker use --help" title="tedge broker use"
Switch the local MQTT broker between mosquitto and tedge-broker

The retained messages of the current broker (entity registrations, twin data, capabilities, ...) are saved to a file and published again on the new broker, then the running thin-edge.io services are restarted. Persistent sessions (messages queued for offline clients) are not moved.

Usage: tedge broker use [OPTIONS] <BROKER>

Arguments:
  <BROKER>
          The broker to use
          
          [possible values: tedge-broker, mosquitto]

Options:
      --backup <BACKUP>
          Where to save the retained messages of the current broker [default: <data.path>/broker-retained-<time>.jsonl]

      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --timeout <TIMEOUT>
          The longest time to wait for the retained messages of the current broker
          
          [default: 30s]

      --allow-wider-access
          Switch to tedge-broker even if clients can then do more than with mosquitto, as some of its restrictions (passwords, ACLs, plugins, ...) are not carried over

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --allow-missing-retained
          Switch even if the current broker has retained messages that it does not send, which are not carried over then

  -h, --help
          Print help (see a summary with '-h')
```

```text command="tedge broker restore-retained --help" title="tedge broker restore-retained"
Publish retained messages saved by `tedge broker use` on the current broker

Usage: tedge broker restore-retained [OPTIONS] <FILE>

Arguments:
  <FILE>
          The file written by `tedge broker use`

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

  -h, --help
          Print help (see a summary with '-h')
```

