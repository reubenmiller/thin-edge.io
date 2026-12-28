# command-guard (prototype)

Protects a device from the operations sent by somebody who gained access to the Cumulocity tenant:

- `command-guard-signature` only accepts the shell commands signed with an SSH key or certificate,
  and the other operations once approved with a signed command.
  This is the protection to rely on: access to Cumulocity is not enough to sign a command.
- `command-guard-score` scores the shell commands, to detect obfuscated or attacker-driven ones.
  This is a detector: harmful commands which look like ordinary administration are missed.

Both are [operation checks](../../design/decisions/0014-operation-checks.md):
the Cumulocity mapper runs them before it acts on an operation, and no workflow has to be modified.
They only work with a version of thin-edge.io which has the `c8y.operations.checks` setting.

See "Limits" below.

## How it works

| Program | Sees | Can block |
|--|--|--|
| `command-guard-signature` | every operation the mapper acts on, before it does | yes |
| `command-guard-score` | the shell commands, before they run | yes, if configured to |
| `command-guard watch`, fed with audit records of execve | what the commands start, e.g. a decoded payload | no |

The two checks are links to `/usr/bin/command-guard`, which looks at the name it is run with.
The mapper of the main device also checks the operations of the child devices and of the services.

Scoring is done before the command runs,
as by the time of an execve the shell has already expanded `$IFS`, quotes and variables,
and shell built-ins such as `echo x > /dev/tcp/...` never cause one.

Each command is normalized (`<IP_PUB>`, `<TMP>`, `<UUID>`...), then scored by a logistic regression
over hashed character n-grams and structural indicators, with INT8 weights.
The verdict is the highest of the model, of a short list of indicators which are always reported,
and of a lower threshold used for a command whose words have never been seen.

| Path | Content |
|--|--|
| `train/rules.py` | normalization rules, indicators and policy, exported into the model |
| `train/normalize.py` | normalization and features |
| `train/synth.py` | synthetic attacks and benign commands |
| `train/train.py` | training, evaluation, comparison and export |
| `device/` | the checks running on the device, in Rust |
| `device/install.sh` | installs the checks on a device, or stops using them |
| `config/roles.example.json` | an example of what each role can run |
| `client/sign-command.sh` | signs a command, on the computer of the user |
| `client/signing-page/` | signs a command in a browser, with a passkey or a security key |

## Train

```sh
cd train
uv venv && uv pip install -r requirements.txt
.venv/bin/python train.py --baseline my-device-commands.log
```

`--baseline` takes commands which are normal on your devices, one per line.
Without it, the model only knows synthetic commands and those of the thin-edge.io system tests.

## Install

```sh
(cd device && cargo test && cargo zigbuild --release --target aarch64-unknown-linux-musl)
```

Copy these files to one directory of the device:

- `command-guard`, the binary built above
- `model/model.bin` and `model/thresholds.json`
- `allowed_signers` and `roles.json`, as described below
- optionally `config.json`, see "Settings"
- `device/install.sh`

Then run this command as root on the main device, which restarts the Cumulocity mapper:

```sh
./install.sh .
```

The device now refuses the shell commands which are not signed,
including those of the *Shell* tab of Cumulocity.
A signed command with a high score only raises an alarm.
Every other operation is refused until it is approved.

Installing over the first version of command-guard, which modified the workflows, restores them.
Each cloud profile has its own list of checks.
To protect a profile, run the script again with `TEDGE_CLOUD_PROFILE` set to its name.

To stop using the checks:

```sh
./install.sh --uninstall
```

`/usr/bin/ssh-keygen` is needed on the device. The one of Dropbear does not verify signatures.

### Settings

The optional file `/etc/command-guard/config.json` changes the default settings:

| Setting | Default | Meaning |
|--|--|--|
| `accept` | `[]` | The operations accepted without a signature nor an approval, e.g. `["c8y_LogfileRequest"]` |
| `max_validity` | `3600` | The longest validity accepted for a signature, in seconds |
| `block` | `"never"` | The commands refused by `command-guard-score`: `"never"`, `"high"` or `"suspicious"` |

To only try the scoring, without any signature,
set `c8y.operations.checks` to `command-guard-score` alone, and restart the mapper.

A command whose text cannot be read raises an alarm, and is refused unless `block` is `"never"`.
This is the case of a command received as SmartREST.
If the model cannot be read, the commands are still accepted with `block` set to `"never"`,
and an alarm is raised.
Any other error of a check refuses the operation.

## Sign commands

Any SSH key can sign commands, whether its private key is in a file or in an ssh-agent.

The simplest is to trust the public key of a user for a role, here `cmd-admin`,
with this line in `/etc/command-guard/allowed_signers` on the device:

```text
cmd-admin namespaces="c8y-command" ssh-ed25519 AAAA...
```

With several users or devices, trust a CA instead.
The devices do not have to be updated when a user joins or leaves, as the certificates expire.

Create the CA, and keep its private key away from the devices and from Cumulocity.
An existing SSH user CA can be used too.

```sh
ssh-keygen -t ed25519 -f cmd-ca
```

Certify the key of a user for a role, here `cmd-admin` for 8 hours:

```sh
ssh-keygen -s cmd-ca -I alice@example.com -n cmd-admin -V +8h -O clear ~/.ssh/id_ed25519.pub
```

`-O clear` removes the permissions to open a terminal and so on, which are not needed to sign commands.
It also makes the signatures shorter.

On the device, trust the CA for signing commands and nothing else,
in `/etc/command-guard/allowed_signers`:

```text
cmd-* cert-authority,namespaces="c8y-command" ssh-ed25519 AAAA...
```

Tell which commands each role can run in `/etc/command-guard/roles.json`;
see `config/roles.example.json`.
`*` stands for any command, and `journalctl *` for `journalctl` with plain arguments,
so without any shell syntax.
Check that the options of such a command are harmless too.
Those of `journalctl` are not, as they can write a file or delete logs, so prefer exact commands.

Then sign a command and send it to the device, which prints its output once it has run:

```sh
client/sign-command.sh -k ~/.ssh/id_ed25519.pub -d "$DEVICE_ID" -s 'uptime'
```

This uses the current session of [go-c8y-cli](https://goc8ycli.netlify.app/), and `jq`.
Without `-s`, the text to send is printed instead, for instance to paste it in the *Shell* tab.
With a certificate, give `~/.ssh/id_ed25519-cert.pub` as the key.

To sign a script, give its file, or `-` for the standard input:

```sh
client/sign-command.sh -k ~/.ssh/id_ed25519.pub -d "$DEVICE_ID" -s -f script.sh
```

The device runs a script with its own shell, `/bin/sh` by default, even if the first line names another one.
A rule such as `journalctl *` never accepts a command of several lines, unlike `*`.

`-d` takes the external id of the device the operation is sent to, which can be a child device.

The signature is a comment at the end of the command.
The device runs the command along with this comment, which is thus found in its logs.
The comment has 116 characters for an Ed25519 key which is listed in `allowed_signers`.
It is longer for another type of key, and for a certificate, as it holds the whole of it: about 660 characters with `-O clear`.
It has about 340 characters for an `ed25519-sk` key, and 800 when signed in a browser.
It is valid for one execution, of this command, on this device, for 10 minutes unless told otherwise.
The device accepts at most one hour, see `max_validity`,
and needs a correct clock to check it.

### With a passkey or a security key

The private key then never leaves the computer, the phone or the security key (such as a YubiKey),
and each signature has to be confirmed by its user.
The device refuses the signature of a security key which was not touched.

In a browser, serve the signing page on your computer, and open <http://localhost:8765>:

```sh
python3 -m http.server 8765 --bind 127.0.0.1 --directory client/signing-page
```

1. Create a key. The browser asks where to keep it.
2. Add the line which is shown to `/etc/command-guard/allowed_signers` on the device.
3. Sign a command, and paste the result in the *Shell* tab of the device.

A key only works for the domain of the page it was created with, here `localhost`.
Any other page served on your computer can thus ask for a signature with this key.
To use the page for real, publish it with HTTPS on a domain which serves nothing else.
Never publish it on the Cumulocity tenant:
an attacker controlling the tenant could show a command and have another one signed.

Without a browser, `sign-command.sh` can use a key made by OpenSSH on a FIDO2 security key:

```sh
ssh-keygen -t ed25519-sk -f ~/.ssh/id_ed25519_sk
```

The `ssh-keygen` of macOS does not support security keys, so install the one of Homebrew (`brew install openssh`).
Such a key cannot be used by the signing page, nor the other way round.

The signing page has a test, which needs Node.js and Chrome:

```sh
(cd device && cargo build) && node --test client/signing-page/test.mjs
```

## Approve the other operations

These operations have no field for a signature, so they are approved beforehand:

1. Send the operation as usual, from Cumulocity.
   The device refuses it, and the failure reason gives the command which approves it, such as:

   ```sh
   command-guard approve c8y_SoftwareUpdate '{"device":"dev01","operation":{"c8y_SoftwareUpdate":[{"action":"install","name":"jq","url":"","version":"latest::apt"}]}}'
   ```

2. Read this command, as it holds everything the operation asks for.
   A file is only identified by its URL, so its content can still be replaced, see "Limits".
   Then sign it with `sign-command.sh`, and send it as a `c8y_Command` operation to the main device,
   even for an operation sent to a child device.
3. Send the first operation again. It is accepted once, within 15 minutes.

Always read the command before signing it: an attacker controlling the tenant can change what it shows.
The characters which are not ASCII are escaped, as some of them are invisible or look like another letter.
`sign-command.sh` refuses to sign an approval which still has any.
A remote access session is approved for a host and a port.
Each session needs its own approval, so choose the user of an SSH client explicitly:
one which tries another user after a failed login opens a second session.
A long command is cut in the failure reason.
It is then found in full in the text of the `operation_refused` event.
A log is approved for any period, as Cumulocity proposes another one for each request.

A role can be limited to approving some operations,
with a rule such as `command-guard approve c8y_SoftwareUpdate *`.

## Alarms

An event is raised for each refused operation, and for each suspicious command with a valid signature.
An alarm is raised along with it:

| Event | Alarm | Raised by |
|--|--|--|
| `operation_refused` | `operation_refused_<operation>` | the mapper, on the target of the operation |
| `suspicious_command` | `suspicious_command_major` or `suspicious_command_critical` | `command-guard-score`, on the main device |
| `command_not_scored` | `command_not_scored_major` | `command-guard-score`, on the main device, when the model cannot be read |

A command refused by `command-guard-signature` is not scored, as the first refusal stops the other checks.

Use the events to know what happened, and how many times.
Cumulocity keeps the text of the first alarm of a type until it is cleared,
and its count also increases when the mapper is restarted.

## Revoke and watch

To revoke certificates, install a key revocation list as `/etc/command-guard/revoked_keys`.

To also watch what the commands start, record execve with audit
and feed the records to the guard, for instance as an auditd plugin:

```sh
sudo auditctl -a always,exit -F arch=b64 -S execve,execveat
command-guard watch --format audit --publish
```

## Tune

Start with alerts only, for a few weeks.
Then propose thresholds from the commands which were run:

```sh
command-guard tune --fpr 0.01 < commands.log > thresholds.json
```

Review the commands it lists first: an attack in that log would raise the threshold.
A known command which keeps being reported can be added as is to `allow` in `thresholds.json`.

## Limits

- A stolen signing key defeats the signature.
  Use short-lived certificates, or keys held by a hardware token.
- The device checks that a security key was touched, but not that its PIN or a fingerprint was given.
  Revoke a security key which is lost.
- The attacks used for training and evaluation are synthetic or written by the author of the rules.
  Evaluate with real ones before relying on the figures.
- Only the first 32768 characters are scored. A longer command is always reported.
- Alarms go to the tenant which the attacker may control, and can be cleared there.
  Forward the log, written to the journal, to another system.
- Signed commands run as a user who can become root with `sudo tedge`.
  Once an attack has run, the guard itself can be disabled.
- An approval covers the URL of a file, but not what is downloaded from it.
  An attacker who controls the tenant can replace the files stored in it, and gets them installed.
  Only approve packages whose signature is verified by the package manager.
  For any other file, sign a script which downloads it, compares its SHA-256 digest and then installs it.
- A remote access session is approved for an address, and not for a person.
  Once approved, an attacker who controls the tenant can open it first,
  so the service behind this address must ask for a password or a key.
- `c8y-firmware-plugin` receives its operations without the mapper, so it cannot be used along with the checks.
- The signatures already used are recorded in `/var/tedge/command-guard`.
  This directory has to be on a persistent storage,
  or a signature can be used again after a restart, until it expires.
- Only the `text` of a `c8y_Command` is signed.
  This is all the built-in `c8y_Command.template` uses, but a customized one could use other fields.
- A signature or an approval is used up by the check.
  If the mapper stops right after, the operation is refused when it is received again,
  and has to be signed or approved again.

## Measurements

Taken in a container on an Apple Silicon Mac, so expect a slower device to take longer:

| | Median | Max |
|--|--|--|
| `command-guard-score`, for each command | 9 ms | 15 ms |
| `command-guard-signature`, for each signed command | 27 ms | 51 ms |
| Scoring only, for 1384 commands | 0.02 ms | 2.8 ms |
| Scoring only, for a command of 32 KiB | 26 ms | |

`watch` uses 3.3 MB of memory when idle, and 6.8 MB at most.
