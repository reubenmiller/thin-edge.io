"""Benign commands and scripts written by people: those of this repository."""

import re
import subprocess
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
_VARIABLE = re.compile(r"[$@&]\{[^}]*\}")


def robot_commands() -> list[str]:
    """The commands run on a device by the Robot Framework tests."""
    out = set()
    for path in sorted((REPO / "tests/RobotFramework/tests").rglob("*.robot")):
        for m in re.finditer(r"Execute Command {2,}(?:cmd=)?(.+)", path.read_text()):
            cmd = re.split(r" {2,}|\t", m.group(1).strip())[0]
            # Robot variables look like shell ones, but are replaced before the command is sent
            cmd = _VARIABLE.sub("value1", re.sub(r"\\\\", "\0", cmd)).replace("\\", "").replace("\0", "\\")
            if len(cmd) > 1:
                out.add(cmd)
    return sorted(out)


def doc_commands() -> list[str]:
    """The single-line commands of the `sh` code blocks of the user documentation."""
    known = re.compile(
        r"^(sudo|tedge|curl|wget|cat|ls|echo|systemctl|journalctl|docker|apt|apt-get|apk|dnf|mosquitto\w*|openssl|"
        r"mkdir|chmod|chown|cp|mv|rm|sh|bash|export|find|grep|tar|kill|pkill|pgrep|ps|service|uname|c8y|touch|sed|printf)\b"
    )
    out = set()
    for path in sorted((REPO / "docs/src").rglob("*.md")):
        for block in re.findall(r"^ *```(?:sh|bash)[^\n]*\n(.*?)^ *```", path.read_text(), re.S | re.M):
            for line in re.sub(r"\\\n\s*", "", block).splitlines():
                line = line.strip()
                # An odd number of quotes, or a heredoc, continues on the next lines
                if known.match(line) and line.count("'") % 2 == 0 and line.count('"') % 2 == 0 and "<<" not in line:
                    out.add(line)
    return sorted(out)


def scripts() -> dict[str, str]:
    """The shell scripts, by their path."""
    patterns = ["*.sh", "*/preinst", "*/postinst", "*/prerm", "*/postrm", ":!contrib"]
    paths = subprocess.run(["git", "ls-files", *patterns], cwd=REPO, check=True, capture_output=True, text=True).stdout
    return {p: text for p in paths.splitlines() if (text := (REPO / p).read_text()).strip()}


def read_scripts(directory) -> dict[str, str]:
    """All the files of a directory which start as a shell script."""
    texts = {str(p): p.read_text(errors="replace") for p in sorted(Path(directory).rglob("*")) if p.is_file()}
    return {p: t for p, t in texts.items() if re.match(r"#! ?/(usr/)?bin/(env )?(ba|da)?sh\b", t)}


def read_lines(path) -> list[str]:
    return [l for l in Path(path).read_text().splitlines() if l.strip() and not l.startswith("#")]


if __name__ == "__main__":
    print(len(robot_commands()), "robot commands,", len(doc_commands()), "doc commands,", len(scripts()), "scripts")
