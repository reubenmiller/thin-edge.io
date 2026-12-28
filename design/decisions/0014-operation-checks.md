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
tedge config set c8y.operations.checks command-guard-signature,command-guard-score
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

## The command-guard plugin

`contrib/command-guard` is a prototype of a plugin, with two independent checks:

- `command-guard-signature` accepts the signed shell commands, and the other operations once approved.
- `command-guard-score` scores the shell commands.
  It raises an alarm and accepts the command, unless it is configured to refuse it.

The signature stays in the shell command, where it is a comment.
An approval covers the device and the operation as Cumulocity sends it,
except for the fields which differ each time, such as `id` and `creationTime`.
It is given by a signed shell command sent to the main device.

## Using another model

There are two ways, depending on how different the model is:

| Need | What to do |
|--|--|
| Learn what is normal on your devices, or add rules | Train the model of command-guard with `train.py --baseline`, and install the new `model.bin` and `thresholds.json` |
| Use another kind of model, or ask a remote service | Write a check, and list it instead of `command-guard-score`, or along with it |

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

As the signature check is a separate one, it is kept when the scoring is replaced.

### Why not LightGBM or a random forest

They were trained on the same character and token features as the current logistic regression,
with `train.py --compare`, for three seeds.
The thresholds allow 1% of false positives on commands which were not used for the training.

| Commands reported | Logistic regression | LightGBM | Random forest |
|--|--|--|--|
| Attacks using a technique not seen in training | 74–80% | 65–73% | 67–74% |
| 44 handwritten attacks | 82% | 77–82% | 68–70% |
| 698 commands of the documentation (false positives) | 1.3% | 2.6–4.0% | 1.7–2.3% |
| 20 long harmless commands (false positives) | 5–30% | 100% | 100% |

As they report every long command, the trees seem to learn how the synthetic examples differ,
such as by their length, rather than what makes a command dangerous.
Better training data is therefore more useful than another kind of model.
The comparison is worth repeating once there are enough commands from real devices.

## Updating the model

This is a plan, and nothing of it is implemented.
For now, a new model is installed by hand, or as a configuration file once approved.

A model has to follow what is normal on the devices, but learning automatically has two risks.
An attacker who can send commands can teach the model that they are normal.
And if the devices accept any model sent from Cumulocity,
the attacker the model has to detect can replace it.

The models will therefore not be trained on the devices, and each new model will be signed:

1. **Collect.** A device reports the commands it was asked to run, with their score.
   Secrets are removed first, and this is disabled by default.
   Only the commands with a valid signature are used as harmless examples.
   The other ones are reviewed by a person before being used.
2. **Train.** A scheduled job outside of Cumulocity trains a model with `train.py --baseline`.
   The model is rejected if it is worse than the current one on commands never used for training,
   which include the handwritten attacks.
3. **Sign.** The job signs the model and its version, with a key which is not stored in Cumulocity.
4. **Deploy.** Cumulocity sends the model as a configuration file, first to a few devices.
   No approval will be needed for this file, as `command-guard-score` will verify its signature.
   It will keep the current model if the signature is invalid or if the version is older.
5. **Compare.** The new model first runs next to the current one, without raising alarms.
   It replaces it if it does not report many more commands.

Even with these precautions, a model only detects what looks suspicious.
Blocking is the role of the signature.

command-guard does not load models of other formats, such as ONNX.
This would add a large dependency to run models which a check can run with the runtime of its choice.

## Alternatives

- **Everything built in.** The size is not a problem: the code of the prototype takes about 50 KB.
  But signatures need a CA, roles and `ssh-keygen`,
  and a model needs tuning for each fleet and changes more often than thin-edge.io.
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
