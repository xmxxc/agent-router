"""Exercise ordinary dispatch, continue, nudge and reply in an isolated Linux scope."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import select
import subprocess
import sys
import tempfile
import time
import tty
import unicodedata


REMINDER = "请检查 café 和 naïve résumé，再回报。 " * 7 + "结束"
REMINDER_PREFIX = "[router] Message from the controller: "
WORD_EDGE = "x" * (62 - len(REMINDER_PREFIX) - len("alpha")) + "alpha"
ARROW_EDGE = "x" * (62 - len(REMINDER_PREFIX) - 1) + "↑"
PASTE = b"\x1b[200~"
END_PASTE = b"\x1b[201~"
REPLIES = ("reply", "reply-draft", "reply-empty", "reply-one-anchor")
OLD_ENTRIES = ("old-entry", "old-entry-tail")
REPLACEMENTS = ("missing-space", "extra-space")
CASES = ("continue", "nudge", "continue-draft", "draft", *REPLIES, *OLD_ENTRIES,
         "word-wrap", "space-wrap", *REPLACEMENTS, "literal-arrow", "clipped", "restore-reflow")


def reminder(case):
    if case in ("space-wrap", "missing-space"):
        return WORD_EDGE + " beta"
    if case in ("word-wrap", "extra-space"):
        return WORD_EDGE + "beta"
    if case == "literal-arrow":
        return ARROW_EDGE + "beta"
    return REMINDER


def wrap(text, width):
    rows, row, cells = [], "", 0
    for character in text:
        size = 2 if unicodedata.east_asian_width(character) in "WF" else 1
        if cells + size > width - 2:
            rows.append(row)
            row, cells = "", 0
            if character == " ":
                continue
        row += character
        cells += size
    rows.append(row)
    return ["› " + rows[0], *["  " + line for line in rows[1:]]]


def worker(case):
    tty.setraw(0)
    history = [f"• Prior history item {i:02}" for i in range(70)] + [""]
    old_entry = wrap(REMINDER_PREFIX + REMINDER, 64) + [""]
    anchor_count = 19 - len(old_entry) if case == "old-entry-tail" else 8
    anchors = [f"• Retained history item {i:02}" for i in range(anchor_count)] + [""]
    if case in OLD_ENTRIES:
        history.extend(old_entry + anchors)
    if case == "reply-empty":
        history.clear()
    draft = ""
    submitted = ""
    sequence = b""
    pasting = False
    inputs = []
    deadline = time.monotonic() + 150

    def render():
        cols, rows = os.get_terminal_size(0)
        body = wrap(draft, cols) if draft else ["›"]
        composer = ["\x1b[1m›\x1b[0m" + body[0][1:], *body[1:], "", "  model · fixture"]
        if draft and case == "clipped":
            composer[0] += " \x1b[2m↑\x1b[0m"
        entry = wrap(submitted, cols) + ["", "• New worker response", ""] if submitted else []
        frame = (history + entry + composer)[-rows:]
        sys.stdout.write("\x1b[2J\x1b[H" + "\r\n".join(frame))
        sys.stdout.flush()

    def callback(*args):
        return subprocess.check_output([os.environ["WFC_BIN"], *args], timeout=8)

    def record(name, data):
        temporary = Path(name + ".tmp")
        temporary.write_bytes(data)
        temporary.replace(name)

    painted = None
    while time.monotonic() < deadline and not Path("start").exists():
        size = os.get_terminal_size(0)
        if size != painted:
            render()
            record("size.json", json.dumps(size).encode())
            painted = size
        time.sleep(.04)
    if not Path("start").exists():
        return
    if case in ("continue", "continue-draft"):
        Path(os.environ["WFC_REPORT"]).write_text("round one\n")
        record("callback.json", callback("done", "--report", os.environ["WFC_REPORT"],
                                         "--attempt", os.environ["WFC_ATTEMPT"]))
    if case in REPLIES:
        record("callback.json", callback("ask", "Are you ready?", "--attempt", os.environ["WFC_ATTEMPT"]))
    while time.monotonic() < deadline:
        size = os.get_terminal_size(0)
        if size != painted:
            if case == "restore-reflow" and submitted and size.columns == 64:
                history[:] = [f"• Reflowed history item {i:02}" for i in range(18)] + [""]
            render()
            painted = size
            record("size.json", json.dumps(size).encode())
        if case == "guard" and draft == "alpha beta" and Path("replace").exists():
            draft = "alphabeta"
            render()
        if case == "continue" and inputs and Path("finish-round").exists() and not Path("round-two.json").exists():
            text, = inputs
            attempt, reference = re.search(r"--attempt (a-[0-9a-f]+) --callback-ref ([0-9a-f]+)", text).groups()
            report = Path("round-two.md").resolve()
            report.write_text("round two\n")
            record("round-two.json", callback("done", "--report", str(report), "--attempt", attempt,
                                              "--callback-ref", reference))
        if not select.select([0], [], [], .05)[0]:
            continue
        byte = os.read(0, 1)
        if not byte:
            return
        sequence += byte
        if pasting and sequence.endswith(END_PASTE):
            draft = sequence[:-len(END_PASTE)].decode()
            if case in ("continue-draft", "draft", "reply-draft"):
                draft = "[Pasted Content " + str(len(draft)) + " chars]"
            if case == "missing-space":
                draft = draft.replace("alpha beta", "alphabeta")
            if case == "extra-space":
                draft = draft.replace("alphabeta", "alpha beta")
            pasting, sequence = False, b""
            render()
        elif not pasting and sequence == PASTE:
            pasting, sequence = True, b""
        elif not pasting and sequence == b"\r":
            inputs.append(draft)
            record("entered.json", json.dumps(inputs).encode())
            if case in OLD_ENTRIES:
                history[:] = (anchors[1:] if case == "old-entry-tail" else anchors) + old_entry
                # Show the same old entry again after a plausible scroll, with
                # its original instance missing from the top of the viewport.
                while len(history) < os.get_terminal_size(0).lines - 3:
                    history.append(f"• Later history item {len(history):02}")
            else:
                if case == "reply-one-anchor":
                    history[:] = history[-2:]
                submitted = draft
            draft, sequence = "", b""
            render()


def wait_for(check):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if value := check():
            return value
        time.sleep(.05)
    raise AssertionError("fixture did not become ready")


def exercise(binary, root, case):
    state = root / "state"
    home = root / "home"
    home.mkdir()
    task = root / "task.md"
    task.write_text("fixture task\n")
    report = root / "report.md"
    config = root / "launch.json"
    config.write_text(json.dumps({"hosts": {"codex": {"command": [
        sys.executable, str(Path(__file__).resolve()), "--worker", case,
    ]}}}))
    env = {"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8", "HOME": str(home), "WFC_STATE": str(state)}
    scope = "bundled-composer-fixture"

    def cli(*args, code=0, request=None):
        completed = subprocess.run([binary, *map(str, args)], cwd=root, env=env,
                                   capture_output=True, text=True, timeout=35, input=request)
        assert completed.returncode == code, (args[0], completed.returncode, completed.stderr)
        return json.loads(completed.stdout) if code == 0 else completed.stderr

    owner = cli("acquire", "--scope", scope, "--owner", "fixture", "--lease", "180")
    env["WFC_CONTROLLER_TOKEN"] = owner["token"]
    launch = cli("dispatch", "--host", "codex", "--scope", scope, "--cwd", root, "--task", task,
                 "--report", report, "--launch-config", config)
    dispatch, attempt = launch["dispatch"], launch["attempt"]
    ticket = launch["create"]["ticket"]

    def status():
        row, = cli("status", "--dispatch", dispatch)["dispatches"]
        return row

    def terminal(op, **args):
        answer = cli("--bundled", state, request=json.dumps({"op": op, "ticket": ticket, **args}))
        assert answer["result"] == "accepted", answer
        return answer

    def read():
        return terminal("read")

    try:
        terminal("resize", cols=64, rows=22)
        size_file = root / "size.json"
        wait_for(lambda: size_file.is_file() and json.loads(size_file.read_text()) == [64, 22])
        before = wait_for(lambda: ready(read(), case))
        assert before["last_input"] == 0
        if case in OLD_ENTRIES:
            first = wrap(REMINDER_PREFIX + REMINDER, 64)[0].rstrip()
        if case == "old-entry":
            assert first in before["data"]["text"]
        if case == "old-entry-tail":
            top = before["data"]["text"].splitlines()[0]
            assert first not in before["data"]["text"] and top.startswith("  ")
        (root / "start").touch()
        if case in ("continue", "continue-draft", *REPLIES):
            callback_file = root / "callback.json"
            wait_for(callback_file.is_file)
            callback = json.loads(callback_file.read_text())
        if case in ("continue", "continue-draft"):
            next_task = root / "任务.md"
            next_task.write_text("second task\n")
            args = ("continue", dispatch, "--task", next_task, "--report", root / "round-two.md")
        elif case in REPLIES:
            body = "café" if case in ("reply-empty", "reply-one-anchor") else REMINDER
            args = ("reply", callback["message"], body)
            expected = f"[router] Answer to question {callback['message']}: {body}"
        else:
            args = ("nudge", dispatch, "--text", reminder(case), "--message-id", "reminder-1")
            expected = REMINDER_PREFIX + reminder(case)

        if case in ("continue", "nudge", "word-wrap", "space-wrap", "literal-arrow", "restore-reflow",
                    "reply", "reply-empty", "reply-one-anchor"):
            if case == "continue":
                with ThreadPoolExecutor(max_workers=2) as clients:
                    answers = list(clients.map(lambda _: cli(*args), range(2)))
                result, = [answer for answer in answers if not answer.get("duplicate")]
                replay, = [answer for answer in answers if answer.get("duplicate")]
                assert replay == {**result, "duplicate": True}
                assert result["round"] == 2 and result["attempt"] != attempt
                current = status()
                assert current["create"] == launch["create"] and current["rounds"][0]["attempt"] == attempt
                assert any(message["type"] == "done" and message["id"] == callback["message"]
                           for message in current["messages"])
                (root / "finish-round").touch()
                wait_for((root / "round-two.json").is_file)
                assert status()["state"] == "done"
            else:
                result = cli(*args)
            if case not in REPLIES:
                assert cli(*args) == {**result, "duplicate": True}
                receipts = [message["id"] for message in status()["messages"] if message["type"] == args[0]]
                assert receipts == [result["message"]]
            else:
                assert result["replied"] == callback["message"]
                assert "already answered" in cli(*args, code=1)
            assert read()["last_input"] == 2
            entered, = json.loads((root / "entered.json").read_text())
            if case == "continue":
                assert str(next_task) in entered and result["attempt"] in entered
            else:
                assert entered == expected
        else:
            failure = cli(*args, code=1)
            sent_enter = case in OLD_ENTRIES
            assert ("uncertain" if sent_enter else "enter-not-sent") in failure, failure
            if case in REPLACEMENTS:
                assert "exact single-line draft" in failure, failure
            if case == "reply-draft":
                reply, = [message for message in status()["messages"] if message["type"] == "reply"]
                assert reply["category"] == "enter-not-sent"
            else:
                current = status()
                audit = current["audit"][-1]
                assert audit["result"] == "uncertain"
                assert audit.get("inputResult") == (None if sent_enter else "enter-not-sent")
                assert not any(message["type"] in ("nudge", "continue") for message in current["messages"])
                if case == "continue-draft":
                    assert current["state"] == "unknown" and current["round"] == 2
                    assert current["rounds"][0]["attempt"] == attempt and report.read_text() == "round one\n"
            assert "pending" in cli(*args, code=1)
            assert "pending" in cli("nudge", dispatch, "--text", "replace draft", code=1)
            assert read()["last_input"] == (2 if sent_enter else 1)
            assert (root / "entered.json").exists() == sent_enter
            if sent_enter:
                assert json.loads((root / "entered.json").read_text()) == [expected]
        assert read()["data"]["cols"] == 64
    finally:
        close = cli("close", dispatch)
        assert close["result"] == "completed" and close["cleanup"] == "confirmed", close
        assert not Path(launch["create"]["identity"]["containment"]["path"]).exists()
    print(f"BUNDLED_COMPOSER_PASS {case}", flush=True)


def ready(snapshot, case):
    data = snapshot["data"]
    marker = "• Retained history item" if case in OLD_ENTRIES else "• Prior history item 69"
    if case == "reply-empty":
        marker = "›"
    if (data["cols"] == 64 and data["rows"] == 22 and "model · fixture" in data["text"]
            and marker in data["text"]):
        return snapshot
    return None


def exercise_viewport_guard(binary, root):
    kernel = subprocess.Popen([binary, "--kernel"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def response():
        assert select.select([kernel.stdout], [], [], 5)[0], "kernel response timed out"
        return json.loads(kernel.stdout.readline())

    nonce = None
    try:
        generation = response()["generation"]

        def call(op, **args):
            frame = dict(id=op, op=op, generation=generation, unit="viewport-fixture", nonce=nonce, **args)
            kernel.stdin.write(json.dumps(frame) + "\n")
            kernel.stdin.flush()
            answer = response()
            assert answer["ok"] and answer["id"] == op, answer
            return answer["result"]

        nonce = call("spawn", cols=64, rows=22, cwd=str(root),
                     argv=[sys.executable, str(Path(__file__).resolve()), "--worker", "guard"])["nonce"]
        wait_for((root / "size.json").is_file)
        (root / "start").touch()
        call("input", text=PASTE.decode() + "alpha beta" + END_PASTE.decode())

        def visible(text):
            view = call("read", styled=True)
            return view if "› " + text in view["text"] else None

        original = wait_for(lambda: visible("alpha beta"))["viewportRevision"]
        (root / "replace").touch()
        replaced = wait_for(lambda: visible("alphabeta"))["viewportRevision"]
        assert original != replaced
        assert call("input", text="\r", ifViewport=original) == {"written": False, "viewport_changed": True}
        call("resize", cols=65, rows=22)
        assert call("input", text="\r", ifViewport=replaced) == {"written": False, "viewport_changed": True}
        assert not (root / "entered.json").exists()
        wait_for(lambda: json.loads((root / "size.json").read_text()) == [65, 22])
        latest = wait_for(lambda: visible("alphabeta"))["viewportRevision"]
        assert call("input", text="\r", ifViewport=latest) == {"written": True, "viewportRevision": latest}
        wait_for((root / "entered.json").is_file)
        assert json.loads((root / "entered.json").read_text()) == ["alphabeta"]
        call("close")
    finally:
        kernel.stdin.close()
        try:
            assert kernel.wait(timeout=8) == 0
        except subprocess.TimeoutExpired:
            kernel.kill()
            kernel.wait()
            raise
    print("BUNDLED_COMPOSER_PASS viewport-guard", flush=True)


if __name__ == "__main__":
    if sys.argv[1] == "--worker":
        worker(sys.argv[2])
    else:
        binary = Path(sys.argv[1]).resolve(strict=True)
        for case in sys.argv[2:] or ("viewport-guard", *CASES):
            if case not in (*CASES, "viewport-guard"):
                raise SystemExit(f"unknown bundled composer fixture case {case!r}")
            with tempfile.TemporaryDirectory(prefix="wfc-composer-") as directory:
                if case == "viewport-guard":
                    exercise_viewport_guard(binary, Path(directory).resolve())
                else:
                    exercise(binary, Path(directory).resolve(), case)
