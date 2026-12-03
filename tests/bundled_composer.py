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
PASTE = b"\x1b[200~"
END_PASTE = b"\x1b[201~"
CASES = ("continue", "nudge", "reply", "continue-draft", "draft", "reply-draft", "old-entry")


def wrap(text, width):
    rows, row, cells = [], "", 0
    for character in text:
        size = 2 if unicodedata.east_asian_width(character) in "WF" else 1
        if cells + size > width - 2:
            rows.append(row)
            row, cells = "", 0
        row += character
        cells += size
    rows.append(row)
    return ["› " + rows[0], *["  " + line for line in rows[1:]]]


def worker(case):
    tty.setraw(0)
    history = [f"• Prior history item {i:02}" for i in range(70)] + [""]
    anchors = [f"• Retained history item {i:02}" for i in range(8)] + [""]
    old_entry = wrap("[router] Message from the controller: " + REMINDER, 64) + [""]
    if case == "old-entry":
        history.extend(old_entry + anchors)
    draft = ""
    sequence = b""
    pasting = False
    inputs = []
    deadline = time.monotonic() + 150

    def render():
        cols, rows = os.get_terminal_size(0)
        body = wrap(draft, cols) if draft else ["›"]
        composer = ["\x1b[1m›\x1b[0m" + body[0][1:], *body[1:], "", "  model · fixture"]
        frame = (history + composer)[-rows:]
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
    if case in ("reply", "reply-draft"):
        record("callback.json", callback("ask", "Are you ready?", "--attempt", os.environ["WFC_ATTEMPT"]))
    while time.monotonic() < deadline:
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
            pasting, sequence = False, b""
            render()
        elif not pasting and sequence == PASTE:
            pasting, sequence = True, b""
        elif not pasting and sequence == b"\r":
            inputs.append(draft)
            record("entered.json", json.dumps(inputs).encode())
            if case == "old-entry":
                history[:] = anchors + old_entry
                # Show the same old entry again after a plausible scroll, with
                # its original instance missing from the top of the viewport.
                while len(history) < os.get_terminal_size(0).lines - 3:
                    history.append(f"• Later history item {len(history):02}")
            else:
                history.extend(wrap(draft, os.get_terminal_size(0).columns) + ["", "• New worker response", ""])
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
        if case == "old-entry":
            first = wrap("[router] Message from the controller: " + REMINDER, 64)[0].rstrip()
            assert first in before["data"]["text"]
        (root / "start").touch()
        if case in ("continue", "continue-draft", "reply", "reply-draft"):
            callback_file = root / "callback.json"
            wait_for(callback_file.is_file)
            callback = json.loads(callback_file.read_text())
        if case in ("continue", "continue-draft"):
            next_task = root / "任务.md"
            next_task.write_text("second task\n")
            args = ("continue", dispatch, "--task", next_task, "--report", root / "round-two.md")
        elif case in ("reply", "reply-draft"):
            args = ("reply", callback["message"], REMINDER)
            expected = f"[router] Answer to question {callback['message']}: {REMINDER}"
        else:
            args = ("nudge", dispatch, "--text", REMINDER, "--message-id", "reminder-1")
            expected = "[router] Message from the controller: " + REMINDER

        if case in ("continue", "nudge", "reply"):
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
            if case in ("continue", "nudge"):
                assert cli(*args) == {**result, "duplicate": True}
                receipts = [message["id"] for message in status()["messages"] if message["type"] == case]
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
            sent_enter = case == "old-entry"
            assert ("uncertain" if sent_enter else "enter-not-sent") in failure, failure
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
    finally:
        close = cli("close", dispatch)
        assert close["result"] == "completed" and close["cleanup"] == "confirmed", close
        assert not Path(launch["create"]["identity"]["containment"]["path"]).exists()
    print(f"BUNDLED_COMPOSER_PASS {case}", flush=True)


def ready(snapshot, case):
    data = snapshot["data"]
    marker = "• Retained history item 07" if case == "old-entry" else "• Prior history item 69"
    if (data["cols"] == 64 and data["rows"] == 22 and "model · fixture" in data["text"]
            and marker in data["text"]):
        return snapshot
    return None


if __name__ == "__main__":
    if sys.argv[1] == "--worker":
        worker(sys.argv[2])
    else:
        binary = Path(sys.argv[1]).resolve(strict=True)
        for case in sys.argv[2:] or CASES:
            if case not in CASES:
                raise SystemExit(f"unknown bundled composer fixture case {case!r}")
            with tempfile.TemporaryDirectory(prefix="wfc-composer-") as directory:
                exercise(binary, Path(directory).resolve(), case)
