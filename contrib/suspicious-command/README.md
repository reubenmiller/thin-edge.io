# suspicious-command (prototype)

Raises an alarm when a device receives a shell command which looks obfuscated or written by an attacker.
It only runs on the device: nothing has to be signed, and the commands are sent as usual.

It is an [operation check](../../design/decisions/0014-operation-checks.md):
the Cumulocity mapper runs it before it acts on an operation, and no workflow has to be modified.
It only works with a version of thin-edge.io which has the `c8y.operations.checks` setting.

This is a detector: harmful commands which look like ordinary administration are missed.
To prevent an attacker from running commands, use [command-guard](../command-guard).

## How it works

| Program | Sees | Can block |
|--|--|--|
| `suspicious-command` | the shell commands, before they run | yes, if configured to |
| `suspicious-command watch`, fed with audit records of execve | what the commands start, e.g. a decoded payload | no |

Each command is normalized (`<IP_PUB>`, `<TMP>`, `<UUID>`...), then scored by a logistic regression
over hashed character n-grams and structural indicators, with INT8 weights.
A script is scored in parts, without its comments,
and needs a higher score to be reported as it has more parts which can look unusual.
Some indicators are always reported, whatever the score, such as a change of `authorized_keys`.
The alarm names the indicators which were found.

The model knows commands for Linux, macOS and Windows.
The program and its installer were only tried on Linux.

Scoring is done before the command runs,
as by the time of an execve the shell has already expanded `$IFS`, quotes and variables,
and shell built-ins such as `echo x > /dev/tcp/...` never cause one.

| Path | Content |
|--|--|
| `model/model.bin` | the default model, which is built into the program |
| `train/rules.py` | normalization rules and indicators, exported into the model |
| `train/normalize.py` | normalization and features |
| `train/synth.py` | synthetic attacks and benign commands |
| `train/sources.py`, `train/sources.json` | attacks and benign commands of open source projects, and their versions |
| `train/train.py` | training, evaluation, comparison and export |
| `device/` | the check running on the device, in Rust |
| `device/install.sh` | installs the check on a device, or stops using it |

## Install

```sh
(cd device && cargo test && cargo zigbuild --release --target aarch64-unknown-linux-musl)
```

Copy the binary `suspicious-command` and `device/install.sh` to one directory of the device.
Then run this command as root on the main device, which restarts the Cumulocity mapper:

```sh
./install.sh .
```

To stop using it, run `./install.sh --uninstall`.

Each cloud profile has its own list of checks.
To watch a profile, run the script again with `TEDGE_CLOUD_PROFILE` set to its name.

### Settings

The optional file `/etc/suspicious-command/config.json` changes the default settings:

| Setting | Default | Meaning |
|--|--|--|
| `block` | `"never"` | The commands which are refused: `"never"`, `"high"` or `"suspicious"` |
| `allow` | `[]` | The commands which are never reported, compared as a whole |
| `require_signed_model` | `false` | Only use a new model if it is signed, see "Only accept signed models" |
| `tedge` | `"/usr/bin/tedge"` | The program which verifies the signature of a model |

A command whose text cannot be read raises an alarm, and is refused unless `block` is `"never"`.
This is the case of a command received as SmartREST.
An invalid `config.json` refuses all the operations, as the check cannot tell what it has to block.

## Alarms

| Event | Alarm | Meaning |
|--|--|--|
| `suspicious_command` | `suspicious_command_major` or `suspicious_command_critical` | A suspicious command was received |
| `model_not_used` | `model_not_used_major` | The model of the device is invalid or not signed as required, so the built-in one is used |

Both are raised on the main device.
Use the events to know what happened, and how many times.
Cumulocity keeps the text of the first alarm of a type until it is cleared.

A command refused by another check, such as `command-guard-signature`, is not scored.

## Update the model

A model is a single file, which holds its version, its rules, its weights and its thresholds.
So a new model can detect new techniques without any update of the program.

To replace the built-in model, write the new one to `/etc/suspicious-command/model.bin`.
It is used from the next command on, without any restart.
To go back to the built-in model, remove this file.

- A model which is truncated, or made for another version of the program, is not used.
  The built-in one is used instead, and an alarm is raised.
- Each alert gives the version of the model. `suspicious-command model` prints the one in use.

To deploy a model from Cumulocity as a configuration file,
add this to `/etc/tedge/plugins/tedge-configuration-plugin.toml`:

```toml
[[files]]
path = "/etc/suspicious-command/model.bin"
type = "suspicious-command-model"
```

An attacker controlling the tenant can then send a model which reports nothing.
To prevent this, only accept signed models.

### Only accept signed models

This is optional, and needs a version of thin-edge.io with the command `tedge verify`.

Sign the model with an SSH key, and add the signature to the end of the file:

```sh
ssh-keygen -Y sign -n tedge-suspicious-command-model -f ~/.ssh/id_ed25519 model.bin
cat model.bin model.bin.sig > signed/model.bin
```

On the device, trust this key in `/etc/tedge-trust/allowed_signers`, a file which only root can modify:

```text
model-ci namespaces="tedge-suspicious-command-model" ssh-ed25519 AAAA...
```

Then add this to `/etc/suspicious-command/config.json`:

```json
{ "require_signed_model": true }
```

Another model is no longer used: the built-in one is used instead, and an alarm is raised.
The built-in model needs no signature.

- Do not let Cumulocity update `config.json` nor `thresholds.json`, which are not signed and can disable the detection.
- An older signed model is still accepted. Each alert gives the version of the model which was used.

### Train a model

```sh
cd train
uv venv && uv pip install -r requirements.txt
.venv/bin/python sources.py --latest
.venv/bin/python train.py --out new --baseline my-device-commands.log --scripts my-scripts
```

`sources.py --latest` fetches the latest version of the open source projects listed below, and records it.
Without `--latest`, it fetches the versions used for the default model.

`--baseline` takes commands which are normal on your devices, one per line,
and `--scripts` a directory of normal shell scripts.
Without them, the model only knows synthetic commands,
and those of the open source projects and of this repository.

To know how a model does on scripts it was not trained with, use `--test-scripts`.
Always compare it with the previous model before deploying it.

### Where the training data comes from

| Project | Used for | License |
|--|--|--|
| [Atomic Red Team](https://github.com/redcanaryco/atomic-red-team) | attacks, for the three systems | MIT |
| [Stockpile](https://github.com/mitre/stockpile), the plugin of MITRE Caldera | attacks, for the three systems | Apache-2.0 |
| [tldr pages](https://github.com/tldr-pages/tldr) | harmless commands, for the three systems | CC BY 4.0 |
| [GitHub Actions runner images](https://github.com/actions/runner-images) | harmless scripts, for the three systems | MIT |
| [GTFOBins](https://github.com/GTFOBins/GTFOBins.github.io), [LOLBAS](https://github.com/LOLBAS-Project/LOLBAS), [LOOBins](https://github.com/infosecB/LOOBins) | tests only | GPL-3.0 |
| [PowerShell](https://github.com/PowerShell/PowerShell) | tests only | MIT |

Nothing which is fetched is run, nor copied into this repository.
The procedures which only look around, such as `uname -a`, are left out as an administrator runs them too.

The [attack data of Splunk](https://github.com/splunk/attack_data) are logs of attacks, mostly those of Atomic Red Team.
They also hold the normal activity of the machine without telling them apart, so they are not used for training.
The [data of MITRE ATT&CK](https://attack.mitre.org/resources/attack-data-and-tools/) describe techniques, and are not lists of commands.

### Tune the thresholds

The thresholds of the model can be replaced on a device, given the commands which were run on it:

```sh
suspicious-command tune --fpr 0.01 < commands.log > thresholds.json
```

Short commands and long scripts have their own thresholds.
Those of a kind with too few examples are not changed.
Review the commands it lists first: an attack in that log would raise the threshold.
Then copy the file to `/etc/suspicious-command/thresholds.json`.
It is ignored once the model is updated, as the scores of two models cannot be compared.

## Watch what the commands start

Record execve with audit, and feed the records to the program, for instance as an auditd plugin:

```sh
sudo auditctl -a always,exit -F arch=b64 -S execve,execveat
suspicious-command watch --format audit --publish
```

## Measurements

The default model was tested on attacks and commands which were not used to train it.
The first column is for any alarm, the second one for critical alarms only:

| Attacks reported | Number | Any alarm | Critical |
|--|--|--|--|
| Handwritten, for Linux | 44 | 86% | 80% |
| GTFOBins (Linux) | 350 | 58% | 16% |
| LOLBAS (Windows) | 474 | 45% | 12% |
| LOOBins (macOS) | 279 | 26% | 6% |

| Harmless commands reported (false alarms) | Number | Any alarm | Critical |
|--|--|--|--|
| Commands of the thin-edge.io documentation | 702 | 1.6% | 0.3% |
| Examples of tldr for Linux | 3555 | 1.2% | 0.3% |
| Examples of tldr for Windows | 247 | 5% | 0% |
| Examples of tldr for macOS | 233 | 6% | 2% |
| Scripts of a Debian image | 309 | 20% | 5% |
| Scripts of macOS and Homebrew | 405 | 21% | 6% |
| Scripts of PowerShell | 21 | 14% | 0% |

GTFOBins, LOLBAS and LOOBins list how harmless programs can be misused.
Many of these commands are the same as normal ones, so they cannot all be reported.

The attacks of the training data were also tested, with a model which had not seen their technique:
64% are reported for Linux, 58% for macOS and 82% for Windows.

In a container on an Apple Silicon Mac, a check takes 19 ms (median) and 28 ms at most.
Scoring a command of 32 KiB takes 23 ms.
Expect a slower device to take longer.

## Limits

- Many attacks are missed, see "Measurements". The absence of an alarm does not mean that a command is harmless.
- The attacks used for training are synthetic, or were written to test security products.
  Evaluate the model with real ones before relying on the figures.
- About one long script out of five raises an alarm by mistake.
  Add those you use to `allow`, or to the training data.
- Only the first 32768 characters are scored. A longer command is always reported.
- Alarms go to the tenant which the attacker may control, and can be cleared there.
  Forward the log, written to the journal, to another system.
- Commands run as a user who can become root with `sudo tedge`.
  Once an attack has run, the detection itself can be disabled.
