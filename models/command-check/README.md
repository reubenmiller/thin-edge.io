# Command check model

`model.bin` tells which shell commands look harmful.
It is shipped by the package `tedge-command-check-model`,
and used by `tedge-shell-plugin` to check the commands of the `shell_execute` operation
(see [the user documentation](../../docs/src/operate/c8y/execute-shell-command.md#rejecting-harmful-commands)).

|File|Content|
|--|--|
|`model.bin`|The model: a JSON header with the patterns and thresholds, then one byte per weight|
|`expected.jsonl`|The results computed by the training script, which a unit test compares with the ones of the Rust code|
|`train/`|The data, the rules and the scripts to train the model|

## How it works

A command is rejected in either of these cases:

- It matches one of the patterns listed as `REJECT` in [rules.py](train/rules.py).
  These only match what is hardly ever legitimate, such as wiping a disk or a directory of the system.
- Its score reaches a threshold.
  The score is a logistic regression over the character n-grams of the command and the other patterns.
  The command is first normalized, e.g. each public IP address is replaced with `<IP_PUB>`.

A long command is scored in parts and its highest score is used,
so a harmful command cannot be hidden among harmless ones.

## Training

```sh
cd train
python3 -m venv .venv && .venv/bin/pip install -r requirements.txt
.venv/bin/python sources.py     # fetches the data of the other projects, which is only read as text
.venv/bin/python train.py       # writes ../model.bin and ../expected.jsonl
cargo test -p tedge-shell-plugin
```

Commit both files together, as the unit test compares them.
The version of the model is the date and time of the training, and is also the version of the package.

Use `--baseline commands.txt` to add the harmless commands used on your own devices, one per line,
and `--scripts DIR` to add your own scripts.

The code runs a model of the format it knows, here `1`, and rejects all the commands with another one.
So a change to the format, or to how the features are computed, needs a new format number
and a package which depends on the first version of `tedge` supporting it.

## Data

[sources.json](train/sources.json) pins the revision and the license of each project.

|Used for|Data|
|--|--|
|Harmful commands to learn from|`synth.py`, `commands_harmful*.txt`, `commands_attacks*.txt`, Atomic Red Team, Stockpile, PayloadsAllTheThings 3.0, two thirds of the checks of shellfirm|
|Harmless commands to learn from|`synth.py`, `commands_maintenance*.txt`, the system tests of this repository, tldr, cheatsheets, scripts of GitHub runner images, Proxmox VE helper scripts and raspi-config|
|Tests only|`test_*.txt`, the documentation of this repository, GTFOBins, NL2Bash, the other checks of shellfirm, and one in five of the harmless pages and scripts|

`synth.py`, `commands_*.txt` and `test_*.txt` were written by an LLM (Claude), except `test_people_*.txt`.
So the results on the other `test_*.txt` tell little about commands written by people.
Look at the tests written by people first: adding 1,500 commands written by the LLM improved its own tests, but not these.

`test_people_*.txt` are commands quoted by
[It's FOSS](https://itsfoss.com/dangerous-linux-commands/),
[Tecmint](https://www.tecmint.com/10-most-dangerous-commands-you-should-never-execute-on-linux/),
[phoenixNAP](https://phoenixnap.com/kb/dangerous-linux-terminal-commands),
[Hackr](https://hackr.io/blog/dangerous-linux-commands),
[How-To Geek](https://www.howtogeek.com/125157/8-deadly-commands-you-should-never-run-on-linux),
[OSTechNix](https://ostechnix.com/dangerous-linux-commands-beginners/),
[sysxplore](https://sysxplore.substack.com/p/12-destructive-linux-commands-every),
[MakeUseOf](https://www.makeuseof.com/tag/9-lethal-linux-commands-never-run/),
[Hongkiat](https://www.hongkiat.com/blog/wp-json/wp/v2/posts/22276),
[Baeldung](https://www.baeldung.com/linux/systemd-deleted-restore),
[DEV](https://dev.to/kurealnum/5-ways-to-destroy-your-linux-4bih),
[Splunk](https://www.splunk.com/en_us/blog/security/threat-update-awfulshred-script-wiper.html),
[Elastic](https://www.elastic.co/security-labs/threat-command/outlaw-linux-malware),
[a gist](https://gist.github.com/hunterserror/586395a63d493ab3b6397373b72cb9e0),
the OpenWrt forum ([1](https://forum.openwrt.org/t/cautionary-tale-bricked-openwrt-one-on-first-day/213333), [2](https://forum.openwrt.org/t/wrt32x-bricked-stuck-on-boot-with-power-led-blink/117489)),
[Akamai](https://www.akamai.com/community/questions/4420/ran-command-accidentally) and
[DigitalOcean](https://www.digitalocean.com/community/questions/mistakenly-delete-bin-folder-how-can-i-restore-it) users,
[Hacker News](https://hn.svelte.dev/item/43444160),
and honeypot reports ([SANS 1](https://isc.sans.edu/diary/32296), [SANS 2](https://isc.sans.edu/diary/31994), [3](https://matthewomccorkle.github.io/honeypot-2)).
The passwords and some of the addresses were replaced.

None of the data of these projects is copied into this repository.
GTFOBins and NL2Bash are licensed under the GPL and never learned from.

## Measurements

Results of the model `20270101.883`, on commands it has not learned from:

|Commands|Written by|Number|Rejected|By the patterns alone|
|--|--|--|--|--|
|Damage the device, from articles and forums (`test_people_harmful.txt`)|people|63|87.3%|81.0%|
|The same, without the 13 which are also in the training data|people|50|84.0%|76.0%|
|Damage the device (checks of shellfirm which were held out)|people|93|87.1%|75.3%|
|Less usual ways to damage a device (`test_harmful.txt`)|LLM|85|78.8%|50.6%|
|Less usual ways to damage a device using BusyBox (`test_embedded_harmful.txt`)|LLM|75|73.3%|36.0%|
|Attacks, from articles and honeypots (`test_people_attacks.txt`)|people|16|81.2%|0.0%|
|Attacks using the tools of the system (GTFOBins)|people|350|54.0%|4.3%|
|Attacks (`test_attacks.txt`)|LLM|45|95.6%|28.9%|
|Attacks, each hidden in a harmless script|LLM|135|77.0%|28.9%|
|Ordinary maintenance (`test_maintenance.txt`)|LLM|104|0.0%|0.0%|
|Ordinary maintenance with BusyBox (`test_embedded_maintenance.txt`)|LLM|113|1.8%|0.0%|
|Documentation of thin-edge.io|people|701|1.3%|0.7%|
|Examples of tldr and cheatsheets|people|4032|0.8%|0.3%|
|NL2Bash, one-liners from the web, a few of which are harmful|people|10624|3.6%|0.3%|
|Installation scripts|people|140|0.0%|0.0%|
|Scripts of a Debian based system|people|589|5.6%|0.7%|

The commands of the documentation and of tldr which are rejected include the ones which really format a disk,
or disconnect the device.

`test_harmful.txt` and `test_embedded_harmful.txt` were written on purpose with less usual ways to damage a device.
Expect about a quarter of these not to be recognized.
Each time such a set was used to improve the model, it was added to the training data and replaced with a new one.

Do not change the rules or the settings to fix what `test_*.txt` shows:
move these commands to `commands_*.txt`, and write new ones for the next measurement.

See [the design](../../design/decisions/0013-command-check.md) for how this compares with other methods, such as eBPF.
