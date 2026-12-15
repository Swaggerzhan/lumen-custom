"""Run with `python3 tests/diff_cursor.py [path/to/lumen]`. Requires Git and tmux."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import unicodedata
from urllib.parse import parse_qs, urlsplit


SGR = re.compile(r"\x1b\[([\d;:]*)m")


def fake_opencode():
    root = Path(os.environ["HOME"])
    args = sys.argv[1:]

    def record(name, value):
        with (root / name).open("a") as stream:
            stream.write(json.dumps(value, ensure_ascii=False) + "\n")

    def load(name, default):
        path = root / name
        return json.loads(path.read_text()) if path.exists() else default

    def reply(value):
        print(json.dumps(value, ensure_ascii=False), flush=True)

    def unexpected():
        record("unexpected", args)
        sys.exit(2)

    record("api_calls", args)
    if len(args) < 3 or args[0] != "api":
        unexpected()
    method, target = args[1:3]
    url = urlsplit(target)
    query = parse_qs(url.query)
    path = url.path
    if method == "get" and len(args) != 3:
        unexpected()
    if method == "get" and path == "/api/location":
        reply({"project": {"id": "fork", "directory": "/test-root"}})
    elif method == "get" and target == (
        "/api/session?directory=%2Ftest-root&parentID=null&archived=false"
    ):
        reply({"data": [
            {"id": "ses_1", "title": "Alpha", "projectID": "upstream"},
            {"id": "ses_2", "title": "Beta"},
            {"id": "ses_a0123456789", "title": "缓存更新 · 同步检查"},
        ], "cursor": {}})
    elif method == "get" and path == "/api/session/active":
        reply({"data": load("active.json", {})})
    elif method == "get" and path == "/api/event":
        parent = os.getppid()
        with (root / "events").open() as events:
            events.seek(0, os.SEEK_END)
            print('data: {"id":"evt_connected","type":"server.connected",'
                  '"data":{}}\n', flush=True)
            record("streams", os.getpid())
            while os.getppid() == parent:
                line = events.readline()
                if line == "disconnect\n":
                    return
                if line:
                    try:
                        print("data: " + line.rstrip("\n") + "\n", flush=True)
                    except BrokenPipeError:
                        return
                else:
                    time.sleep(0.02)
    elif method == "get" and re.fullmatch(r"/api/session/[^/]+/message", path):
        messages = load("history.json", {}).get(path.split("/")[3], [])
        if "cursor" in query and "order" in query:
            unexpected()
        start = int(query.get("cursor", ["before+0"])[0].split("+")[1])
        end = start + 16
        cursor = {"next": f"before+{end}"} if len(messages) > end else {}
        reply({"data": list(reversed(messages))[start:end], "cursor": cursor})
    elif method == "get" and re.fullmatch(r"/api/session/[^/]+/inbox", path):
        folder = root / "inbox" / path.split("/")[3]
        reply({"data": [json.loads(item.read_text()) for item in sorted(folder.glob("*.json"))]})
    elif method == "post" and re.fullmatch(r"/api/session/[^/]+/prompt", path):
        if len(args) != 5 or args[3] != "--data":
            unexpected()
        payload = json.loads(args[4])
        if (root / "reject").exists():
            print("HTTP 503", file=sys.stderr)
            sys.exit(1)
        parent = os.getppid()
        while (root / "hold_prompt").exists():
            if os.getppid() != parent:
                return
            time.sleep(0.02)
        session = path.split("/")[3]
        item = {
            "id": payload.get("id", f"msg_review_{time.time_ns()}"),
            "sessionID": session, "type": "user", "delivery": "queue",
            "time": {"created": time.time_ns() // 1_000_000},
            "payload": {"text": payload["text"]},
        }
        folder = root / "inbox" / session
        folder.mkdir(parents=True, exist_ok=True)
        (folder / f"{item['id']}.json").write_text(json.dumps(item))
        with (root / "prompts").open("a") as prompts:
            prompts.write(path + "\t" + args[4] + "\n")
        reply({"data": item})
    else:
        unexpected()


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
    opencode.write_text(
        f"#!{sys.executable}\nimport runpy\n"
        f"runpy.run_path({str(Path(__file__).resolve())!r})['fake_opencode']()\n"
    )
    opencode.chmod(0o700)
    prompts = root / "prompts"
    prompts.touch()
    (root / "events").touch()
    hidden = ("HIDDEN_HISTORY_REASONING", "HIDDEN_HISTORY_TOOL", "HIDDEN_LIVE_REASONING",
              "HIDDEN_TOOL_INPUT", "HIDDEN_TOOL_OUTPUT", "FOREIGN_SESSION_TEXT")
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

    def records(name):
        path = root / name
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def store(name, value):
        path = root / name
        pending = path.with_suffix(".tmp")
        pending.write_text(json.dumps(value, ensure_ascii=False))
        pending.replace(path)

    def attached(text, label, state=None):
        footer = text.splitlines()[-1]
        return ("OpenCode Attach:" in footer or "OC [" in footer) and label in footer and (
            state is None or {"Idle": "○ Idle", "Active": "● Active"}[state] in footer
        )

    def chat_visible(text):
        return "OpenCode · [" in text and "❯" in text

    def chat_reading(text):
        return chat_visible(text) and " NORMAL ─┤" in text and run(
            *tmux, "display-message", "-pt", "review", "#{cursor_flag}"
        ).strip() == "1"

    def chat_status(text):
        for line in text.splitlines():
            if "╰" in line and "╯" in line:
                return line.split("╰", 1)[1].split("╯", 1)[0].strip("─ ")
        return None

    def input_at(text, draft, column, *, mode="INSERT", row=0):
        if f" {mode} ─┤" not in text:
            return False
        actual = run(*tmux, "display-message", "-pt", "review",
                     "#{cursor_flag} #{cursor_x} #{cursor_y}").strip()
        for y, line in enumerate(text.splitlines()):
            marker = f"❯ {draft}"
            if marker in line:
                prefix = line[:line.index(marker) + 2]
                x = sum(2 if unicodedata.east_asian_width(c) in ("W", "F") else 1
                        for c in prefix) + column
                return actual == f"1 {x} {y + row}"
        return False

    def emit(kind, session, **data):
        if kind == "session.status":
            active = json.loads((root / "active.json").read_text()) if (
                root / "active.json"
            ).exists() else {}
            if data["status"]["type"] == "idle":
                active.pop(session, None)
            else:
                active[session] = {"type": "running"}
            store("active.json", active)
        event = {"id": f"evt_{time.time_ns()}", "type": kind,
                 "data": {"sessionID": session, **data}}
        with (root / "events").open("a") as events:
            events.write(json.dumps(event, ensure_ascii=False) + "\n")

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
            if (root / "unexpected").exists():
                raise AssertionError(f"Unexpected OpenCode calls: {records('unexpected')}")
            capture = run(*tmux, "capture-pane", "-pet", "review", check=False)
            text, cursor = read_screen(capture)
            if any(part in text for part in hidden):
                raise AssertionError(f"Non-chat output leaked onto the screen:\n{text}")
            if text and predicate(text, cursor):
                return text, cursor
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

    def close_chat():
        keys("Escape")
        wait("chat reading mode", lambda text, _: chat_reading(text))
        keys("Escape")
        return wait("collapsed chat", lambda text, _: not chat_visible(text))

    def session_lists():
        return [call for call in records("api_calls") if call[:2] == ["api", "get"]
                and call[2].startswith("/api/session?")]

    def check_chat():
        session, label = "ses_a0123456789", "[23456789] 缓存更新"
        other, other_label = "ses_2", "[ses_2] Beta"
        initial_prompts = len(prompts.read_text().splitlines())
        model = {"id": "fake-model", "providerID": "fake-provider"}

        def user(mid, text, created):
            return {"id": mid, "type": "user", "time": {"created": created}, "text": text}

        def assistant(mid, text, created):
            return {
                "id": mid, "type": "assistant", "agent": "build", "model": model,
                "time": {"created": created, "completed": created + 1},
                "content": [
                    {"type": "reasoning", "text": "HIDDEN_HISTORY_REASONING"},
                    {"type": "tool", "id": "call_history", "name": "read",
                     "time": {"created": created, "completed": created + 1},
                     "state": {"status": "completed", "input": {},
                               "content": [{"type": "text", "text": "HIDDEN_HISTORY_TOOL"}]}},
                    {"type": "text", "text": text},
                ],
            }

        history = {
            session: [user("msg_history_user", "历史提问：缓存为什么失效？", 1),
                      assistant("msg_history_reply", "## 排查步骤\n\n历史回复：**先检查缓存键**。"
                                "\n\n> 先核对输入\n\n```rust\nlet key = cache.key();\n```", 2)],
            other: [user("msg_beta_history", "乙会话历史", 1)],
        }
        history[session][:0] = [user(f"msg_{i}", f"earlier-{i:02}", i - 20) for i in range(20)]
        for item in (root / "inbox").glob("*/*.json"):
            item.unlink()
        store("history.json", history)
        store("active.json", {})

        def picker(text):
            return all(title in text for title in ("Alpha", "Beta", "缓存更新"))

        def open_bound(session_label, predicate):
            before = len(session_lists())
            keys("e")
            result = wait("bound chat without picker", lambda text, _:
                          chat_visible(text) and session_label in text and not picker(text)
                          and predicate(text))
            assert len(session_lists()) == before, "Bound e fetched the session picker"
            return result

        def history_calls():
            return [call for call in records("api_calls") if call[:2] == ["api", "get"]
                    and call[2].startswith(f"/api/session/{session}/message")]

        streams_before = len(records("streams"))
        start("a.txt")
        at(2, "A-002")
        # tmux reports cursor visibility and position, but not its shape on older versions.
        run(*tmux, "pipe-pane", "-t", "review", 'cat > "$HOME/cursor-events"')

        def cursor_shape():
            shapes = re.findall(rb"\x1b\[(\d+) q", (root / "cursor-events").read_bytes())
            return shapes[-1] if shapes else None

        at(30, "A-032A-032", *("j" * 32))
        wait("unbound attach", lambda text, _: "OpenCode Attach: None" in text)
        keys("e")
        wait("chat session picker", lambda text, _: picker(text))
        keys("Escape")
        wait("cancelled chat picker", lambda text, cur: not picker(text)
             and "OpenCode Attach: None" in text and cur == {30: "A-032A-032"})
        keys("e")
        wait("chat session picker", lambda text, _: picker(text))
        keys("j", "j", "Enter")
        text, _ = wait("chronological history and focused input", lambda text, _:
                       chat_visible(text) and "历史提问：缓存为什么失效？" in text
                       and "历史回复：先检查缓存键。" in text and input_at(text, "", 0)
                       and attached(text, label, "Idle")
                       and len(records("streams")) > streams_before)
        assert text.index("历史提问") < text.index("历史回复")
        assert "▐ User" in text and "▐ 历史提问" in text and "▐ 历史回复" not in text
        assert "排查步骤" in text and "│ 先核对输入" in text and "┌─ rust " in text
        assert "let key = cache.key();" in text and "```" not in text and "## " not in text
        assert chat_status(text) == "" and "Enter 发送" not in text
        assert "earlier-00" not in text
        assert run(*tmux, "display-message", "-pt", "review", "#{mouse_any_flag}").strip() == "0"

        draft = "  缓存还会失效吗  "
        keys("-l", draft)
        keys("Left", "Left", "Left", "Left")
        wait("Chinese draft cursor", lambda text, _: input_at(text, draft, 12))
        keys("C-u", "C-u", "C-u")
        wait("load earlier page", lambda *_: any("cursor=before%2B16" in call[2]
             for call in records("api_calls")))
        keys("C-u", "C-u", "C-u")
        wait("earliest history without deleting draft", lambda text, _:
             "earlier-00" in text and "历史回复" not in text and input_at(text, draft, 12))
        keys("Escape")
        wait("block cursor at the same Chinese character", lambda text, _:
             input_at(text, draft, 12, mode="NORMAL") and cursor_shape() == b"2"
             and chat_status(text) == "")
        keys("i")
        wait("resume with a bar at the same position", lambda text, _:
             input_at(text, draft, 12) and cursor_shape() == b"6")
        for key, column in [("I", 2), ("a", 4), ("A", 18)]:
            keys("Escape")
            wait("normal mode keeps draft", lambda text, _: chat_reading(text) and draft in text)
            keys(key)
            wait(f"{key} resumes input at column {column}", lambda text, _:
                 input_at(text, draft, column) and "earlier-00" in text)
        keys("Left", "Left", "Left", "Left")
        wait("restored draft position", lambda text, _: input_at(text, draft, 12))
        closed, _ = close_chat()
        at(30, "A-032A-032")
        wait("default cursor shape restored", lambda *_: cursor_shape() == b"0")
        run(*tmux, "pipe-pane", "-t", "review")
        assert attached(closed, label, "Idle")
        footer = closed.splitlines()[-1].split("○ Idle")[0]
        loaded = history_calls()
        streams = records("streams")

        emit("session.status", session, status={"type": "busy"})
        active, _ = wait("Active while chat is closed", lambda text, cur:
                         attached(text, label, "Active") and not chat_visible(text)
                         and cur == {30: "A-032A-032"})
        assert active.splitlines()[-1].split("● Active")[0] == footer
        emit("session.status", session, status={"type": "idle"})
        idle, _ = wait("Idle while chat is closed", lambda text, cur:
                       attached(text, label, "Idle") and cur == {30: "A-032A-032"})
        assert idle.splitlines()[-1].split("○ Idle")[0] == footer
        assert history_calls() == loaded and records("streams") == streams
        open_bound(label, lambda text: input_at(text, draft, 12) and "earlier-00" in text)

        with (root / "events").open("a") as events:
            events.write("disconnect\n")
        wait("disconnected attachment", lambda text, _:
             attached(text, label) and "…" in text.splitlines()[-1])
        history[session].append(user("msg_offline", "断线期间收到的消息", 3))
        store("history.json", history)
        wait("reconnect preserves reading position", lambda text, _: "↓ 有新内容" in text
             and "earlier-00" in text and attached(text, label, "Idle"))
        keys("Escape")
        wait("reading after reconnect", lambda text, _: chat_reading(text))
        keys("C-d", "C-d", "C-d", "C-d", "C-d")
        wait("follow again from reading mode", lambda text, _:
             "断线期间收到的消息" in text and "↓ 有新内容" not in text)
        keys("i")

        emit("session.status", session, status={"type": "busy"})
        wait("busy chat", lambda text, _: attached(text, label, "Active")
             and chat_status(text) == "● Processing...")
        tail = '下一行 "quoted"\\path $(不执行)  '
        keys("Right", "Right", "Right", "Right")
        keys("-l", "\x1b[13;2u")  # Shift+Enter with the extended keyboard protocol.
        keys("-l", "第二行")
        keys("C-j")
        keys("-l", tail)
        wait("multiline plain-text draft", lambda text, _: draft in text and tail in text)
        keys("Escape")
        wait("normal mode on the last line", lambda text, _: chat_reading(text))
        for key, row in [("k", 1), ("j", 2)]:
            keys(key)
            wait(f"move {key} between draft lines", lambda text, _:
                 input_at(text, draft, 6, mode="NORMAL", row=row))
        keys("A")
        raw = draft + "\n第二行\n" + tail
        path = f"/api/session/{session}/prompt"

        def chat_prompts():
            return [json.loads(call[4]) for call in records("api_calls")
                    if call[:3] == ["api", "post", path] and json.loads(call[4]).get("text") == raw]

        (root / "reject").touch()
        keys("Enter")
        wait("failed send preserves text", lambda text, _:
             "HTTP 503" in (chat_status(text) or "") and draft in text and tail in text)
        (root / "reject").unlink()
        (root / "hold_prompt").touch()
        keys("Enter")
        wait("chat prompt started", lambda text, _: chat_status(text) == "● Sending..."
             and len(chat_prompts()) == 2)
        payload = chat_prompts()[0]
        assert re.fullmatch(r"msg_.+", payload.get("id", ""))
        assert payload == {"id": payload["id"], "text": raw, "delivery": "queue"}
        keys("Enter")
        close_chat()
        at(30, "A-032A-032")

        keys("S")
        wait("switch from pending chat", lambda text, _: "Enter 绑定" in text)
        keys("k", "Enter")
        wait("Beta attached independently", lambda text, _: attached(text, other_label, "Idle"))
        open_bound(other_label, lambda text: "乙会话历史" in text and input_at(text, "", 0))
        beta_draft = "乙会话草稿" + "中" * 46  # Exactly 102 cells: the caret wraps to column zero.
        keys("-l", beta_draft)
        wait("wrapped draft", lambda text, _: input_at(text, beta_draft, 0, row=1))
        keys("Escape")
        wait("wrapped normal cursor", lambda text, _:
             input_at(text, beta_draft, 0, mode="NORMAL", row=1))
        keys("h")
        wait("move back over a wide character", lambda text, _:
             input_at(text, beta_draft, 100, mode="NORMAL"))
        keys("l")
        wait("return to wrapped line end", lambda text, _:
             input_at(text, beta_draft, 0, mode="NORMAL", row=1))
        keys("i")
        wait("resume at wrapped line end", lambda text, _: input_at(text, beta_draft, 0, row=1))
        close_chat()
        (root / "hold_prompt").unlink()
        wait("background queue confirmation", lambda *_:
             len(prompts.read_text().splitlines()) == initial_prompts + 1)
        sent_path, sent_payload = prompts.read_text().splitlines()[-1].split("\t", 1)
        assert (sent_path, json.loads(sent_payload)) == (path, payload)
        open_bound(other_label, lambda text: input_at(text, beta_draft, 0, row=1)
                   and draft.strip() not in text)
        close_chat()
        keys("S")
        wait("switch back to pending session", lambda text, _: "Enter 绑定" in text)
        keys("j", "Enter")
        wait("original session still Active", lambda text, _: attached(text, label, "Active"))
        open_bound(label, lambda text: text.count(draft.strip()) == 1
                   and "▐ User · Queued" in text and beta_draft not in text and input_at(text, "", 0))
        assert chat_prompts() == [payload, payload], "Retry ID changed or draft sent twice"

        (root / "inbox" / session / f"{payload['id']}.json").unlink()
        history[session].append(user(payload["id"], raw, 3))
        store("history.json", history)
        emit("session.inbox.delivered", session, inboxID=payload["id"])
        wait("queued prompt delivered once", lambda text, _:
             "User · Queued" not in text and text.count(draft.strip()) == 1)
        mid = "msg_stream_reply"

        def progress(kind, **data):
            emit(kind, session, assistantMessageID=mid, **data)

        progress("session.step.started", agent="build", model=model)
        progress("session.reasoning.started", ordinal=0)
        wait("thinking status only", lambda text, _: chat_status(text) == "● Thinking..."
             and text.count("Thinking...") == 1
             and attached(text, label, "Active"))
        progress("session.reasoning.delta", ordinal=0, delta="HIDDEN_LIVE_REASONING")
        progress("session.reasoning.ended", ordinal=0, text="HIDDEN_LIVE_REASONING")
        progress("session.tool.input.started", id="call_live", name="read")
        wait("tool name without arguments", lambda text, _: chat_status(text) == "● Calling read..."
             and attached(text, label, "Active"))
        progress("session.tool.called", id="call_live",
                 input={"path": "HIDDEN_TOOL_INPUT"}, executed=True)
        progress("session.tool.success", id="call_live", metadata={}, executed=True,
                 content=[{"type": "text", "text": "HIDDEN_TOOL_OUTPUT"}])
        progress("session.reasoning.started", ordinal=1)
        wait("tool completion does not end the turn", lambda text, _: chat_status(text) == "● Thinking..."
             and "Calling read..." not in text and attached(text, label, "Active"))
        progress("session.reasoning.ended", ordinal=1, text="HIDDEN_LIVE_REASONING")
        progress("session.text.started", ordinal=0)
        progress("session.text.delta", ordinal=0, delta="流式前半")
        wait("streaming reply", lambda text, _: "流式前半" in text and chat_status(text) == "● Replying...")

        # Same visible ID suffix: filtering must use the full session ID.
        foreign = "ses_other_a0123456789"
        emit("session.status", foreign, status={"type": "idle"})
        emit("session.step.started", foreign, assistantMessageID="msg_foreign",
             agent="build", model=model)
        emit("session.text.delta", foreign, assistantMessageID="msg_foreign",
             ordinal=0, delta="FOREIGN_SESSION_TEXT")
        progress("session.text.delta", ordinal=0, delta="，后半句")
        wait("only the attached session streams", lambda text, _:
             text.count("流式前半，后半句") == 1 and attached(text, label, "Active"))
        close_chat()
        progress("session.text.delta", ordinal=0, delta="，收起期间")
        before = len(history_calls())
        open_bound(label, lambda text: chat_status(text) == "● Replying..." and len(history_calls()) > before)
        progress("session.text.delta", ordinal=0, delta="，完整回复。")
        full = "流式前半，后半句，收起期间，完整回复。"
        progress("session.text.ended", ordinal=0, text=full)
        wait("full text replaces deltas without ending the turn", lambda text, _:
             text.count(full) == 1 and text.count("流式前半") == 1
             and attached(text, label, "Active"))
        history[session].append(assistant(mid, full, 4))
        store("history.json", history)
        close_chat()
        at(30, "A-032A-032")
        emit("session.execution.succeeded", session)
        emit("session.status", session, status={"type": "idle"})
        wait("completion while chat is closed", lambda text, cur:
             attached(text, label, "Idle") and not chat_visible(text)
             and cur == {30: "A-032A-032"})
        before = len(history_calls())
        open_bound(label, lambda text: text.count(full) == 1 and text.count("流式前半") == 1
                   and text.count(draft.strip()) == 1 and "User · Queued" not in text
                   and input_at(text, "", 0) and len(history_calls()) > before)
        close_chat()
        at(30, "A-033A-033", "j")
        assert len(prompts.read_text().splitlines()) == initial_prompts + 1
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
        wait("new session picker", lambda text, _: "Enter 发送" in text and "缓存更新" in text)
        keys("j", "j", "Enter")
        review = (f"Compare: {base} -> working tree\n\n{cache_file}:1 (working tree)\n"
                  f"Cursor: new L1\n{draft}\n请修改")
        queued("ses_a0123456789", review, 1)
        keys("e")
        wait("immediate review in the attached chat", lambda text, _:
             chat_visible(text) and "User · Queued" in text and "User Review 意见如下：" in text
             and "检查缓存" in text and "请修改" in text)
        close_chat()

        keys("S")
        wait("switch picker", lambda text, _: "Enter 绑定" in text)
        keys("k", "Escape")
        wait("cancelled switch", lambda text, _: "Enter 绑定" not in text
             and attached(text, "[23456789] 缓存更新"))

        # tmux briefly shows the clipped previous frame on resize. Wait for the
        # right edge to be redrawn before checking the wide characters.
        for width in (120, 100, 90, 80, 75, 64):
            run(*tmux, "resize-window", "-t", "review", "-x", str(width), "-y", "28")
            wait(f"session and hunk count at {width} columns",
                 lambda text, _: attached(text, "[23456789]", "Idle")
                 and all(part in text.splitlines()[-1] for part in ("(1/1 hunk)", "? help")))

        write(cache_file, ["newer"])
        time.sleep(1.1)  # Longer than the file watcher's 500 ms debounce.
        at(1, "oldafter")
        at(1, "oldnewer", "r")
        wait("session after manual refresh", lambda text, _: attached(text, "[23456789]"))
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
        wait("review session chat", lambda text, _: chat_visible(text) and "[ses_2] Beta" in text)
        close_chat()
        wait("return to review", lambda text, _: attached(text, "[ses_2] Beta"))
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
        wait("session switch", lambda text, _: "Enter 绑定" in text)
        keys("k", "Enter")
        wait("switched without sending", lambda text, _: attached(text, "[ses_1] Alpha"))
        at(1, "B-001", "C-w", "h", "Enter")
        b = repo / "b.txt"
        b.write_text(b.read_text().replace("B-001", "reloaded"))
        at(1, "reloaded", "r")
        wait("session after reload", lambda text, _: attached(text, "[ses_1] Alpha"))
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
        assert len(prompts.read_text().splitlines()) == 3
        check_chat()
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
    print("PASS: diff cursor, scrolling, focus, line search, review export, OpenCode chat and delivery")
