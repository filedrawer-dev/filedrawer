"""No bin test runs git in the repo: the commit's and the landing's checks run
bin/tests on a copy of the index, outside git, so a test that asks git about the repo
(`git ls-files`, `git rev-parse`) passes in a worktree and fails only when it lands.
Read the files instead.

This reads each test file's ast. It refuses a call whose argv, a list or tuple,
starts with the literal "git" and runs with `cwd=` on the repo or `-C` naming it,
and a call of a helper named `git` or `git_*` (`git(...)`, `self.git(...)`,
`git_config(...)`) given the repo. The repo is any name the file assigns from an
expression that uses `__file__`, and an expression on the repo is one that uses such a
name. It misses a git run with no `cwd=` (pytest's cwd may be the repo, but `git init
PATH` and `git config --global` run so legitimately), an argv built elsewhere, a
helper named other than `git` or `git_*`, a test that changes directory, and a script
the test runs that calls git itself."""

import ast
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


def repo_names(tree: ast.Module) -> set[str]:
    """The names a test file holds the repo's path in."""
    names = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Assign) and any(
            isinstance(n, ast.Name) and n.id == "__file__" for n in ast.walk(node.value)
        ):
            names |= {t.id for t in node.targets if isinstance(t, ast.Name)}
    return names


def git_in_repo(source: str) -> list[int]:
    """The line of each git run on the repo in `source`."""
    tree = ast.parse(source)
    names = repo_names(tree)

    def on_repo(expr: ast.AST | None) -> bool:
        return expr is not None and any(
            isinstance(n, ast.Name) and n.id in names for n in ast.walk(expr)
        )

    found = []
    for call in ast.walk(tree):
        if not isinstance(call, ast.Call):
            continue
        cwd = next((k.value for k in call.keywords if k.arg == "cwd"), None)
        func = call.func
        callee = func.id if isinstance(func, ast.Name) else getattr(func, "attr", "")
        git_helper = callee == "git" or callee.startswith("git_")
        if git_helper and (on_repo(cwd) or any(map(on_repo, call.args))):
            found.append(call.lineno)
            continue
        argv = call.args[0] if call.args else None
        if not isinstance(argv, ast.List | ast.Tuple) or not argv.elts:
            continue
        first, *rest = argv.elts
        if not (isinstance(first, ast.Constant) and first.value == "git"):
            continue
        dash_c = any(
            isinstance(a, ast.Constant) and a.value == "-C" and on_repo(b)
            for a, b in zip(rest, rest[1:])
        )
        if on_repo(cwd) or dash_c:
            found.append(call.lineno)
    return sorted(found)


def test_git_in_repo_finds_runs_on_the_repo_but_not_elsewhere():
    source = (
        "import subprocess\n"
        "from pathlib import Path\n"
        "REPO = Path(__file__).resolve().parents[2]\n"
        "SCRIPT = REPO / 'bin/x'\n"
        "def git(cwd, *args):\n"
        "    return subprocess.run(['git', *args], cwd=cwd)\n"
        "subprocess.run(['git', 'ls-files'], cwd=REPO)\n"
        "subprocess.run(('git', '-C', str(REPO), 'status'))\n"
        "subprocess.run(['git', 'ls-files'], cwd=REPO / 'bin')\n"
        "git(REPO, 'log')\n"
        "subprocess.run(['git', 'init', '-q', str(tmp)], check=True)\n"
        "subprocess.run(['git', 'status'], cwd=tmp)\n"
        "git(tmp, 'log')\n"
        "subprocess.run([str(SCRIPT), 'x'], cwd=REPO)\n"
        "subprocess.run(['git', '-C', str(tmp), 'log'])\n"
        "class T:\n"
        "    def go(self):\n"
        "        self.git('status')\n"
        "        self.git(cwd=REPO)\n"
        "def fixture():\n"
        "    root = Path(__file__).resolve().parents[2]\n"
        "    subprocess.run(['git', 'status'], cwd=root)\n"
        "    git_config('user.name', cwd=REPO)\n"
        "    digits(REPO)\n"
        "TEXT = 'Path(__file__)'\n"
        "subprocess.run(['git', 'status'], cwd=TEXT)\n"
    )
    assert git_in_repo(source) == [7, 8, 9, 10, 19, 22, 23]


def test_no_bin_test_runs_git_in_the_repo():
    found = [
        f"{path.relative_to(REPO)}:{line}"
        for path in sorted((REPO / "bin/tests").glob("*.py"))
        for line in git_in_repo(path.read_text())
    ]
    assert not found, (
        "the checks run bin/tests on a copy of the index outside git, so these fail "
        "only when they land; read the file instead of asking git: " + ", ".join(found)
    )
