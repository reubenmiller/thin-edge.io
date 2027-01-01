# Checking shell commands before running them

* Date: __2027-01-01__
* Status: __Proposed__

## Background

A cloud user can run any shell command on a device with the `shell_execute` operation
(`c8y_Command` in Cumulocity).
A mistake, or an attacker using a stolen account, can then damage the device or make it unreachable,
possibly on a whole fleet at once.

The goal is the smallest solution which protects a device from such commands, with these constraints:

* It must run on small embedded Linux devices.
  These often use BusyBox, a vendor kernel which cannot be changed, and a 32-bit ARM or MIPS processor.
* What is recognized as harmful must be updated with the usual software packages,
  independently of the thin-edge.io release.
* A rejected command must be reported to the cloud with the reason.

## Decision

The text of the command is checked right before it is run, by `tedge-shell-plugin`, which is part of the `tedge` binary.
The patterns and the weights come from a model file, in a package of its own.
No model, no check.
The code can also be left out of a build for a very constrained device, with the Cargo feature `command-check`, which is on by default.

See [the model](../../models/command-check/README.md) for how it works and how it is trained.

## Comparison with other methods

### Methods looking at the text of the command

All of them were measured on the same commands, none of which was used to train the model.
The figures are the share of commands rejected.
Most of these commands were written by an LLM. The model description also has the results on commands written by people.

|Method|Damage|Damage, BusyBox|Attacks|Harmless maintenance|Harmless, BusyBox|Harmless, documentation|
|--|--|--|--|--|--|--|
|A few well-known patterns (`rm -rf /`, `mkfs`, `dd of=/dev/`, fork bomb, ...)|4.7%|5.3%|8.9%|0.0%|0.0%|3.0%|
|Blocking program names (`rm`, `dd`, `reboot`, `nc`, ...)|32.9%|33.3%|22.2%|8.7%|9.7%|2.9%|
|The patterns of the model, without its score|50.6%|36.0%|28.9%|0.0%|0.0%|0.7%|
|**The patterns and the score (this decision)**|**78.8%**|**73.3%**|**95.6%**|**0.0%**|**1.8%**|**1.3%**|
|Only allowing the exact commands known to be harmless|100%|100%|100%|94.2%|99.1%|92.9%|

* A list of patterns alone misses most attacks, because these can be written in many ways.
* Blocking programs rejects more harmless commands and still misses more than half of the harmful ones.
* An allow list is the strongest method when a device only ever needs a few fixed commands.
  A [custom operation](../../docs/src/references/agent/operation-workflow.md) is then a better fit than a free text command.

### Methods enforced by the kernel

These look at what a command does rather than at how it is written.
So they can also stop what the text check cannot see, such as a command hidden with base64 or in a downloaded script.

|Method|Needs|On small devices|
|--|--|--|
|eBPF, watching which programs are started|Kernel with BPF tracing|Can miss BusyBox commands, which may run inside the shell without starting a program. It reports, rather than prevents|
|eBPF, denying actions (BPF LSM)|Kernel 5.7 on x86_64, 6.4 on ARM64, with BPF LSM built in and enabled at boot|Not available on 32-bit ARM or 32-bit MIPS|
|seccomp|Seccomp in the kernel|Available on most devices, but sees system calls and not paths: it cannot tell `rm /tmp/a` from `rm /etc/passwd`|
|Landlock|Kernel 5.13 with Landlock built in|Only allow lists of paths. No control of `chmod` or `chown`|
|AppArmor, SELinux|Built into the kernel, and a policy for the device|Rarely built into small systems. All BusyBox commands are the same program, so rules per program do not apply|
|File permissions and `sudo` rules|Nothing|Always available|

What was verified:

* **BusyBox runs commands without starting a program.**
  With BusyBox 1.36.1 as built by Ubuntu, `busybox sh -c 'rm a'` makes a single `execve` call, the one of the shell.
  A tool which watches the programs being started sees no `rm`.
  Other builds do start a program, but it is always `/bin/busybox`, so only the name and arguments it is given tell the commands apart.
  OpenWrt does not enable the standalone shell by default, but does enable the option to run some of the commands within the shell.
* **BPF LSM can silently do nothing.**
  A small guard, denying the deletion of files in a directory, was run in a virtual machine.
  On the stock Ubuntu 24.04 kernel (6.8) it loaded and attached without any error, and denied nothing,
  because `bpf` is not in the list of security modules enabled at boot.
  After adding it to the boot parameters, the guard denied the deletion, including for the commands built in BusyBox
  and for a command hidden with base64.
* **BPF LSM does not run on 32-bit ARM or 32-bit MIPS.**
  Its programs are attached using BPF trampolines (`arch_prepare_bpf_trampoline`),
  which Linux 6.18 implements for ARM64 and RISC-V 64, but neither for 32-bit ARM nor for 32-bit MIPS.
* **The kernel stops a command halfway.**
  With `rm /data/a; rm /vital/b`, the first file was gone when the second deletion was denied.
  The text check runs nothing of a command it rejects.
* **Each action needs its own rule.**
  The guard denied `rm`, but not `mv` nor overwriting the file with `: > file`, until each gets its own rule.
  It also let a process escape which had moved to another session.
* **Landlock and seccomp conflict with `sudo`.**
  For a process which is not root, both require the `no_new_privs` flag,
  and `sudo` then refuses to run. The `tedge` user relies on `sudo` for the privileged commands.
* **The kernel cannot tell the intent.**
  `systemctl stop tedge-agent` or `nmcli networking off` are a message to a daemon, which then does the work.
  Denying them in the kernel means denying the same action to the device itself.

OpenWrt is an example of what to expect on small devices:
its default kernel has neither the type information (BTF) that portable eBPF programs need,
nor the security framework that BPF LSM, AppArmor and SELinux are built on.

Sources:
[BPF LSM requirements (Tracee)](https://aquasecurity.github.io/tracee/dev/docs/install/lsm-support),
[BPF LSM options (Linux)](https://github.com/torvalds/linux/blob/v6.18/kernel/bpf/Kconfig),
[32-bit ARM BPF support (Linux)](https://github.com/torvalds/linux/blob/v6.18/arch/arm/net/bpf_jit_32.c),
[Landlock](https://www.kernel.org/doc/html/latest/userspace-api/landlock.html),
[OpenWrt kernel options](https://github.com/openwrt/openwrt/blob/main/config/Config-kernel.in),
[OpenWrt BusyBox options](https://github.com/openwrt/openwrt/blob/main/package/utils/busybox/Config-defaults.in).

### Signing the commands

A signature tells who wrote a command, and not whether it is harmful.
It protects from a stolen cloud account, which the text check only does partly,
but not from a mistake of a legitimate user.
It also needs keys to be managed, and support in the cloud. It is a possible addition, not an alternative.

## Consequences

* The check works on any device which runs thin-edge.io, whatever its kernel and shell.
* The check is a safety net, and **not** an access control.
  It recognizes about 75% of the unusual damaging commands it was tested with, and 87% of the well-known ones,
  and a command written to avoid it will get through.
* The actual security boundary remains who can create the operation, and what the `tedge` user may do with `sudo`.
  Removing the rights that are not needed protects every device, including the small ones.
* A device with a suitable kernel can add an eBPF tool such as Tetragon or Tracee as a second layer.
  thin-edge.io does not need to know about it.
