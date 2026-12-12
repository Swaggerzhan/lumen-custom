"""Run with `python3 tests/diff_cursor.py [path/to/lumen]`. Requires Git and tmux."""

import argparse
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
    env = {
        "HOME": str(root),
        "LANG": "C.UTF-8",
        "PATH": os.environ["PATH"],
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

    def keys(*seq):
        run(*tmux, "send-keys", "-t", "review", *seq)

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

    def note(comment):
        keys("i")
        wait("editor", lambda text, _: "Enter save" in text)
        keys("-l", comment)
        wait("typed comment", lambda text, _: comment in text)
        keys("Enter")
        wait("editor closed", lambda text, _: "Enter save" not in text)

    try:
        command = 'exec "$1" diff --wrap --focus a.txt > "$2"'
        run(*tmux, "new-session", "-d", "-s", "review", "-x", "120", "-y", "43",
            "-c", str(repo), "/bin/sh", "-c", command, "sh", str(binary), str(output))

        at(2, "A-002")
        at(3, "A-003", "j")
        at(4, "A-004A-004", "j")
        at(7, "added-1", "m")
        at(8, "added-2", "j")
        at(14, "A-012changed-12", "m")
        at(7, "added-1", "n")

        # 40 rows of code: stay still on rows 11–30, then scroll by one.
        at(1, "A-001A-001", "g", "g")
        at(30, "A-028A-028", *("j" * 29))
        at(30, "A-029A-029", "j")
        at(30, "A-038A-038", *("j" * 9))
        at(11, "A-019A-019", *("k" * 19))
        at(11, "A-018A-018", "k")
        keys("C-w", "h", "j")
        wait("tree focus", lambda _, cursor: not cursor)
        at(11, "A-018A-018", "C-w", "l")
        at(40, "A-106A-106", "G")
        note("review-insert")

        at(1, "A-001A-001", "g", "g")
        at(2, "A-002", "n")
        # Drag over unchanged lines in the left gutter, outside the deletion.
        keys("-l", "\x1b[<0;35;5M\x1b[<32;35;6M\x1b[<0;35;6m")
        wait("copy selection tooltip", lambda text, _: " copy " in text)
        note("review-delete")

        at(1, "B-001", "C-w", "h", "Enter")
        run(*tmux, "resize-window", "-t", "review", "-x", "120", "-y", "12")
        wait("short viewport", lambda text, _: len(text.splitlines()) == 12)
        at(5, "B-003", "j", "j")  # B-002 wraps to three screen rows.
        at(5, "B-019", *("j" * 16))
        at(9, "B-100", "G")
        at(1, "C-001", "C-w", "h", "j", "Enter")
        at(5, "C-040", *("j" * 39))
        note("deleted-file")

        if output.read_bytes():
            raise AssertionError("Review printed before q")
        keys("q")
        deadline = time.monotonic() + 6
        while not output.read_bytes().endswith(b"\n") and time.monotonic() < deadline:
            time.sleep(0.04)
        expected = (
            f"Compare: {base} -> working tree\n\n"
            "a.txt:5-6 (working tree)\nreview-insert\n\n"
            f"a.txt:2-3 ({base})\nreview-delete\n\n"
            f"c.txt:1-99 ({base})\ndeleted-file\n"
        )
        actual = output.read_text()
        if actual != expected:
            raise AssertionError(f"Expected {expected!r}, got {actual!r}")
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
    print("PASS: diff cursor, scrolling, focus, and hunk-only review export")
