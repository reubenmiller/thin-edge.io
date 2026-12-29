# Operation checks

* Date: __2026-12-28__
* Status: __Proposed__

## Background

Whoever controls a Cumulocity tenant controls its devices:
`c8y_Command` runs any shell command, and a software or configuration update is just as powerful.
A device has no way to tell an operation sent by its owner from one sent by an attacker.

A device can make this decision with a plugin, which requires an SSH signature for shell commands
and an approval for the other operations.
Without any support from thin-edge.io, such a plugin has to add a step to each workflow file on the device,
with these drawbacks:

- The agent no longer updates a modified workflow when it is upgraded.
- The operations added by other plugins are not checked.
- Remote access is not a workflow, so it needs a wrapper of its own.
- Each child device running its own agent has to be modified too.

## Decision

The Cumulocity mapper asks external programs, named *checks*, before it acts on an operation.
thin-edge.io provides the mechanism, which is disabled by default.
What is accepted is decided by the checks, which are installed as plugins.

```mermaid
flowchart LR
  c8y[Cumulocity] --> mapper[tedge-mapper-c8y]
  mapper -- operation --> checks[checks]
  checks -- accepted --> run[workflow or operation handler]
  checks -- refused --> failed[operation failed, event and alarm raised]
```

### Why the mapper

An attacker who controls the tenant reaches the device through the mapper.
All the operations it receives, as JSON or as SmartREST,
go through `check_or_convert_operation` in `converter.rs`.
A check there covers the built-in operations, those of other plugins, remote access,
and the operations of the child devices, without changing any workflow.

### Configuration

```sh
tedge config set c8y.operations.checks command-guard-signature,suspicious-command
```

- `c8y.operations.checks` lists the checks to run, in this order. It is empty by default.
  Each cloud profile has its own list, so a profile without any check is not protected.
- `c8y.operations.check_timeout` is the time given to each check, 30 seconds by default.
- The checks are executables installed in `/usr/share/tedge/operation-checks`,
  which only root can modify.

An operation is accepted when all the checks accept it.
The first check which refuses it stops the others.
A listed check which is missing refuses every operation,
so removing a plugin by mistake does not remove the protection.
The configuration must then be fixed on the device itself.

The mapper reads these settings when it starts, so it has to be restarted after a change.

### Contract of a check

A check is run once for each operation, by the user of the mapper. It reads this JSON on stdin:

```json
{
  "version": 1,
  "device": "dev01",
  "name": "c8y_Command",
  "operation": { "id": "1235", "c8y_Command": { "text": "uptime" } }
}
```

- `device` is the external id of the device or service the operation is sent to.
- `name` is the name of the operation.
- `operation` is the operation as received from Cumulocity.
  It is replaced by `smartrest`, the received line, for an operation received as SmartREST.

| Result | Meaning |
|--|--|
| Exit code 0 | The operation is accepted |
| Any other exit code, a signal or a timeout | The operation is refused |

The last line of stderr is the reason of a refusal.
The whole of stderr goes to the log of the mapper, except for a check which is killed by the timeout.
The operation is passed on stdin, as a value coming from the cloud must not be read as an option.
A check cannot modify an operation: what was checked is what is run.
An operation is refused if the operation files have changed meanwhile,
so that another one of its fragments would be handled.

### Behaviour of the mapper

- The checks run in their own task, so telemetry is not delayed by a slow one.
  The operations are checked one at a time, so they start in the order they were received.
- An operation the mapper ignores is not checked:
  another program can handle it, and would see it fail if a check refused it.
  An operation is ignored when its feature is disabled or when it matches no operation file.
- An operation is recorded as known before it is checked, so a duplicate is not checked twice.
  An operation received as SmartREST has no id.
  It is ignored while the same line is being checked, as Cumulocity sends the pending operations again
  each time the mapper reconnects.
- If the mapper stops during a check, the operation is still pending in Cumulocity.
  It is received and checked again when the mapper restarts.
- A refused operation is set to failed with the reason given by the check.
  The mapper also raises an `operation_refused` event and an `operation_refused_<name>` alarm
  on the device the operation was sent to, so a check does not have to.
  They are raised on the main device if the target is not registered.
  The event gives the whole reason. The alarm only gives its first 1000 bytes,
  as an attacker could otherwise prevent it from being sent with a large operation.
- The start of a refused operation is written to the log of the mapper,
  as an attacker who controls the tenant can delete the operation, its event and its alarm.
- `c8y-firmware-plugin` does not start when checks are configured, see "Limits".

## The plugins

There are two prototypes, which can be installed separately:

- `contrib/suspicious-command` scores the shell commands.
  It raises an alarm and accepts the command, unless it is configured to refuse it.
  It is easy to roll out, as it only runs on the device and nobody has to change how they send commands.
  But it only detects what looks suspicious.
- `contrib/command-guard` accepts the signed shell commands, and the other operations once approved.
  This is the protection to rely on, but everybody who sends operations needs a key.

The signature stays in the shell command, where it is a comment.
An approval covers the device and the operation as Cumulocity sends it,
except for the fields which differ each time, such as `id` and `creationTime`.
It is given by a signed shell command sent to the main device.

## Verifying signatures with `tedge`

An approval covers the URL of a file, but not its content.
An attacker who controls the tenant can thus replace a package after its approval.
So `tedge` verifies who signed a file, for two uses:

- The agent and `c8y-firmware-plugin` refuse the files which are not signed, if they are configured to.
- `tedge verify` does the same for any other file, in a workflow or a plugin.

No signature is required by default.
A signature answers the question "who approved this?".
It does not tell whether a file or a command looks harmful, which is the role of the scoring.

### The command

```sh
tedge verify --purpose software --signature jq.deb.sig jq.deb
```

| Result | Meaning |
|--|--|
| Exit code 0 | The signature is valid. The name of the signer is written on stdout. |
| Exit code 1 | The file is refused, for the reason written on stderr |
| Exit code 2 | The command line is invalid |

The command fails if the signature or the trusted keys cannot be read, or if `ssh-keygen` is missing.
The file is read as a stream, so its size does not matter for the memory.

The signature is in a file, in the URL of the file with `--url`, or at the end of the file itself with `--attached`.
The latter suits a file which is sent alone, such as the model of `suspicious-command`.

With `--if-required`, any file is accepted unless the device requires a signature for this purpose.
So the same workflow can be used by all the devices.

A file is signed with OpenSSH alone, for instance by the job which builds a package:

```sh
ssh-keygen -Y sign -n tedge-software -f ~/.ssh/id_ed25519 jq.deb
```

**The purpose is part of the signature**, as it gives the namespace of OpenSSH: `tedge-software` here.
A signature made for a configuration file is therefore not valid for a package.
A purpose is made of lowercase letters, digits and dashes, and a plugin can define its own.
The namespace of the commands is `c8y-command`.
It does not start with `tedge-`, so the signature of a file is never valid for a command, nor the other way round.

### Trusted keys

The trusted keys are in `/etc/tedge-trust/allowed_signers`, in the format of OpenSSH.
Each line tells what a key can sign:

```text
package-ci namespaces="tedge-software" ssh-ed25519 AAAA...
alice namespaces="tedge-config,c8y-command" ssh-ed25519 AAAA...
```

- A line without `namespaces` is an error, as OpenSSH would trust its key for everything.
- The optional file `revoked_keys` of the same directory lists the revoked keys.
- The directory belongs to root. It is not in `/etc/tedge`, which belongs to the user `tedge`.
  Its path is not a setting, as this user can modify the settings.
- A signature made with a security key is refused if the key was not touched, as for a command.

A certificate is only valid for a time, and OpenSSH checks it when the file is verified, not when it was signed.
The short-lived certificates which suit the commands would make a package unusable after a few hours.
So files are signed with a listed key, or with a certificate valid for as long as the file is used.

### Files of an operation

An operation only gives the URL of a file, so the signature is added to this URL, after a `#`:

```text
https://example.com/jq.deb#sshsig=U1NIU0lH...
```

- This part of a URL is never sent to the server, so any server can be used, including Cumulocity.
- The mapper already keeps it when it replaces the address of Cumulocity by the one of its local proxy.
- An approval covers the whole URL.
  It then also covers the content of the file, provided that the device requires a signature.
- The signature has about 250 characters for an Ed25519 key.
  It is encoded in base64url, as a `+` can be read as a space in a URL.

The script which publishes a file signs it, uploads it, and registers this URL in Cumulocity.
A file uploaded from the user interface of Cumulocity has no signature.

The setting `signature.required` lists the kinds of files for which a signature is needed.
It is empty by default, and each device running an agent has its own.

```sh
tedge config set signature.required software,config,firmware
```

| Purpose | Verified by | When |
|--|--|--|
| `software` | the agent | after the download of a module, before its plugin installs it |
| `config` | the agent | after the download of a configuration, and before its plugin is run |
| `firmware` | the agent | after the `download` action of a `firmware_update` workflow |
| `firmware` | `c8y-firmware-plugin` | before a child device is given the URL of the file, even if it was already downloaded |
| any other one | a workflow or a plugin, which runs `tedge verify` | before the file is used |

A file whose signature is missing or invalid is removed, and the operation fails with this reason.
Any other value is an error in `signature.required`, as nothing would be verified for it.

For a configuration and a firmware, the signature is read from `remoteUrl`.
The agent of a child device downloads the file from the main device, whose URL has no signature.

A software module without a URL is accepted, as the agent has no file to verify.
Its plugin gets it from elsewhere, such as a package repository, and is the one which has to verify it.
So is the file downloaded by the script of a workflow, instead of the `download` action.

### Where the code goes

The crate `tedge_signature` holds what is common: reading `allowed_signers`, running `ssh-keygen`,
and checking that a security key was touched.
It is used by `tedge verify`, the agent and `c8y-firmware-plugin`.
`ssh-keygen` is only needed on a device which verifies signatures.

`command-guard-signature` stays a separate plugin.
It adds what a file does not need: the expiry, the single use, the roles and the approvals.
It could become a component of the multi-call binary, as `tedge run tedge-operation-guard`.
This component would not be a subcommand of `tedge-shell-plugin`,
which is run by the agent once a shell command has been accepted.
The check is run by the mapper, before that, and for all the operations including those of child devices.

`suspicious-command` stays a separate plugin too, see "Alternatives".

### What a signature does not tell

- **Whether the file is the right one now.** The signature of a file never expires,
  and holds neither its version nor a device.
  An attacker can have an older version installed, or another signed package.
  The operation itself still has to be accepted by a check.
- **Whether an operation without a file is legitimate**, such as the removal of a package.
- **Whether the file is harmless.** Its author is trusted for that.

## Using another model

There are two ways, depending on how different the model is:

| Need | What to do |
|--|--|
| Learn what is normal on your devices, or add rules | Train the model of suspicious-command with `train.py`, and install the new `model.bin` |
| Use another kind of model, or ask a remote service | Write a check, and list it instead of `suspicious-command`, or along with it |

A check can be as small as this one, where `my-model` stands for any program:

```sh
#!/bin/sh
# Accepts the operations which are not shell commands
operation=$(cat)
name=$(printf '%s' "$operation" | jq -r .name) || exit 1
[ "$name" = c8y_Command ] || exit 0
text=$(printf '%s' "$operation" | jq -er '.operation.c8y_Command.text | strings') ||
    { echo "The command cannot be read" >&2; exit 1; }
printf '%s' "$text" | my-model || { echo "Refused by my-model" >&2; exit 1; }
```

It refuses a command it cannot read, such as one received as SmartREST or whose text is not a string,
as the device might still run it.

A model of suspicious-command is a single file, which holds its version, rules, weights and thresholds.
It replaces the one built into the program, from the next command on.
If it cannot be used, the built-in one is used and an alarm is raised.
So the model can be updated often, without updating the program and without a time when nothing is detected.

### Why not LightGBM or a random forest

They were trained on the same data and features as the current logistic regression, with `train.py --compare`.
The thresholds allow the same rate of false positives on the training data, for commands and for scripts.

| Commands reported | Logistic regression | LightGBM | Random forest |
|--|--|--|--|
| Linux attacks using a technique not seen in training | 64% | 56% | 52% |
| macOS attacks using a technique not seen in training | 58% | 44% | 45% |
| Windows attacks using a technique not seen in training | 82% | 79% | 66% |
| GTFOBins (Linux) | 58% | 61% | 52% |
| LOLBAS (Windows) | 45% | 45% | 18% |
| LOOBins (macOS) | 26% | 23% | 14% |
| 702 commands of the documentation (false positives) | 1.6% | 3.1% | 1.7% |
| 309 scripts of Debian (false positives) | 20% | 13% | 13% |
| 405 scripts of macOS (false positives) | 21% | 11% | 8% |

The logistic regression finds more attacks, and the trees make fewer mistakes on scripts.
The training data matters more than the kind of model.
With only synthetic attacks, the same logistic regression reported 41% of GTFOBins, 3% of LOOBins and 2% of LOLBAS.
It is kept as it is a table of weights, which needs no library on the device.
The comparison is worth repeating once there are enough commands from real devices.

## Updating the model

A new model is installed by hand, or sent as a configuration file.
An attacker who controls the tenant could send one which reports nothing.
So `suspicious-command` can be configured to only use a signed model, which it verifies with `tedge verify`.
The signature is at the end of the file, as Cumulocity sends the model as a single file.
Otherwise the built-in model is used, and an alarm is raised.

The rest of this section is a plan.

A model has to follow what is normal on the devices, but learning automatically has two risks.
An attacker who can send commands can teach the model that they are normal.
And if the devices accept any model sent from Cumulocity,
the attacker the model has to detect can replace it.

The models will therefore not be trained on the devices, and each new model has to be signed:

1. **Collect.** A device reports the commands it was asked to run, with their score.
   Secrets are removed first, and this is disabled by default.
   Only the commands with a valid signature are used as harmless examples.
   The other ones are reviewed by a person before being used.
2. **Train.** A scheduled job outside of Cumulocity trains a model with `train.py --baseline`,
   after fetching the latest attacks of the open source projects with `sources.py --latest`.
   The model is rejected if it is worse than the current one on commands never used for training,
   which include the handwritten attacks.
3. **Sign.** The job signs the model and its version, with a key which is not stored in Cumulocity.
4. **Deploy.** Cumulocity sends the model as a configuration file, first to a few devices.
   `suspicious-command` verifies its signature.
   It does not refuse an older signed model yet, which an attacker could send again.
5. **Compare.** The new model first runs next to the current one, without raising alarms.
   It replaces it if it does not report many more commands.

Even with these precautions, a model only detects what looks suspicious.
Blocking is the role of the signature.

suspicious-command does not load models of other formats, such as ONNX.
This would add a large dependency to run models which a check can run with the runtime of its choice.

## Alternatives

- **The scoring built in.** The size is not a problem:
  it adds about 100 KB of code and a model of 79 KB to a binary of 17 MB.
  But a model needs tuning for each fleet, and changes more often than thin-edge.io.
- **A generic command to find suspicious files.** The model only knows shell commands.
  It reports few of the other files of this repository, but does not find what is harmful in them either:
  a `sudoers` file giving all the rights is not reported.
- **A file with the signature next to each file**, such as `jq.deb.sig`.
  A file stored in Cumulocity has a URL made of an id, so the URL of its signature cannot be derived from it.
- **A digest in the URL, without any signature.** It would be enough along with an approval,
  but each installation would need one. With a signature, a device can accept all the packages of a build job.
- **A hook in the agent.** It would work for any cloud, but would miss remote access,
  and would have to be configured on each child device.
- **Only a plugin**, which modifies the workflows. It has the drawbacks listed in the background.

## Limits

- Only Cumulocity is covered. Another mapper can use the same contract.
- A program or a flow which subscribes to the Cumulocity topics of the local broker by itself is not covered.
  This is the case of `c8y-firmware-plugin`, which updates the firmware of child devices
  using the legacy protocol. It therefore does not start when checks are configured.
  It has to be restarted if it was already running.
- A custom bridge rule can map a topic of Cumulocity to any local topic, including those of the commands.
  Such a command is not received by the mapper, so it is not checked.
- The status of an operation received as SmartREST can be set on another one.
  Cumulocity then only knows the name of the refused operation, and fails the oldest one being executed.
  The event and the alarm are right.
- The events and the alarms go to the tenant which the attacker may control, and can be cleared there.
  The log of the mapper has to be forwarded to another system.
- A client of the local broker can publish a command directly. Access to the broker has to be restricted.
- A check is not a sandbox: once accepted, an operation can disable the checks.
