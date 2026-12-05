"""Rules for the ssh calls in the scripts the owner runs (ops/, but not ops/remote/,
which runs on the server).

Every call goes through ops/lib/vps-ssh, held in `vps_ssh` (or `VPS_SSH` in the
provision-vps stages), never a bare `ssh`: the wrapper ends a call whose connection
died, as after a laptop suspend, rather than leaving the owner a frozen terminal.

Every call sets its stdin: a `<` redirect or here-string, `-n`, or a pipe into it;
or it is a terminal session on purpose, with `-t` or `--interactive`. ssh forwards
whatever stdin it has to the server, so a call with none reads the owner's terminal:
in ops/provision-vps the host-key fetch once ate the answers meant for the prompts
after it.

This reads lines, not shell. It blanks out comments, heredoc bodies and quoted text,
but for a quoted lone variable such as `"$vps_ssh"` and what a `$(...)` inside quotes
runs; it joins a line ending in `|` or `\\` with the next; it takes a call only where
a command starts (so not in a message or usage text); and it takes a `<` anywhere
after it in the statement, a quoted one included, as a redirect. It misses an ssh
behind a prefix command (`timeout`, `command`, `env`), a quoted or pathed one
(`"ssh"`, `/usr/bin/ssh`), one in backticks, and one whose host is a bare alias
(`ssh vps uptime`): conftest's fake ssh refuses every call that didn't come through
the wrapper, so a script's own tests catch those. Nothing catches a wrapper call it
misses, as an unquoted `$VPS_SSH` or one behind a prefix command (`time "$vps_ssh"`),
whose stdin then goes unchecked; nor a call after a spelling that throws off the
blanking, such as `(( x << 2 ))`, read as a heredoc, or `$'it\\'s'`."""

import re
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
WRAPPER = REPO / "ops/lib/vps-ssh"

# A call where a command starts (the line's start, or after a pipe, `;`, `&&`, `$(`,
# `{`, `!`, or a keyword such as `if` or `exec`): a bare ssh followed by what a call
# passes first (an option, a quoted or variable host, or user@host), or the wrapper's
# variable.
CALL = re.compile(
    r"(?:^|[;&|({!]|\$\(|\b(?:if|then|else|do|exec|while|until))\s*"
    r"(?:(?P<bare>ssh)(?=\s+(?:-|[\"'$]|\S*@))"
    r"|(?P<wrapped>\"\$\{?(?:vps_ssh|VPS_SSH)\}?\"))"
)
REDIRECT = re.compile(r"<(?!\()")
# A heredoc's start, not a here-string's (`<<<`): its delimiter, quoted or not.
HEREDOC = re.compile(r"(?<!<)<<(-?)\s*(['\"]?)(\w+)\2(?!<)")
LONE_VARIABLE = re.compile(r"\"\$\{?\w+\}?\"")
# What may come after a call's name before a stdin flag: the wrapper's mode.
STDIN_FLAG = re.compile(r"(?:\s+--no-keepalive)?\s+(?:-[nt]\b|--interactive\b)")


def blank(source: str) -> str:
    """`source` with comments, heredoc bodies and quoted text turned to spaces,
    keeping newlines, quote marks, quoted lone variables and the code in a `$(...)`
    inside quotes, so each character stays where it was."""
    out = list(source)
    # Each frame: ["code", open parens, whether a `$(` opened it] or ["sq"] / ["dq"].
    stack: list[list] = [["code", 0, False]]
    heredocs: list[tuple[bool, str]] = []
    i, n = 0, len(source)

    def mask(start: int, end: int) -> None:
        for j in range(start, end):
            if out[j] != "\n":
                out[j] = " "

    while i < n:
        c, top = source[i], stack[-1]
        if c == "\n" and heredocs:
            # The bodies start on the next line and end at each delimiter's line.
            i += 1
            for strip_tabs, word in heredocs:
                while i < n:
                    end = source.find("\n", i)
                    end = n if end < 0 else end
                    line = source[i:end]
                    mask(i, end)
                    i = end + 1
                    if (line.lstrip("\t") if strip_tabs else line) == word:
                        break
            heredocs.clear()
            continue
        if top[0] == "sq":
            if c == "'":
                stack.pop()
            else:
                mask(i, i + 1)
            i += 1
        elif top[0] == "dq":
            if c == "\\":
                mask(i, i + 2)
                i += 2
            elif c == '"':
                stack.pop()
                i += 1
            elif source.startswith("$(", i):
                stack.append(["code", 0, True])
                i += 2
            else:
                mask(i, i + 1)
                i += 1
        else:
            word_start = i == 0 or source[i - 1] in " \t\n;&|()"
            if c == "\\":
                i += 2
            elif c == "#" and word_start:
                end = source.find("\n", i)
                end = n if end < 0 else end
                mask(i, end)
                i = end
            elif c == "'":
                stack.append(["sq"])
                i += 1
            elif c == '"':
                lone = LONE_VARIABLE.match(source, i)
                if lone:
                    i = lone.end()
                else:
                    stack.append(["dq"])
                    i += 1
            elif source.startswith("$(", i):
                stack.append(["code", 0, True])
                i += 2
            elif c == "(":
                top[1] += 1
                i += 1
            elif c == ")":
                if top[1] == 0 and top[2]:
                    stack.pop()
                elif top[1] > 0:
                    top[1] -= 1
                i += 1
            elif heredoc := HEREDOC.match(source, i):
                heredocs.append((heredoc.group(1) == "-", heredoc.group(3)))
                i = heredoc.end()
            else:
                i += 1
    return "".join(out)


def calls(source: str) -> list[tuple[int, str, str, str]]:
    """Each call in `source`: its first line, `bare` or `wrapped`, and the statement's
    text before and after the call's name."""
    found = []
    joined, raw, start = "", "", 0
    for number, (line, code) in enumerate(
        zip(source.splitlines(), blank(source).splitlines()), 1
    ):
        if not joined:
            start = number
        joined += code + " "
        raw += line + " "
        if code.rstrip().endswith(("|", "\\")):
            joined = joined.rstrip().removesuffix("\\")
            raw = raw[: len(joined)]
            continue
        for call in CALL.finditer(joined):
            kind = "bare" if call.group("bare") else "wrapped"
            at = call.start(kind)
            found.append((start, kind, raw[:at], raw[call.end() :]))
        joined, raw = "", ""
    return found


def unset_stdin(source: str) -> list[int]:
    """The line of each call in `source` whose stdin isn't set."""
    found = []
    for line, _, before, after in calls(source):
        # A pipe into it, not `||`, which runs it on its own stdin.
        piped = re.search(r"(?<!\|)\|$", before.rstrip().removesuffix("$(").rstrip())
        if not (piped or STDIN_FLAG.match(after) or REDIRECT.search(after)):
            found.append(line)
    return found


def bare_ssh(source: str) -> list[int]:
    """The line of each bare `ssh` call in `source`."""
    return [line for line, kind, _, _ in calls(source) if kind == "bare"]


def misheld_wrapper(source: str) -> list[int]:
    """The line of each place `source` holds the wrapper's path in a name the rules
    don't read, or runs it by its path."""
    allowed = re.compile(r"\s*(?:vps_ssh|VPS_SSH)=")
    holds = re.compile(r"\s*(?:\w+=|(?:exec\s+)?\"?\$).*lib/vps-ssh")
    return [
        number
        for number, (line, code) in enumerate(
            zip(source.splitlines(), blank(source).splitlines()), 1
        )
        if code.strip() and holds.match(line) and not allowed.match(line)
    ]


def owner_scripts() -> list[Path]:
    """The shell scripts under ops/ the owner runs: all but ops/remote/."""
    scripts = []
    for path in sorted((REPO / "ops").rglob("*")):
        if not path.is_file() or (REPO / "ops/remote") in path.parents:
            continue
        try:
            text = path.read_text()
        except UnicodeDecodeError:
            continue
        first = text.split("\n", 1)[0]
        if path.suffix == ".sh" or (first.startswith("#!") and "sh" in first):
            scripts.append(path)
    return scripts


def in_callers(rule) -> list[str]:
    """`path:line` for each line `rule` finds in the owner's scripts but the
    wrapper, whose stdin is its caller's."""
    return [
        f"{path.relative_to(REPO)}:{line}"
        for path in owner_scripts()
        if path != WRAPPER
        for line in rule(path.read_text())
    ]


def test_unset_stdin_finds_an_ssh_call_with_nothing_on_its_stdin():
    source = (
        'host_key=$(ssh -o BatchMode=yes "root@$h" cat key.pub | cut -d" " -f1)\n'
        "# ssh root@h uptime\n"
        'ssh -o BatchMode=yes "root@$h" "test -f $1" < /dev/null\n'
        'out=$(ssh -o BatchMode=yes "root@$h" \\\n'
        '  "check $env" < /dev/null 2>&1)\n'
        'printf "%s" "$x" |\n'
        '  ssh "root@$h" "bash -s"\n'
        '{ printf "%s\\n" "$s"; cat "$f"; } | ssh "root@$h" "bash -s"\n'
        'ssh -n "root@$h" uptime\n'
        'ssh "root@$h" "bash -s" <<<"$script"\n'
        'ssh-keygen -q -t ed25519 -f "$dir/key"\n'
        'ssh "root@$h" uptime\n'
        'warn "ssh root@$h failed; reads the server in one ssh round"\n'
        "  ssh round (ops/remote/deploy-facts.sh); notes a Caddy newer\n"
        'exec ssh -t "root@$h" "$remote"\n'
        'if ! ssh "root@$h" true; then :; fi\n'
        'remote_has x || ssh "root@$h" fix\n'
        "remote_has x ||\n"
        '  ssh "root@$h" fix\n'
    )
    assert unset_stdin(source) == [1, 12, 16, 17, 18]


def test_unset_stdin_checks_the_wrappers_calls_too():
    source = (
        '"$vps_ssh" "root@$h" uptime\n'
        '"$VPS_SSH" "root@$h" "test -f $1" < /dev/null\n'
        'facts=$("$vps_ssh" "root@$h" "bash -s" < "$f") || die x\n'
        'exec "$vps_ssh" --interactive "root@$h" "$remote"\n'
        '"$vps_ssh" --no-keepalive "root@$h" install < "$binary"\n'
        '"$vps_ssh" --no-keepalive "root@$h" install\n'
        'cat x | "$VPS_SSH" "root@$h" "bash -s"\n'
        'if ! "${VPS_SSH}" "root@$h" true; then :; fi\n'
    )
    assert unset_stdin(source) == [1, 6, 8]


def test_bare_ssh_finds_calls_but_not_text_that_names_ssh():
    source = (
        'ssh -o BatchMode=yes "root@$h" true < /dev/null\n'
        '"$vps_ssh" "root@$h" true < /dev/null\n'
        'note "Log in once by hand (ssh root@$VPS_HOST), then rerun."\n'
        'warn "failed; ssh root@$h by hand to see why"\n'
        "say 'run: ssh -t root@host journalctl'\n"
        "cat <<'EOF'\n"
        "usage: run\n"
        "  ssh -t root@HOST journalctl -u x\n"
        "EOF\n"
        "cat <<-END\n"
        "\t(ssh root@$h)\n"
        "\tEND\n"
        'out="$(ssh "root@$h" uptime < /dev/null)"\n'
        "x=1 # then ssh root@h\n"
        "ssh-keygen -t ed25519\n"
    )
    assert bare_ssh(source) == [1, 13]


def test_blank_keeps_each_character_where_it_was():
    source = "a 'b c' \"$x\" \"d $(e 'f') g\" # h\ncat <<EOF\nbody\nEOF\nz\n"
    blanked = blank(source)
    assert len(blanked) == len(source)
    assert blanked.splitlines() == [
        "a '   ' \"$x\" \"  $(e ' ')  \"    ",
        "cat <<EOF",
        "    ",
        "   ",
        "z",
    ]


def test_the_scripts_checked_include_the_ones_that_call_ssh():
    names = {str(path.relative_to(REPO)) for path in owner_scripts()}
    assert {
        "ops/provision-vps",
        "ops/provision-vps.d/helpers.sh",
        "ops/provision-vps.d/staging.sh",
        "ops/provision-vps.d/production.sh",
        "ops/deploy-production",
        "ops/field-test-key",
        "ops/audit-vps",
        "ops/db",
        "ops/lib/vps-ssh",
    } <= names
    assert not any(name.startswith("ops/remote/") for name in names)


def test_every_ssh_call_the_owner_runs_goes_through_the_wrapper():
    found = in_callers(bare_ssh)
    assert not found, (
        "call ops/lib/vps-ssh (held in vps_ssh, or VPS_SSH in provision-vps) rather "
        "than ssh, so a call whose connection died ends rather than hanging: "
        + ", ".join(found)
    )


def test_every_ssh_call_the_owner_runs_sets_its_stdin():
    found = in_callers(unset_stdin)
    assert not found, (
        "ssh forwards its stdin, so a call with none reads the owner's terminal; "
        "give it `< /dev/null` (or what it should read): " + ", ".join(found)
    )


def test_misheld_wrapper_finds_other_names_and_calls_by_path():
    source = (
        'vps_ssh="$(dirname "$0")/lib/vps-ssh"\n'
        'VPS_SSH="$here/lib/vps-ssh"\n'
        'ssh_cmd="$(dirname "$0")/lib/vps-ssh"\n'
        '"$here/lib/vps-ssh" "root@$h" true < /dev/null\n'
        'exec "$(dirname "$0")/lib/vps-ssh" --interactive "root@$h"\n'
        'die "ops/lib/vps-ssh is missing"\n'
        "# ssh_cmd=$here/lib/vps-ssh\n"
    )
    assert misheld_wrapper(source) == [3, 4, 5]


def test_the_wrapper_is_held_only_in_the_names_the_rules_read():
    found = in_callers(misheld_wrapper)
    assert not found, (
        "name ops/lib/vps-ssh only in `vps_ssh=...` or `VPS_SSH=...`, and call it "
        'as "$vps_ssh", so these rules see each call: ' + ", ".join(found)
    )
