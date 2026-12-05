"""Every script in ops/ (an executable outside ops/remote/) is named by a bin test:
CODING_STANDARDS.md asks each script for tests, and ops/db reached main with none.

A test names a script when checks-needed's reading of it reaches the script's own
path, as `REPO / "ops/db"` or `ROOT / "ops" / "usability" / "setup.py"` does; a join
onto the folder (`REPO / "ops"`) doesn't count, since seven tests make one to read
every script. The rule files that read the scripts as text (`RULES`) don't count
either. It checks that a test names the script, not that the test runs it."""

import importlib.machinery
import importlib.util
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "bin/checks-needed"
_loader = importlib.machinery.SourceFileLoader("checks_needed", str(SCRIPT))
cn = importlib.util.module_from_spec(
    importlib.util.spec_from_loader("checks_needed", _loader)
)
_loader.exec_module(cn)

# Tests that read every script's text for a rule, which names no script's test.
RULES = ("bin/tests/test_ssh_calls.py", "bin/tests/test_ops_scripts_tested.py")


def untested(root: Path) -> list[str]:
    """The scripts in ops/ under `root` that no bin test names."""
    ops = root / "ops"
    scripts = sorted(
        str(path.relative_to(root))
        for path in ops.rglob("*")
        if path.is_file()
        and path.stat().st_mode & 0o111
        and ops / "remote" not in path.parents
        and "__pycache__" not in path.parts
    )
    tree = cn.Tree(root)
    named = {
        ref
        for test in tree.under("bin/tests")
        if Path(test).name.startswith("test_") and test not in RULES
        for ref in tree.script_refs(test)
    }
    return [script for script in scripts if script not in named]


def test_untested_finds_a_script_no_test_names(tmp_path):
    def script(path: str, mode: int = 0o755) -> None:
        (tmp_path / path).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / path).write_text("#!/bin/sh\n")
        (tmp_path / path).chmod(mode)

    for path in ("ops/a", "ops/b", "ops/lib/c", "ops/remote/d", "ops/e"):
        script(path)
    script("ops/notes.md", 0o644)
    tests = tmp_path / "bin/tests"
    tests.mkdir(parents=True)
    head = "from pathlib import Path\nREPO = Path(__file__).resolve().parents[2]\n"
    (tests / "test_a.py").write_text(head + 'A = REPO / "ops/a"\n')
    (tests / "test_c.py").write_text(head + 'C = REPO / "ops" / "lib" / "c"\n')
    # A folder join reads every script, and names none.
    (tests / "test_all.py").write_text(head + 'OPS = REPO / "ops"\n')
    # A helper beside the tests isn't a test.
    (tests / "helpers.py").write_text(head + 'B = REPO / "ops/b"\n')
    assert untested(tmp_path) == ["ops/b", "ops/e"]


def test_every_script_in_ops_is_named_by_a_test():
    found = untested(REPO)
    assert not found, (
        'no test in bin/tests names these scripts (as REPO / "ops/NAME"); write '
        "one that runs each: " + ", ".join(found)
    )
