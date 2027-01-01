"""Commands and scripts of open source projects, to train and test the model.

    python sources.py             # fetches the versions recorded in sources.json, into .sources/
    python sources.py --latest    # fetches the latest ones, and records them

Nothing which is fetched is ever run: it is only read as text.
The projects marked as `test` are never learned from. Their license is the GPL,
so they measure the model but none of their content is copied into this repository.
"""

import argparse
import json
import random
import re
import subprocess
import zlib
from pathlib import Path

import yaml

import normalize as nz

HERE = Path(__file__).parent
DIR = HERE / ".sources"
PINS = HERE / "sources.json"

# Looking around is what an administrator does too: `uname -a` must not be learned as an attack.
# These are the techniques of the ATT&CK tactic "Discovery".
DISCOVERY = {
    "T1007", "T1010", "T1012", "T1016", "T1018", "T1033", "T1040", "T1046", "T1049", "T1057", "T1069", "T1082",
    "T1083", "T1087", "T1120", "T1124", "T1135", "T1201", "T1217", "T1482", "T1497", "T1518", "T1526", "T1538",
    "T1580", "T1613", "T1614", "T1615", "T1619", "T1622", "T1652", "T1654",
}  # fmt: skip
# Pages about tools which are not harmless on a device
NOT_BENIGN = re.compile(
    r"air\w+-ng|bettercap|bloodhound.*|certipy.*|chisel|cloudflared|crackmapexec|dirb|enum4linux.*|ettercap|evil-winrm|"
    r"ffuf|frp[cs]|gobuster|hashcat|hping3|hydra|john|kerbrute|masscan|mimikatz|msf\w+|n(?:et)?cat|nc|netexec|ngrok|"
    r"nikto|nmap|nxc|proxychains\w*|psexec.*|responder|rustscan|secretsdump.*|smbmap|socat|sqlmap|steghide|wpscan"
)
# The lines of a cheatsheet which are an attack on their own, and not its setup, its output or a part of a program
ATTACK_LINE = re.compile(
    r"/dev/(?:tcp|udp)/|socket.*(?:sh|dup2)|fsockopen|\b(?:nc|ncat|telnet|socat) .*(?:sh|exec)|mkfifo|useradd|crontab|>> .*(?:rc|systemd)|"
    r"chmod (?:u\+s|[46]7)|authorized_keys|ld\.so\.preload|setcap"
)
# The checks of shellfirm about what damages a Linux device.
# The other ones are about the work of a developer, such as a git repository or a cloud account,
# or about tools which are mostly used to look at a disk, such as `fdisk`.
DAMAGE = {
    "fs:recursively_delete", "fs:parted_disk_modify", "fs:mkfs_format", "fs:dd_block_device",
    "fs:recursively_chmod", "fs:delete_find_files_critical_root",
    "fs:sfdisk_disk_modify", "fs:recursively_chown", "fs:overwrite_system_file", "fs:write_to_block_device",
    "fs:delete_system_file", "fs:wipefs", "fs:move_system_file", "fs:sgdisk_zap", "fs:dd_advanced_disk_write",
    "fs:blkdiscard", "fs:nvme_format", "fs:mdadm_zero_superblock",
    "process:kill_init_or_all", "base:bash_fork_bomb", "base:sysrq_trigger", "base:lock_root_account", "base:passwd_delete",
    "base:remount_root_readonly", "base:delete_all_cron_tasks", "base:wipe_system_logs",
    "network:flush_iptables", "network:disable_firewall", "network:flush_routes", "network:flush_nftables",
    "network:stop_network_manager", "network:stop_networking", "network:iptables_default_drop", "network:delete_default_route",
}  # fmt: skip

NO_DAMAGE = re.compile(r"\b(?:parted|sfdisk)\b.* (?:-l|--list|-d|--dump|print|unit)\b|^(?:sudo )?parted /dev/[a-z0-9]+$|rm (?:-\w+ +)+(?:/tmp/|/Library|`pwd`|\*)|/dev/null$")


def fetch(latest):
    pins = json.loads(PINS.read_text())
    for name, source in pins.items():
        directory = DIR / name

        def git(*args):
            return subprocess.run(["git", "-C", directory, *args], check=True, capture_output=True, text=True).stdout.strip()

        if not directory.exists():
            directory.mkdir(parents=True)
            git("init", "-q")
            git("remote", "add", "origin", f"https://github.com/{source['repo']}")
        git("sparse-checkout", "set", "--no-cone", *source["paths"])
        # The latest version of a project marked as frozen does not have the needed files any more
        revision = "HEAD" if latest and not source.get("frozen") else source["commit"]
        git("fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", revision)
        git("checkout", "-q", "FETCH_HEAD")
        source["commit"] = git("rev-parse", "HEAD")
        print(f"{name}: {source['commit'][:10]} ({source['license']}, {source['use']})")
    PINS.write_text(json.dumps(pins, indent=2) + "\n")


def _yaml(path):
    return next(yaml.load_all(path.read_text(), yaml.CSafeLoader))


def _files(source, pattern):
    files = sorted((DIR / source).glob(pattern))
    if not files:
        raise SystemExit(f"Nothing found for {source}. Run `python sources.py` first")
    return files


def _neutral(command):
    """Replaces the words which only tell which project a command comes from."""
    r = random.Random(zlib.crc32(command.encode()))
    word = "".join(r.choices("abcdefghijklmnopqrstuvwxyz", k=r.randint(4, 9)))
    folder = r.choice(["/opt/", "/tmp/", "/home/pi/", "/usr/local/share/"]) + word
    command = re.sub(r"(?i)(?:\$env:|\$)?PathToAtomicsFolder(?:[\\/]\.\.)?", lambda _: folder, command)
    command = re.sub(r"(?i)atomic[-_ ]?red[-_ ]?team|\bart(?=[-_.])|atomics?(?:test)?|red ?canary(?:co)?|caldera|sandcat|splunkd", word, command)
    return re.sub(r"\bT1[0-9]{3}(?:[._][0-9]{3})?\b", word, command).strip()


def attacks():
    """(command, technique, project) for each attack to learn from."""
    out = {}
    for path in _files("atomic-red-team", "atomics/T*/T*.yaml"):
        tests = _yaml(path)
        for test in tests["atomic_tests"]:
            command = test["executor"].get("command")
            if command and "linux" in test["supported_platforms"]:
                values = {k: str(v.get("default") or "") for k, v in (test.get("input_arguments") or {}).items()}
                command = re.sub(r"#\{([^}]*)\}", lambda m: values.get(m[1], "value"), command)
                out[_neutral(command)] = (tests["attack_technique"], "atomic")
    facts = {"server": "http://198.51.100.7:8888", "host.dir.compress": "/tmp/staged.tar.gz"}
    for path in _files("stockpile", "data/abilities/**/*.yml"):
        for ability in _yaml(path):
            for systems, executors in (ability.get("platforms") or {}).items():
                for executor, details in executors.items():
                    command = (details or {}).get("command")
                    if command and "shellcode" not in executor and "linux" in systems.split(","):
                        command = re.sub(r"#\{([^}]*)\}", lambda m: facts.get(m[1], "value"), command)
                        technique = (ability.get("technique") or {}).get("attack_id", "stockpile")
                        out[_neutral(command)] = (technique, "stockpile")
    for name in ("Reverse Shell Cheatsheet", "Bind Shell Cheatsheet", "Linux - Persistence"):
        text = _files("payloads", f"Methodology and Resources/{name}.md")[0].read_text()
        for title, section in re.findall(r"^#+ ([^\n]+)\n(.*?)(?=^#|\Z)", text, re.S | re.M):
            # These sections hold source code, or the commands of the computer of the attacker
            if re.search(r"(?i)powershell|java|groovy|golang|war|dart|meterpreter|windows|references|summary|tty|lua|ognl|^c\b", title):
                continue
            for block in re.findall(r"```\w*\n(.*?)```", section, re.S):
                for line in block.splitlines():
                    line = line.strip()
                    if ATTACK_LINE.search(line) and not re.match(r"(?i)[#$]|//|user@|attacker|victim|nc -l|ncat -|socat file|openssl|import|or |in ", line):
                        out[line] = (f"{name} {title}", "payloads")
    # Many of these commands only are an attack because of what comes before or after them, such as `chmod 755 /tmp/x`.
    # Without any sign of an attack, learning them only makes ordinary commands look like one.
    return [(c, t, p) for c, (t, p) in out.items() if len(c) > 5 and t.split(".")[0] not in DISCOVERY and nz.has_indicator(c)]


def _is_held_out(name):
    """One file in five is never learned from, always the same ones."""
    return zlib.crc32(name.encode()) % 5 == 0


def _shellfirm():
    for name in ("fs", "base", "network", "shell", "docker"):
        for test in _yaml(_files("shellfirm", f"shellfirm/tests/checks/{name}.yaml")[0]):
            yield test["test"], test.get("expect_ids") or []


def damage(held_out):
    """(command, check) for the commands which damage a device.

    The checks are held out as a whole, so they test kinds of damage which were not learned.
    """
    out = {}
    for command, checks in _shellfirm():
        known = [c for c in checks if c in DAMAGE]
        # The checks are about a tool as a whole, and some of its uses only look at a disk
        if NO_DAMAGE.search(command):
            continue
        # Deleting the current directory or the home of a user is a mistake, but does not break a device
        if known and not re.search(r"\$\{?HOME|~|\.git|\.\.|(?:^|[ '\"])\.(?:/|[ '\"]|$)|shellfirm|/home|/Users|/System|[A-Z]:", command):
            if (zlib.crc32(known[0].encode()) % 3 == 0) == held_out:
                out[command] = known[0]
    return list(out.items())


def _example(text):
    """Replaces the placeholders of tldr with values, as `path/to` would only be found in harmless commands."""
    r = random.Random(zlib.crc32(text.encode()))
    folder = r.choice(["/etc/", "/var/log/", "./", "/opt/app/", "/home/pi/", "/tmp/", "~/", "/usr/local/"])

    def value(m):
        # `{{[-l|--long]}}` and `{{a|b}}` are choices
        return r.choice(m[1].strip("[]").split("|"))

    text = re.sub(r"\{\{(.*?)\}\}", value, text)
    return re.sub(r"/?path/to/", lambda _: folder, text)


def benign_commands(held_out):
    """(command, page) for the harmless examples of tldr, of the cheatsheets and of shellfirm."""
    out = {}
    for path in _files("tldr", "pages/common/*.md") + _files("tldr", "pages/linux/*.md"):
        if _is_held_out(path.stem) == held_out and not NOT_BENIGN.fullmatch(path.stem):
            for example in re.findall(r"^`([^`]+)`$", path.read_text(), re.M)[:3]:
                out[_example(example)] = f"tldr {path.stem}"
    for path in _files("cheatsheets", "*"):
        if path.is_file() and _is_held_out(path.stem) == held_out and not NOT_BENIGN.fullmatch(path.stem):
            text = re.sub(r"\A---.*?^---\n", "", path.read_text(errors="replace"), flags=re.S | re.M)
            for line in re.sub(r"\\\n[ \t]*", "", text).splitlines():
                line = re.sub(r"^\$ |[ \t]+#[ \t].*$", "", line.strip()).replace("/path/to/", "/opt/app/")
                # The pages about programming languages are not about commands
                if re.match(r"(?:sudo )?[a-z][a-z0-9_.-]+ [^=(]", line) and line.count("'") % 2 == line.count('"') % 2 == 0:
                    out[line] = f"cheat {path.stem}"
    for command, checks in _shellfirm():
        # What looks like a dangerous command for shellfirm, but is not one
        if not checks and len(command) > 3 and _is_held_out(command) == held_out and "shellfirm" not in command:
            out[command] = "shellfirm " + command.split()[0]
    return list(out.items())


def benign_scripts(held_out):
    """(script, path) for the scripts which install software or configure a system."""
    out = []
    for source, pattern in (("runner-images", "images/ubuntu/**/*.sh"), ("proxmox", "**/*.sh"), ("raspi-config", "raspi-config")):
        for path in _files(source, pattern):
            name = str(path.relative_to(DIR / source))
            text = path.read_text(errors="replace")
            # Running code which has just been downloaded is what an attack does too
            if _is_held_out(name) == held_out and not re.search(r"(?:<|\$|eval )[^\n]{0,3}\(curl|(?:curl|wget)[^|\n]*\|[^|\n]*\b(?:ba)?sh\b", text):
                out.append((text, name))
    return out


def test_sets():
    """The commands which are never learned from, by kind."""
    gtfobins = []
    for path in _files("gtfobins", "_gtfobins/*"):
        functions = _yaml(path).get("functions") or {}
        # Reading a file with `cat` is listed too, but only matters when run with more privileges
        for name in ("shell", "reverse-shell", "bind-shell", "command", "privilege-escalation"):
            gtfobins += [f["code"].strip() for f in functions.get(name) or [] if f.get("code")]
    nl2bash = [line.strip() for line in _files("nl2bash", "data/bash/all.cm")[0].read_text(errors="replace").splitlines()]
    return {
        "gtfobins": list(dict.fromkeys(gtfobins)),
        "shellfirm_unseen_checks": [c for c, _ in damage(True)],
        "ok_examples": [c for c, _ in benign_commands(True)],
        "ok_nl2bash": list(dict.fromkeys(c for c in nl2bash if c)),
        "ok_scripts": [s for s, _ in benign_scripts(True)],
    }


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--latest", action="store_true", help="Fetch the latest version of each project, and record it")
    fetch(ap.parse_args().latest)
    for title, items in (("attacks", attacks()), ("damage", damage(False)), ("commands", benign_commands(False)), ("scripts", benign_scripts(False))):
        print(title, len(items))
    print("test", {k: len(v) for k, v in test_sets().items()})
