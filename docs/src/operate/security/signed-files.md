---
title: Signed Files
tags: [Operate, Security]
description: Only accepting the software, configuration and firmware files signed by somebody trusted
---

An operation gives the URL of a file to install, such as a package or a configuration.
By default, a device trusts the content it downloads from this URL.
So somebody who can create operations, or replace a file on a server, can install anything on the device.

%%te%% can require these files to be signed with an SSH key, or a certificate, that the device trusts.
No signature is required by default.

:::note
A signature tells who has approved a file.
It does not tell whether this is the right file or version for a device.
To also check who sends an operation, see [Operation Checks](./operation-checks.md).
:::

## Trusting a key

1. Create the directory of the trusted keys, which only root should be able to modify:

   ```sh
   sudo install -d -m 755 /etc/tedge-trust
   ```

2. Add each trusted key to `/etc/tedge-trust/allowed_signers`, with the name of its owner and what it can sign:

   ```text title="file: /etc/tedge-trust/allowed_signers"
   package-ci namespaces="tedge-software" ssh-ed25519 AAAA...
   alice namespaces="tedge-config,tedge-firmware" ssh-ed25519 AAAA...
   ```

   This is the [format of OpenSSH](https://man.openbsd.org/ssh-keygen.1#ALLOWED_SIGNERS).
   A line without `namespaces` refuses all the files, as its key would be trusted for everything.

To revoke a key, add it to the file `/etc/tedge-trust/revoked_keys`.

The device needs the program `/usr/bin/ssh-keygen` of OpenSSH, version 8.2 or later.

## Signing a file

Sign the file on your computer, or in the job which builds it.
The namespace tells what the file is used for, e.g. `tedge-software` here:

```sh
ssh-keygen -Y sign -n tedge-software -f ~/.ssh/id_ed25519 jq.deb
```

This creates the file `jq.deb.sig`.
Remove this file before signing again: otherwise a script silently keeps the previous signature.
The signature is then added to the URL of the file, after `#sshsig=`:

```sh
echo "$URL#sshsig=$(grep -v '^-----' jq.deb.sig | tr -d '\n=' | tr '+/' '-_')"
```

Use this URL to register the file in Cumulocity, or in the command sent to the device.
What follows the `#` is only read by the device, so the file can be on any server.

:::note
A file uploaded with the user interface of Cumulocity has no signature.
Upload the file first, then add its signature to the URL given by Cumulocity.
:::

## Requiring signatures

List the kinds of files which have to be signed, and restart the agent:

```sh
sudo tedge config set signature.required software,config,firmware
sudo systemctl restart tedge-agent
```

| Value | Files | Namespace |
|--|--|--|
| `software` | The modules of a [software update](../../extend/software-management.md) which are given with a URL | `tedge-software` |
| `config` | The files of a [configuration update](../../extend/config-management.md) | `tedge-config` |
| `firmware` | The files downloaded by the `download` action of a `firmware_update` [workflow](../../references/agent/operation-workflow.md), or by `c8y-firmware-plugin` | `tedge-firmware` |

An operation fails if its file is not signed, or if its signature is not valid.
The file is then removed without being given to any plugin or script.

Each device has its own setting and its own keys, including the child devices running an agent.
Restart `c8y-firmware-plugin` too if you use it to update the firmware of child devices.

To accept unsigned files again:

```sh
sudo tedge config unset signature.required
sudo systemctl restart tedge-agent
```

:::caution
These files are not verified:

- A software module without a URL, as its plugin gets the file from elsewhere, such as a package repository.
- A file downloaded by the script of a workflow. This script has to [verify the file](#verifying-any-other-file).
:::

## Verifying any other file {#verifying-any-other-file}

[`tedge verify`](../../references/cli/tedge-verify.md) verifies a file for any purpose, for instance in a workflow or a plugin.
The purpose is the end of the namespace: a file signed for `tedge-my-plugin` is verified with `--purpose my-plugin`.

This step of a workflow refuses a file whose URL has no valid signature:

```toml
[verify]
script = "tedge verify --purpose my-plugin --url ${.payload.url} ${.payload.downloadedPath}"
on_success = "install"
on_error = "failed"
```

## Limits

- The signature of a file never expires, and does not tell its version.
  An older version which was signed is still accepted.
- A certificate is only valid for a time, which is checked when the file is verified.
  Sign with a listed key, or with a certificate valid for as long as the file is used.
- The setting is in `/etc/tedge`, which belongs to the user `tedge`.
  Somebody who can run commands as this user can change it.
