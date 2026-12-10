"""Robot Framework pre-run modifier that leaves out the suites and tests listed in a file

Used by `invoke test --exclude-list <file>`. The file has one entry per line: a full
suite name, optionally followed by " :: " and a test name to leave out only that test
of the suite. Case, spaces and underscores in names are ignored, so an entry can be
written from the suite's path (tests.tedge_connect.tedge_connect_test) or from its
name as Robot Framework reports it (Tests.Tedge Connect.Tedge Connect Test).
Blank lines and lines starting with # are ignored.
"""

from pathlib import Path
from typing import Set, Tuple

from robot.api import SuiteVisitor


def normalize(name: str) -> str:
    return name.lower().replace(" ", "").replace("_", "")


def read_entries(path: str) -> Tuple[Set[str], Set[Tuple[str, str]]]:
    suites: Set[str] = set()
    tests: Set[Tuple[str, str]] = set()
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if " :: " in line:
            suite, test = line.split(" :: ", 1)
            tests.add((normalize(suite), normalize(test)))
        else:
            suites.add(normalize(line))
    return suites, tests


class ExcludeTests(SuiteVisitor):
    """Removes the suites and tests listed in `path`"""

    def __init__(self, path: str):
        self.suites, self.tests = read_entries(path)

    def start_suite(self, suite):
        # full_name since Robot Framework 7, longname before
        name = normalize(getattr(suite, "full_name", None) or suite.longname)
        if name in self.suites:
            suite.tests.clear()
            suite.suites.clear()
            return False
        suite.tests = [
            test for test in suite.tests if (name, normalize(test.name)) not in self.tests
        ]
        return True

    def end_suite(self, suite):
        suite.suites = [child for child in suite.suites if child.test_count > 0]

    def visit_test(self, test):
        pass
