# Sample init scripts templates

There are a few samples provided, for systemd and for initd based systems.

The files provide simple daemon configuration templates for init scripts along the start, stop, restart and status commands.

## systemd Example

This is provided in the thin-edge.service file which contains basic configuration of the binary startup behaviour.

Most Linux distributions use systemd as a system and service manager, however in case of Yocto (as well as buildroot) and other custom distributions this may not be a case.

The systemctl is the main command in systemd, used to control services.

### Sample Service

Create systemd service file in /etc/systemd/system/ (copy the template):

```sh
    sudo cp systemd/thin-edge.service /etc/systemd/system/thin-edge.service
    sudo chmod 664 /etc/systemd/system/thin-edge.service
```

Once the service file is added, you need to reload systemd daemon:

```sh
    sudo systemctl daemon-reload
```

Now you should be able to start, stop, restart and check the service status

```sh
    sudo systemctl start thin-edge
    sudo systemctl stop thin-edge
    sudo systemctl restart thin-edge
    systemctl status thin-edge
```

All daemons can be configured to start on boot:

```sh
    sudo systemctl enable thin-edge
```

Logs are available via:

```sh
    journalctl -u thin-edge
```

## initd Example

### Getting started

Copy thin-edge to /etc/init.d/thin-edge
```sh
    cp /initd/tedge /etc/init.d/tedge
```

### Script usage

Start the app.

```sh
    /etc/init.d/tedge start
```

Stop the app.

```sh
    /etc/init.d/tedge stop
```

Restart the app.

```sh
    /etc/init.d/tedge restart
```

Print current daemon status.

```sh
    /etc/init.d/tedge status
```

## Logging

By default, standard output goes to `/var/log/tedge.log` and error output to `/var/log/tedge.err`. You can change where the logs will be written by changing `stdout_log` and `stderr_log`.

## tedge-broker and tedge run all on other init systems

The `tedge-broker` service (the broker in place of mosquitto) and the `tedge` service
(`tedge run all`: the agent and the mappers in one process) are packaged for systemd only.
Definitions for the other init systems that thin-edge.io supports are in:

| Init system | Files |
|---|---|
| OpenRC | `openrc/init.d/<name>`, `openrc/conf.d/<name>` |
| SysVinit | `sysvinit/init.d/<name>` |
| s6-overlay | `s6-overlay/s6-rc.d/<name>` and `<name>-log` |
| runit | `runit/runsvdir/<name>/run` |

They are generated from the templates of [thin-edge/tedge-services](https://github.com/thin-edge/tedge-services),
like the definitions of the other thin-edge.io services, with an open file limit of 65536 added.
They are not packaged: install them as the other definitions of tedge-services are installed.
They were tested on Alpine 3.20 (OpenRC), Debian 12 (SysVinit scripts and runit) and
the tedge-container-bundle image (s6-overlay).

Only one of `tedge` and the separate `tedge-agent` and `tedge-mapper-*` services can run,
and only one of `tedge-broker`, mosquitto and `tedge` with `broker.enable` can listen on the
MQTT port. Unlike systemd, these init systems do not stop the other one, so the definitions
refuse to start when the other one is in use, and say what to stop:

| Init system | Conflict check |
|---|---|
| OpenRC, SysVinit | a running `mosquitto`, `tedge-broker`, `tedge-agent` or `tedge-mapper` process (`pidof`) |
| runit | the same; as runit starts the services in parallel at boot, a service started after this one is not seen, so enable only one of them |
| s6-overlay | the `SERVICE_*` settings: `tedge` needs `SERVICE_TEDGE_AGENT=0` and `SERVICE_TEDGE_MAPPER_*=0`, `tedge-broker` needs `SERVICE_MOSQUITTO=0`. A refused service is not restarted |

`tedge connect` and `tedge disconnect` use the `is_enabled` action of `/etc/tedge/system.toml`,
when it is defined, to find the broker and whether `tedge run all` is in use
(see `../contrib/system/*/system.toml`). Without it, as with the `tedgectl` system.toml of
tedge-services, they use `is_active`: a `tedge` or `tedge-broker` service that is enabled but
not running is then not detected.
