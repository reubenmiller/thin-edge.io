"""Commands and scripts of open source projects, for Linux, macOS and Windows.

    python sources.py             # fetches the versions recorded in sources.json, into .sources/
    python sources.py --latest    # fetches the latest ones, and records them

Nothing which is fetched is ever run: it is only read as text.
The projects marked as `test` are not used for training. Their license is the GPL,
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

HERE = Path(__file__).parent
DIR = HERE / ".sources"
PINS = HERE / "sources.json"
PLATFORMS = ("linux", "macos", "windows")

# Looking around is what an administrator does too: `uname -a` must not be learned as an attack.
# These are the techniques of the ATT&CK tactic "Discovery".
DISCOVERY = {
    "T1007", "T1010", "T1012", "T1016", "T1018", "T1033", "T1040", "T1046", "T1049", "T1057", "T1069", "T1082",
    "T1083", "T1087", "T1120", "T1124", "T1135", "T1201", "T1217", "T1482", "T1497", "T1518", "T1526", "T1538",
    "T1580", "T1613", "T1614", "T1615", "T1619", "T1622", "T1652", "T1654",
}  # fmt: skip
# Pages of tldr about tools which are not harmless on a device
NOT_BENIGN = re.compile(
    r"air\w+-ng|bettercap|bloodhound.*|certipy.*|chisel|cloudflared|crackmapexec|dirb|enum4linux.*|ettercap|evil-winrm|"
    r"ffuf|frp[cs]|gobuster|hashcat|hping3|hydra|john|kerbrute|masscan|mimikatz|msf\w+|n(?:et)?cat|nc|netexec|ngrok|"
    r"nikto|nmap|nxc|proxychains\w*|psexec.*|responder|rustscan|secretsdump.*|smbmap|socat|sqlmap|steghide|wpscan"
)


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
        git("fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", "HEAD" if latest else source["commit"])
        # The large files of some projects are not needed
        git("-c", "filter.lfs.smudge=", "-c", "filter.lfs.required=false", "checkout", "-q", "FETCH_HEAD")
        source["commit"] = git("rev-parse", "HEAD")
        print(f"{name}: {source['commit'][:10]} ({source['license']})")
    PINS.write_text(json.dumps(pins, indent=2) + "\n")


def _yaml(path):
    return next(yaml.load_all(path.read_text(), yaml.CSafeLoader))


def _files(source, pattern):
    files = sorted((DIR / source).glob(pattern))
    if not files:
        raise SystemExit(f"Nothing found for {source}. Run `python sources.py` first")
    return files


def _neutral(command, platform):
    """Replaces the words which only tell which project a command comes from."""
    r = random.Random(zlib.crc32(command.encode()))
    word = "".join(r.choices("abcdefghijklmnopqrstuvwxyz", k=r.randint(4, 9)))
    if platform == "windows":
        folder = r.choice([r"C:\ProgramData", r"C:\Users\Public", r"C:\Tools", r"C:\Windows\Temp"]) + "\\" + word
    else:
        folder = r.choice(["/opt/", "/tmp/", "/home/pi/", "/usr/local/share/"]) + word
    command = re.sub(r"(?i)(?:\$env:|\$)?PathToAtomicsFolder(?:[\\/]\.\.)?", lambda _: folder, command)
    command = re.sub(r"(?i)atomic[-_ ]?red[-_ ]?team|\bart(?=[-_.])|atomics?(?:test)?|red ?canary(?:co)?|caldera|sandcat|splunkd", word, command)
    return re.sub(r"\bT1[0-9]{3}(?:[._][0-9]{3})?\b", word, command).strip()


def attacks():
    """(command, technique, platform) for each attack procedure to learn from."""
    out = {}
    for path in _files("atomic-red-team", "atomics/T*/T*.yaml"):
        tests = _yaml(path)
        technique = tests["attack_technique"]
        for test in tests["atomic_tests"]:
            command = test["executor"].get("command")
            for platform in set(test["supported_platforms"]) & set(PLATFORMS):
                if command:
                    values = {k: str(v.get("default") or "") for k, v in (test.get("input_arguments") or {}).items()}
                    command = re.sub(r"#\{([^}]*)\}", lambda m: values.get(m[1], "value"), command)
                    out[_neutral(command, platform), platform] = technique
    names = {"darwin": "macos", "linux": "linux", "windows": "windows"}
    facts = {"server": "http://198.51.100.7:8888", "host.dir.compress": "/tmp/staged.tar.gz"}
    for path in _files("stockpile", "data/abilities/**/*.yml"):
        for ability in _yaml(path):
            for systems, executors in (ability.get("platforms") or {}).items():
                for system in systems.split(","):
                    for executor, details in executors.items():
                        command = (details or {}).get("command")
                        if command and "shellcode" not in executor and system in names:
                            command = re.sub(r"#\{([^}]*)\}", lambda m: facts.get(m[1], "value"), command)
                            technique = (ability.get("technique") or {}).get("attack_id", "stockpile")
                            out[_neutral(command, names[system]), names[system]] = technique
    return [(c, t, p) for (c, p), t in out.items() if len(c) > 5 and t.split(".")[0] not in DISCOVERY]


def _is_held_out(name):
    """One file in five is never learned from, always the same ones."""
    return zlib.crc32(name.encode()) % 5 == 0


def _example(text, platform):
    """Replaces the placeholders of tldr with values, as `path/to` would only be found in harmless commands."""
    r = random.Random(zlib.crc32(text.encode()))
    if platform == "windows":
        folder = r.choice(["C:\\", "C:\\Users\\Public\\", "D:\\data\\", ".\\", "C:\\ProgramData\\", "%TEMP%\\"])
    else:
        folder = r.choice(["/etc/", "/var/log/", "./", "/opt/app/", "/home/pi/", "/tmp/", "~/", "/usr/local/"])

    def value(m):
        # `{{[-l|--long]}}` and `{{a|b}}` are choices
        return r.choice(m[1].strip("[]").split("|"))

    text = re.sub(r"\{\{(.*?)\}\}", value, text)
    return re.sub(r"(?:[A-Za-z]:)?[\\/]?path[\\/]to[\\/]", lambda _: folder, text)


def benign_commands(held_out):
    """(command, page, platform) for the examples of tldr."""
    out = {}
    for name, platform in (("common", "linux"), ("linux", "linux"), ("osx", "macos"), ("windows", "windows"), ("dos", "windows")):
        for path in _files("tldr", f"pages/{name}/*.md"):
            if _is_held_out(path.stem) != held_out or NOT_BENIGN.fullmatch(path.stem):
                continue
            examples = re.findall(r"^`([^`]+)`$", path.read_text(), re.M)
            # There are ten times more pages for Linux than for the others
            for example in examples if platform != "linux" else examples[:3]:
                out[_example(example, platform)] = (f"tldr {path.stem}", platform)
    return [(c, g, p) for c, (g, p) in out.items()]


def benign_scripts(held_out):
    """(script, path, platform) for the scripts which install software on the build machines of GitHub."""
    out = []
    for path in _files("runner-images", "images/**/*.*"):
        name = str(path.relative_to(DIR / "runner-images/images"))
        platform = next((p for p in ("windows", "macos") if name.startswith(p)), "linux")
        if path.suffix in (".sh", ".ps1") and _is_held_out(name) == held_out:
            out.append((path.read_text(errors="replace"), name, platform))
    return out


def test_attacks():
    """The commands of projects which are not used for training, by project."""
    gtfobins = []
    for path in _files("gtfobins", "_gtfobins/*"):
        functions = _yaml(path).get("functions") or {}
        # Reading a file with `cat` is listed too, but only matters when run with more privileges
        for name in ("shell", "reverse-shell", "bind-shell", "command", "privilege-escalation"):
            gtfobins += [f["code"] for f in functions.get(name) or [] if f.get("code")]
    lolbas = [c.get("Command") for p in _files("lolbas", "yml/**/*.yml") for c in _yaml(p).get("Commands") or []]
    loobins = [c.get("code") for p in _files("loobins", "LOOBins/*.yml") for c in _yaml(p).get("example_use_cases") or []]
    found = {"gtfobins_linux": gtfobins, "loobins_macos": loobins, "lolbas_windows": lolbas}
    return {k: list(dict.fromkeys(c.strip() for c in v if c)) for k, v in found.items()}


def test_benign():
    """The harmless commands and scripts which are not learned from, by kind and platform."""
    out = {}
    for kind, items in (("commands", benign_commands(True)), ("scripts", benign_scripts(True))):
        for text, _, platform in items:
            out.setdefault(f"{kind}_{platform}", []).append(text)
    out["scripts_powershell_repo"] = [p.read_text(errors="replace") for p in _files("powershell", "**/*.ps1")]
    return out


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--latest", action="store_true", help="Fetch the latest version of each project, and record it")
    fetch(ap.parse_args().latest)
    for title, items in (("attacks", attacks()), ("commands", benign_commands(False)), ("scripts", benign_scripts(False))):
        print(title, {p: sum(i[2] == p for i in items) for p in PLATFORMS})
    print("test", {k: len(v) for k, v in {**test_attacks(), **test_benign()}.items()})
