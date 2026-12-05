"""Tests for ops/lib/vps-ssh, the one way the owner's scripts ssh to the VPS: the
options each mode puts ahead of the caller's, and the marker the fake ssh checks."""

import os
import subprocess
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]
WRAPPER = REPO / "ops/lib/vps-ssh"

# A recording ssh: prints its argv one a line, then the marker, then its stdin.
RECORDER = """#!/bin/sh
for arg; do printf 'arg %s\\n' "$arg"; done
printf 'marker %s\\n' "${VPS_SSH_WRAPPED:-}"
cat
exit "${RECORDER_STATUS:-0}"
"""


@pytest.fixture
def recorder(tmp_path):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    ssh = bin_dir / "ssh"
    ssh.write_text(RECORDER)
    ssh.chmod(0o755)
    return {**os.environ, "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}"}


def run(env, *args, stdin=""):
    return subprocess.run(
        [str(WRAPPER), *args],
        input=stdin,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


def argv(result) -> list[str]:
    return [
        line.removeprefix("arg ")
        for line in result.stdout.splitlines()
        if line.startswith("arg ")
    ]


def test_a_batch_call_gives_up_on_a_dead_connection_and_never_prompts(recorder):
    result = run(recorder, "root@h", "bash -s", stdin="echo hi\n")
    assert result.returncode == 0, result.stderr
    assert argv(result) == [
        "-o",
        "ConnectTimeout=10",
        "-o",
        "BatchMode=yes",
        "-o",
        "ServerAliveInterval=30",
        "-o",
        "ServerAliveCountMax=4",
        "root@h",
        "bash -s",
    ]
    assert "marker batch\n" in result.stdout
    assert result.stdout.endswith("echo hi\n"), "stdin reaches ssh"


def test_an_interactive_call_has_a_terminal_a_shorter_window_and_may_prompt(recorder):
    result = run(recorder, "--interactive", "root@h", "sqlite3 db")
    assert argv(result) == [
        "-o",
        "ConnectTimeout=10",
        "-t",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "root@h",
        "sqlite3 db",
    ]
    assert "marker interactive\n" in result.stdout


def test_a_no_keepalive_call_waits_out_a_dropped_link(recorder):
    result = run(recorder, "--no-keepalive", "root@h", "install")
    assert argv(result) == [
        "-o",
        "ConnectTimeout=10",
        "-o",
        "BatchMode=yes",
        "root@h",
        "install",
    ]
    assert "marker no-keepalive\n" in result.stdout


def test_ssh_exit_status_passes_through(recorder):
    result = run({**recorder, "RECORDER_STATUS": "255"}, "root@h", "true")
    assert result.returncode == 255


def test_an_unknown_mode_is_refused_before_ssh_runs(recorder):
    result = run(recorder, "--batch", "root@h", "true")
    assert result.returncode == 2
    assert "--batch" in result.stderr
    assert "arg" not in result.stdout


def test_help_names_the_modes(recorder):
    result = run(recorder, "-h")
    assert result.returncode == 0
    assert "--interactive" in result.stdout
    assert "--no-keepalive" in result.stdout
    assert "arg" not in result.stdout


def test_the_wrapper_is_executable():
    # The checks run on a copy of what's staged, with git's modes, outside git.
    assert WRAPPER.stat().st_mode & 0o111 == 0o111
