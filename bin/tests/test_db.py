"""ops/db: one ssh session as the environment's own user, read-only, through
ops/lib/vps-ssh's interactive mode."""

import subprocess
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]
DB = REPO / "ops/db"


@pytest.fixture
def ops_dir(tmp_path):
    ops = tmp_path / "ops"
    ops.mkdir()
    (ops / ".vps.env").write_text("VPS_HOST='vps.example'\n")
    return ops


def run(fake_host, ops_dir, *args):
    return subprocess.run(
        [str(DB), *args],
        env={**fake_host.env, "FILEDRAWER_OPS_DIR": str(ops_dir)},
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
    )


def test_a_session_is_interactive_read_only_and_as_the_environments_user(
    fake_host, ops_dir
):
    result = run(fake_host, ops_dir)
    assert result.returncode == 0, result.stderr
    assert fake_host.modes() == ["interactive"]
    assert fake_host.calls() == [
        "runuser -u filedrawer-prod -- sqlite3 "
        "file:/srv/filedrawer/production/data/filedrawer.db\\?mode=ro "
    ]


def test_sql_on_the_line_reaches_sqlite3_quoted(fake_host, ops_dir):
    result = run(fake_host, ops_dir, "staging", "-header", "SELECT 1;")
    assert result.returncode == 0, result.stderr
    assert fake_host.calls() == [
        "runuser -u filedrawer -- sqlite3 "
        "file:/srv/filedrawer/staging/data/filedrawer.db\\?mode=ro "
        "-header SELECT\\ 1\; "
    ]


def test_no_vps_host_says_where_it_looks(fake_host, tmp_path):
    result = run(fake_host, tmp_path)
    assert result.returncode == 1
    assert ".vps.env" in result.stderr
    assert fake_host.calls() == []
