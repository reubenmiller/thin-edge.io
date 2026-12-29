---
title: "tedge verify"
tags: [Reference, CLI, Security]
sidebar_position: 15
---

# The tedge verify command

```text command="tedge verify -h" title="tedge verify"
Verify that a file was signed by somebody trusted for this kind of file

Usage: tedge verify [OPTIONS] --purpose <PURPOSE> <--signature <FILE>|--url <URL>|--attached> <FILE>

Arguments:
  <FILE>  The file to verify, or `-` to read it from the standard input

Options:
      --config-dir <CONFIG_DIR>  [env: TEDGE_CONFIG_DIR, default: /etc/tedge]
      --purpose <PURPOSE>        What the file is used for, e.g. software, config or firmware
      --debug                    Turn-on the DEBUG log level
      --signature <FILE>         The file written by ssh-keygen, e.g. package.deb.sig
      --log-level <LOG_LEVEL>    Configures the logging level
      --url <URL>                The URL of the file, ending with #sshsig=<SIGNATURE>
      --attached                 The end of the file itself, which must be small enough to be loaded in memory
      --if-required              Accept any file if `signature.required` does not list this purpose
      --trusted-keys <DIR>       The directory of the files `allowed_signers` and, optionally, `revoked_keys` [default: /etc/tedge-trust]
  -h, --help                     Print help (see more with '--help')
```

| Exit code | Meaning |
|--|--|
| 0 | The file was signed by somebody trusted for this purpose, whose name is printed |
| 1 | The file is refused, for the reason written on the standard error |
| 2 | The command line is invalid |

See [Signed Files](../../operate/security/signed-files.md) to sign a file and to trust a key.

## Where the signature is

The file written by `ssh-keygen`:

```sh
tedge verify --purpose software --signature jq.deb.sig jq.deb
```

The URL of the file:

```sh
tedge verify --purpose software --url "https://example.com/jq.deb#sshsig=U1NIU0lH..." jq.deb
```

The end of the file itself, for a program which ignores or removes what follows its content:

```sh
ssh-keygen -Y sign -n tedge-my-plugin -f ~/.ssh/id_ed25519 model.bin
cat model.bin model.bin.sig > signed-model.bin
tedge verify --purpose my-plugin --attached signed-model.bin
```

## Optional signatures

With `--if-required`, any file is accepted if `signature.required` does not list this purpose.
The same script can then be used by the devices which require signatures and by those which do not.

```sh
tedge verify --if-required --purpose firmware --url "$URL" firmware.bin
```

This setting only accepts `software`, `config` and `firmware`,
so a file for any other purpose is always accepted with this option.
