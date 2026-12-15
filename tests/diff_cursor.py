"""Run with `python3 tests/diff_cursor.py [path/to/lumen]`. Requires Git and tmux."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time


SGR = re.compile(r"\x1b\[([\d;:]*)m")


def read_screen(capture):
    """Return plain text and underlined code by screen row (row zero is the border)."""
    underlined = False
    cursor = {}
    for row, line in enumerate(capture.splitlines()):
        parts = SGR.split(line)
        for i in range(0, len(parts), 2):
            if underlined and parts[i].strip():
                cursor[row] = cursor.get(row, "") + parts[i].strip()
            if i + 1 == len(parts):
                break
            codes = iter(parts[i + 1].split(";"))
            for code in codes:
                if code in ("", "0", "24"):
                    underlined = False
                elif code == "4":
                    underlined = True
                elif code in ("38", "48", "58"):
                    # A color component of 4 or 24 is not an underline command.
                    for _ in range(3 if next(codes, "") == "2" else 1):
                        next(codes, None)
    return SGR.sub("", capture), cursor


def check_diff(binary, root):
    repo = root / "repo"
    repo.mkdir()
    output = root / "review"
    # Never talk to a live OpenCode service. Record successful prompts outside the repo.
    opencode = root / "opencode"
    opencode.write_text(r"""#!/bin/sh
set -eu
if test "$1" = --session; then
    test "$#" -eq 2
    test -t 0
    test -t 1
    printf 'OpenCode TUI: %s\n' "$2"
    IFS= read -r command
    test "$command" = /exit || exit 7
    exit 0
fi
test "$1" = api
case "$2:$3" in
    get:/api/location*) echo '{"project":{"id":"fork","directory":"/test-root"}}' ;;
    'get:/api/session?directory=%2Ftest-root&parentID=null&archived=false')
        echo '{"data":[
            {"id":"ses_1","title":"Alpha","projectID":"upstream"},
            {"id":"ses_2","title":"Beta"},
            {"id":"ses_a0123456789","title":"缓存更新 · 同步检查"}
        ],"cursor":{}}' ;;
    post:/api/session/*/prompt)
        if test -f "$HOME/reject"; then echo 'HTTP 503' >&2; exit 1; fi
        test "$4" = --data
        printf '%s\t%s\n' "$3" "$5" >> "$HOME/prompts" ;;
    *) exit 1 ;;
esac
""")
    opencode.chmod(0o700)
    prompts = root / "prompts"
    prompts.touch()
    env = {
        "HOME": str(root),
        "LANG": "C.UTF-8",
        "PATH": str(root) + os.pathsep + os.environ["PATH"],
        "SHELL": "/bin/sh",
        "TERM": "xterm-256color",
    }

    def run(*args, check=True):
        return subprocess.run(
            args, cwd=repo, env=env, capture_output=True, text=True, check=check
        ).stdout

    def write(name, lines):
        (repo / name).write_text("\n".join(lines) + "\n")

    run("git", "init", "-q", "-b", "main")
    old = [f"A-{i:03d}" for i in range(1, 107)]
    write("a.txt", old)
    write("c.txt", [f"C-{i:03d}" for i in range(1, 100)])
    cache_file = "review_session_cache.rs"
    write(cache_file, ["old"])
    run("git", "add", ".")
    run("git", "-c", "user.name=Tester", "-c", "user.email=test@example.com",
        "commit", "-qm", "base")
    base = run("git", "rev-parse", "HEAD").strip()[:7]

    # Three separate hunks: deletion, insertion, and paired replacement.
    write("a.txt", old[:1] + old[3:6] + ["added-1", "added-2"] + old[6:11]
          + ["changed-12", "changed-13"] + old[13:])
    write("b.txt", [f"B-{i:03d}" + ("x" * 180 if i == 2 else "") for i in range(1, 101)])
    (repo / "c.txt").unlink()

    # Use a private server, so the test never sends keys to the user's tmux.
    tmux = ["tmux", "-u", "-f", "/dev/null", "-S", str(root / "socket")]

    def start(focus, cwd=repo, *, mouse=False):
        mouse_flag = "--mouse" if mouse else ""
        command = f'exec "$1" diff --wrap {mouse_flag} --focus "$2" > "$3"'
        run(*tmux, "new-session", "-d", "-s", "review", "-x", "120", "-y", "43",
            "-c", str(cwd), "/bin/sh", "-c", command, "sh", str(binary), focus, str(output))

    def keys(*seq):
        run(*tmux, "send-keys", "-t", "review", *seq)

    def quit_and_check(expected):
        if output.read_bytes():
            raise AssertionError("Review printed before q")
        keys("q")
        deadline = time.monotonic() + 6
        while run(*tmux, "list-sessions", check=False):
            if time.monotonic() >= deadline:
                raise AssertionError("Lumen did not exit after q")
            time.sleep(0.04)
        actual = output.read_text()
        if actual != expected:
            raise AssertionError(f"Expected {expected!r}, got {actual!r}")

    def wait(label, predicate):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            capture = run(*tmux, "capture-pane", "-pet", "review", check=False)
            text, cursor = read_screen(capture)
            if text and predicate(text, cursor):
                return
            time.sleep(0.04)
        raise AssertionError(f"Expected {label}; cursor: {cursor}\n{text}")

    def at(row, code, *seq):
        if seq:
            keys(*seq)
        wait(f"{code} at row {row}", lambda _, cursor: cursor == {row: code})

    def note(comment, cursor):
        keys("i")
        wait(f"editor at {cursor}", lambda text, _: "Enter save" in text
             and f"Cursor: {cursor}" in text)
        keys("-l", comment)
        wait("typed comment", lambda text, _: comment in text)
        keys("Enter")
        wait("editor closed", lambda text, _: "Enter save" not in text)

    def queued(session, review, count):
        wait("queued review", lambda text, _: "Review queued in OpenCode" in text)
        lines = prompts.read_text().splitlines()
        path, payload = lines[-1].split("\t", 1)
        expected = {"text": "User Review 意见如下：\n\n" + review, "delivery": "queue"}
        if (len(lines), path, json.loads(payload)) != (
            count, f"/api/session/{session}/prompt", expected
        ):
            raise AssertionError(f"Unexpected prompts: {lines}")

    def leave_opencode(session, command="/exit"):
        wait(f"OpenCode TUI for {session}", lambda text, _: f"OpenCode TUI: {session}" in text)
        assert run(*tmux, "display-message", "-pt", "review", "#{mouse_any_flag}").strip() == "0"
        keys(command, "Enter")

    def check_open_session():
        start("a.txt")
        at(2, "A-002")
        at(30, "A-032A-032", *("j" * 32))
        keys("e")
        wait("open session picker", lambda text, _: "Enter open" in text)
        keys("Escape")
        wait("cancelled open", lambda text, cur: "Enter open" not in text
             and "S: [" not in text and cur == {30: "A-032A-032"})
        keys("e")
        wait("open session picker", lambda text, _: "Enter open" in text)
        keys("j", "j", "Enter")
        leave_opencode("ses_a0123456789")
        wait("same cursor and selected session", lambda text, cur:
             "S: [23456789] 缓存更新" in text and cur == {30: "A-032A-032"})
        assert run(*tmux, "display-message", "-pt", "review", "#{mouse_any_flag}").strip() == "0"

        keys("e")
        leave_opencode("ses_a0123456789", "fail")
        wait("OpenCode exit error", lambda text, _: "exit status: 7" in text)
        at(30, "A-033A-033", "Enter", "j")
        quit_and_check("")

    def check_immediate_review():
        # A fresh invocation must not reuse the previous invocation's session.
        prompts.write_text("")
        run("git", "branch", "-m", "feature/refresh-reviews")
        write(cache_file, ["after"])
        start(cache_file)
        at(1, "oldafter")
        keys("I")
        wait("immediate editor", lambda text, _: "Enter send" in text)
        draft = "检查缓存" + "中" * 60 + "END"
        keys("-l", draft)
        wait("soft-wrapped draft", lambda text, _: "检查缓存" in text and "END" in text
             and text.count("中") == 60)
        keys("C-j")
        keys("-l", "请修改")
        keys("Enter")
        wait("new session picker", lambda text, _: "Enter send" in text and "缓存更新" in text)
        keys("j", "j", "Enter")
        review = (f"Compare: {base} -> working tree\n\n{cache_file}:1 (working tree)\n"
                  f"Cursor: new L1\n{draft}\n请修改")
        queued("ses_a0123456789", review, 1)

        keys("S")
        wait("switch picker", lambda text, _: "Enter use session" in text)
        keys("k", "Escape")
        wait("cancelled switch", lambda text, _: "Enter use session" not in text
             and "S: [23456789] 缓存更新" in text)

        # tmux briefly shows the clipped previous frame on resize. Wait for the
        # right edge to be redrawn before checking the wide characters.
        for width in (120, 100, 90, 80, 75, 64):
            run(*tmux, "resize-window", "-t", "review", "-x", str(width), "-y", "28")
            wait(f"session and hunk count at {width} columns",
                 lambda text, _: all(part in text.splitlines()[-1]
                                     for part in ("S: [23456789] 缓存", "(1/1 hunk)", "? help")))

        write(cache_file, ["newer"])
        time.sleep(1.1)  # Longer than the file watcher's 500 ms debounce.
        at(1, "oldafter")
        at(1, "oldnewer", "r")
        wait("session after manual refresh", lambda text, _: "S: [23456789] 缓存" in text)
        keys("s")
        wait("nothing saved", lambda text, _: "No annotations to send" in text)
        keys("Enter")
        wait("closed notice", lambda text, _: "No annotations to send" not in text)
        quit_and_check("")
        if len(prompts.read_text().splitlines()) != 1:
            raise AssertionError("Immediate comment sent more than once")

    def check_line_search():
        folder = repo / "src"
        folder.mkdir()
        write("src/task.txt", ["ijk-first", "ijk-second", "ijk-third"])
        start("a.txt", folder)
        at(2, "A-002")
        assert run(*tmux, "display-message", "-pt", "review", "#{mouse_any_flag}").strip() == "0"
        at(30, "A-032A-032", *("j" * 32))

        def prompt_at(text, query, cursor, counter=""):
            for y, line in enumerate(text.splitlines()):
                if f"❯ {query} " not in line or counter not in line:
                    continue
                actual = run(*tmux, "display-message", "-pt", "review",
                             "#{cursor_flag} #{cursor_x} #{cursor_y}").strip()
                if cursor is None:
                    return actual.startswith("0 ")
                x = line.index("❯ ") + 2 + cursor
                return actual == f"1 {x} {y}"
            return False

        def selected(position, code, cursor=3):
            wait(f"search result {code}, cursor={cursor}", lambda text, _:
                 prompt_at(text, "ijk", cursor, f"{position}/3")
                 and f"▸ task.txt: {code}" in text and f"▌   {position} {code}" in text)

        keys("Space", "f", "l", "x")
        wait("line search waits for a command", lambda text, _:
             any("❯  " in line and "0/0" in line for line in text.splitlines()))
        keys("i", "ijk")
        selected(1, "ijk-first")
        keys("Down", "C-p")
        selected(2, "ijk-second")
        keys("Up", "C-n")
        selected(1, "ijk-first")
        keys("Escape")
        selected(1, "ijk-first", None)
        keys("j", "j", "k")
        selected(2, "ijk-second", None)
        keys("h", "h", "l", "i")
        selected(2, "ijk-second", 2)
        keys("Left", "Left", "Left", "Right")
        selected(2, "ijk-second", 1)
        keys("Right", "Right")
        selected(2, "ijk-second")
        keys("Escape")
        selected(2, "ijk-second", None)
        at(30, "A-032A-032", "Escape")

        # Enter from the sidebar selects the new file and focuses its reading cursor.
        at(2, "ijk-second", "1", "Space", "f", "l", "i", "ijk", "Down", "Enter")
        keys("Space", "f", "l", "i", "004", "Escape")
        wait("keep the query in command mode", lambda text, _: prompt_at(text, "004", None))
        keys("A", "BSpace", "前")
        wait("cursor after a wide character", lambda text, _: prompt_at(text, "前004", 2))
        keys("BSpace", "A")
        wait("prepend before the query", lambda text, _: prompt_at(text, "A004", 1))
        keys("Escape")
        wait("keep the prefix", lambda text, _: prompt_at(text, "A004", None))
        keys("i", "-")
        wait("unchanged New line after deletions", lambda text, _:
             prompt_at(text, "A-004", 2) and "▸ ../a.txt: A-004" in text
             and "▌   2 A-004" in text and "A-002" not in text)
        keys("Escape")
        wait("normal mode", lambda text, _: prompt_at(text, "A-004", None))
        at(1, "A-004A-004", "Enter")
        at(2, "A-002", "C-w", "h", "Enter")

        keys("Space", "f", "l", "A", "A-002")
        wait("removed line excluded", lambda text, _: "no matches" in text and "0/0" in text)
        keys("Enter", "Escape")
        wait("no jump without a match", lambda text, _: prompt_at(text, "A-002", None))
        at(2, "A-002", "q")
        keys("C-f", "A-002")
        wait("Ctrl+F still finds Old lines", lambda text, _: "a.txt:2  A-002" in text)
        at(1, "A-002", "Enter")
        quit_and_check("")

    try:
        start("a.txt", mouse=True)
        at(2, "A-002")
        assert run(*tmux, "display-message", "-pt", "review", "#{mouse_any_flag}").strip() == "1"
        at(3, "A-003", "j")
        at(4, "A-004A-004", "j")
        at(7, "added-1", "m")
        at(8, "added-2", "j")
        at(14, "A-012changed-12", "m")
        at(7, "added-1", "M")
        at(8, "added-2", "n", "j")  # No search: n must not change hunks.

        at(14, "A-012changed-12", "/", "changed", "Enter")
        at(15, "A-013changed-13", "n")
        at(14, "A-012changed-12", "N")
        at(15, "A-013changed-13", "Up")
        at(14, "A-012changed-12", "Down")
        at(7, "added-1", "M")  # The search landed in the third hunk.
        keys("Escape")
        wait("search cleared", lambda text, _: "(2/3 hunks)" in text)

        # 40 rows of code: stay still on rows 11–30, then scroll by one.
        at(1, "A-001A-001", "g", "g")
        at(30, "A-028A-028", *("j" * 29))
        wait("last hunk retained on context lines", lambda text, _: "(3/3 hunks)" in text)
        at(30, "A-029A-029", "j")
        at(30, "A-038A-038", *("j" * 9))
        at(11, "A-019A-019", *("k" * 19))
        at(11, "A-018A-018", "k")
        keys("C-w", "h", "j")
        wait("tree focus", lambda _, cursor: not cursor)
        at(11, "A-018A-018", "C-w", "l")
        at(8, "added-2", *("k" * 12))
        wait("focus follows the cursor into the end of a hunk", lambda text, _: "(2/3 hunks)" in text)
        at(40, "A-106A-106", "G")
        note("review-insert", "new L106")

        at(1, "A-001A-001", "g", "g")
        at(2, "A-002", "M")
        # Drag over unchanged lines in the left gutter, outside the deletion.
        keys("-l", "\x1b[<0;35;5M\x1b[<32;35;6M\x1b[<0;35;6m")
        wait("copy selection tooltip", lambda text, _: " copy " in text)
        note("review-delete", "new L2")

        saved = (
            f"Compare: {base} -> working tree\n\n"
            "a.txt:5-6 (working tree)\nCursor: new L106\nreview-insert\n\n"
            f"a.txt:2-3 ({base})\nCursor: new L2\nreview-delete"
        )
        keys("a")
        wait("saved annotations", lambda text, _: "Annotations" in text and "review-delete" in text)
        keys("Escape")
        wait("closed annotations", lambda text, _: "Annotations" not in text)
        keys("I")
        wait("immediate editor", lambda text, _: "Enter send" in text)
        keys("-l", "cancel-me")
        keys("Enter")
        wait("first send picker", lambda text, _: "Alpha" in text and "Beta" in text)
        keys("Escape")
        wait("draft after cancel", lambda text, _: "cancel-me" in text and "Alpha" not in text)
        keys("Escape")
        wait("discarded draft", lambda text, _: "cancel-me" not in text)
        keys("s")
        wait("batch picker", lambda text, _: "Alpha" in text and "Beta" in text)
        keys("j", "Enter")
        queued("ses_2", saved, 1)
        keys("e")
        leave_opencode("ses_2")
        wait("return to review", lambda text, _: "S: [ses_2] Beta" in text)
        assert run(*tmux, "display-message", "-pt", "review", "#{mouse_any_flag}").strip() == "1"

        # Sending just the draft reuses Beta. A failed request must not lose the draft.
        (root / "reject").touch()
        keys("I")
        wait("immediate editor", lambda text, _: "Enter send" in text and "Beta" in text)
        keys("-l", "fix-deletion")
        keys("Enter")
        wait("send failure", lambda text, _: "HTTP 503" in text)
        keys("Escape")
        wait("retry draft", lambda text, _: "fix-deletion" in text and "HTTP 503" not in text)
        (root / "reject").unlink()
        keys("Enter")
        queued("ses_2", f"Compare: {base} -> working tree\n\na.txt:2-3 ({base})\n"
               "Cursor: new L2\nfix-deletion", 2)
        wait("draft removed", lambda text, _: "fix-deletion" not in text and "Enter send" not in text)

        keys("S")
        wait("session switch", lambda text, _: "Enter use session" in text)
        keys("k", "Enter")
        wait("switched without sending", lambda text, _: "S: [ses_1] Alpha" in text)
        at(1, "B-001", "C-w", "h", "Enter")
        b = repo / "b.txt"
        b.write_text(b.read_text().replace("B-001", "reloaded"))
        at(1, "reloaded", "r")
        wait("session after reload", lambda text, _: "S: [ses_1] Alpha" in text)
        run(*tmux, "resize-window", "-t", "review", "-x", "120", "-y", "12")
        wait("short viewport", lambda text, _: len(text.splitlines()) == 12)
        at(5, "B-003", "j", "j")  # B-002 wraps to three screen rows.
        at(5, "B-019", *("j" * 16))
        at(9, "B-100", "G")
        at(1, "C-001", "C-w", "h", "j", "Enter")
        at(5, "C-040", *("j" * 39))
        note("deleted-file", "old L40")

        saved += f"\n\nc.txt:1-99 ({base})\nCursor: old L40\ndeleted-file"
        keys("s")
        queued("ses_1", saved, 3)
        quit_and_check(saved + "\n")
        check_open_session()
        assert len(prompts.read_text().splitlines()) == 3
        check_immediate_review()
        check_line_search()
    finally:
        run(*tmux, "kill-server", check=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    default = Path(__file__).resolve().parents[1] / "target/release/lumen"
    parser.add_argument("binary", nargs="?", type=Path, default=default)
    binary = parser.parse_args().binary.resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error(f"Not executable: {binary}. Build with cargo build --release first.")
    with tempfile.TemporaryDirectory(prefix="lumen-cursor-") as tmp:
        check_diff(binary, Path(tmp))
    print("PASS: diff cursor, scrolling, focus, line search, review export, OpenCode sessions and delivery")
