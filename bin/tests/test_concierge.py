"""ops/concierge: a folder and a HOME of its own for each concierge project, so the
submit skill's fixed header path reaches that project's account and not the owner's."""

import os
import stat
import subprocess
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]
CONCIERGE = REPO / "ops/concierge"
HEADER = ".config/filedrawer/filedrawer.dev.header"


def run(root, *args):
    return subprocess.run(
        [str(CONCIERGE), *args],
        env={**os.environ, "FILEDRAWER_CONCIERGE_DIR": str(root)},
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
    )


def test_home_makes_a_private_home_for_the_project_and_prints_it(tmp_path):
    root = tmp_path / "concierge"
    result = run(root, "home", "team-a")
    assert result.returncode == 0, result.stderr
    home = root / "team-a" / "home"
    assert result.stdout == f"{home}\n"
    assert stat.S_IMODE(home.stat().st_mode) == 0o700
    assert stat.S_IMODE(home.parent.stat().st_mode) == 0o700


def test_home_closes_a_project_folder_and_home_that_were_left_open(tmp_path):
    root = tmp_path / "concierge"
    home = root / "team-a" / "home"
    home.mkdir(parents=True)
    home.chmod(0o755)
    home.parent.chmod(0o755)
    assert run(root, "home", "team-a").returncode == 0
    assert stat.S_IMODE(home.stat().st_mode) == 0o700
    assert stat.S_IMODE(home.parent.stat().st_mode) == 0o700


def test_a_refused_name_stops_the_prefixed_command_before_it_runs(tmp_path):
    result = subprocess.run(
        ["bash", "-c", f'h=$({CONCIERGE} home Bad) && export HOME="$h" && echo ran'],
        env={**os.environ, "FILEDRAWER_CONCIERGE_DIR": str(tmp_path / "concierge")},
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 2
    assert result.stdout == ""


def test_home_again_prints_the_same_path_and_keeps_what_it_holds(tmp_path):
    root = tmp_path / "concierge"
    home = Path(run(root, "home", "team-a").stdout.strip())
    (home / "kept").write_text("x")
    again = run(root, "home", "team-a")
    assert again.returncode == 0, again.stderr
    assert again.stdout == f"{home}\n"
    assert (home / "kept").read_text() == "x"


def test_the_first_project_writes_the_folders_readme_and_a_later_one_keeps_it(
    tmp_path,
):
    root = tmp_path / "concierge"
    run(root, "home", "team-a")
    readme = root / "README.md"
    assert "ops/concierge" in readme.read_text()
    readme.write_text("the owner's notes\n")
    run(root, "home", "team-b")
    assert readme.read_text() == "the owner's notes\n"


@pytest.mark.parametrize(
    "name", ["../x", "a/b", "Team", "-a", "", "a" * 41, "a b", ".", "README.md"]
)
def test_a_name_that_is_not_a_plain_slug_is_refused_and_makes_nothing(tmp_path, name):
    root = tmp_path / "concierge"
    result = run(root, "home", name)
    assert result.returncode == 2
    assert "name" in result.stderr
    assert result.stdout == ""
    assert not root.exists()
    assert not (tmp_path / "x").exists()


def test_a_name_of_forty_characters_is_taken(tmp_path):
    root = tmp_path / "concierge"
    assert run(root, "home", "a" * 40).returncode == 0
    assert (root / ("a" * 40) / "home").is_dir()


def test_the_submit_skills_header_path_lands_in_the_project_under_that_home(tmp_path):
    root = tmp_path / "concierge"
    script = (
        f'h=$({CONCIERGE} home team-a) && export HOME="$h" && '
        'f=~/.config/filedrawer/filedrawer.dev.header && mkdir -p "${f%/*}" && '
        'echo "X: 1" > "$f" && echo "$HOME/.config/filedrawer/filedrawer.dev.header"'
    )
    result = subprocess.run(
        ["bash", "-c", script],
        env={**os.environ, "FILEDRAWER_CONCIERGE_DIR": str(root)},
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    header = root / "team-a" / "home" / HEADER
    assert result.stdout == f"{header}\n"
    assert header.read_text() == "X: 1\n"


def test_list_says_which_projects_hold_a_token_and_never_prints_it(tmp_path):
    root = tmp_path / "concierge"
    for name in ("team-b", "team-a", "team-c"):
        run(root, "home", name)
    with_token = root / "team-a" / "home" / HEADER
    with_token.parent.mkdir(parents=True)
    with_token.write_text("X-Staging-Key: k\nAuthorization: Bearer fdt_secret\n")
    key_only = root / "team-c" / "home" / HEADER
    key_only.parent.mkdir(parents=True)
    key_only.write_text("X-Staging-Key: k\n")
    result = run(root, "list")
    assert result.returncode == 0, result.stderr
    assert result.stdout == "team-a  token\nteam-b  no token\nteam-c  no token\n"


def test_list_with_no_folder_yet_prints_nothing_and_makes_nothing(tmp_path):
    root = tmp_path / "concierge"
    result = run(root, "list")
    assert result.returncode == 0, result.stderr
    assert result.stdout == ""
    assert not root.exists()


def test_help_names_both_commands_and_the_export_line():
    result = run("/nonexistent", "-h")
    assert result.returncode == 0
    assert "home NAME" in result.stdout
    assert "list" in result.stdout
    assert 'h=$(ops/concierge home NAME) && export HOME="$h" &&' in result.stdout


@pytest.mark.parametrize("args", [(), ("home",), ("nope",), ("list", "extra")])
def test_a_wrong_call_exits_2_with_one_line_naming_the_help(tmp_path, args):
    result = run(tmp_path / "concierge", *args)
    assert result.returncode == 2
    assert result.stderr.count("\n") == 1
    assert "ops/concierge -h" in result.stderr
