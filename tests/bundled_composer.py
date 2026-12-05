"""Exercise ordinary dispatch, continue, nudge and reply in an isolated Linux scope."""
from concurrent.futures import ThreadPoolExecutor
import fcntl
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
import uuid


REMINDER = "请检查 café 和 naïve résumé，再回报。 " * 7 + "结束"
REMINDER_PREFIX = "[router] Message from the controller: "
WORD_EDGE = "x" * (62 - len(REMINDER_PREFIX) - len("alpha")) + "alpha"
ARROW_EDGE = "x" * (62 - len(REMINDER_PREFIX) - 1) + "↑"
HALFWIDTH_CLUSTER = "ｶﾞﾞ"
HALFWIDTH_PREFIX = "x" * (400 - len(REMINDER_PREFIX))
PASTE = b"\x1b[200~"
END_PASTE = b"\x1b[201~"
REPLIES = ("reply", "reply-draft", "reply-empty", "reply-one-anchor")
OLD_ENTRIES = ("old-entry", "old-entry-tail")
REPLACEMENTS = ("missing-space", "extra-space")
QUEUE_FOOTER = ("unicode-near-width", *REPLACEMENTS)
PREFLIGHT_ERRORS = {
    "too-wide": "widest verifiable",
    "near-width-limit": "widest verifiable",
    "paste-preview-limit": "paste preview limit",
    "halfwidth-too-wide": "widest verifiable",
    "halfwidth-near-width": "cannot verify halfwidth voicing marks",
    "halfwidth-with-space": "cannot verify halfwidth voicing marks",
}
CONTINUES = ("continue", "continue-draft", "continue-redraw", "continue-replaced-after-read")
LATE_REDRAWS = ("continue-redraw", "continue-replaced-after-read")
DRAFT_RECOVERY_CASES = ("resume-recovery", "resume-response-item")
RECOVERY_CASES = (*DRAFT_RECOVERY_CASES, "resume-unknown")
RESUMED_RESPONSE = "Resumed turn advanced after paste. All checks passed."
SHARED_RESPONSE_LINE = "These verification steps are identical across projects."
RESPONSE_END = "The original task artifact is ready."
CASES = ("continue", "nudge", "continue-draft", "draft", *REPLIES, *OLD_ENTRIES,
         "word-wrap", "space-wrap", *REPLACEMENTS, "literal-arrow", "clipped", "restore-reflow",
         *LATE_REDRAWS, "restore-owner-lost", *PREFLIGHT_ERRORS, "unicode-near-width", *RECOVERY_CASES)


def reminder(case):
    if case in ("space-wrap", "missing-space"):
        return WORD_EDGE + " beta"
    if case in ("word-wrap", "extra-space"):
        return WORD_EDGE + "beta"
    if case == "literal-arrow":
        return ARROW_EDGE + "beta"
    if case == "too-wide":
        return "界" * 510
    if case == "near-width-limit":
        return "x" * (998 - len(REMINDER_PREFIX))
    if case == "paste-preview-limit":
        return "e\u0301" * 490
    if case == "halfwidth-too-wide":
        return HALFWIDTH_PREFIX + HALFWIDTH_CLUSTER * 200
    if case == "halfwidth-near-width":
        return HALFWIDTH_PREFIX + HALFWIDTH_CLUSTER * 199
    if case == "halfwidth-with-space":
        return HALFWIDTH_PREFIX + HALFWIDTH_CLUSTER * 197 + " " + HALFWIDTH_CLUSTER
    if case == "unicode-near-width":
        return HALFWIDTH_PREFIX + " " + "界" * 298
    return REMINDER


def wrap(text, width, margin=2):
    rows, row, cells = [], "", 0
    for character in text:
        size = 2 if unicodedata.east_asian_width(character) in "WF" else 1
        if cells + size > width - margin:
            rows.append(row)
            row, cells = "", 0
            if character == " ":
                continue
        row += character
        cells += size
    rows.append(row)
    return ["› " + rows[0], *["  " + line for line in rows[1:]]]


def waiting_on(ledger):
    info = os.fstat(ledger.fileno())
    device = (os.major(info.st_dev), os.minor(info.st_dev))
    for line in Path("/proc/locks").read_text().splitlines():
        fields = line.split()
        if fields[1:3] != ["->", "FLOCK"]:
            continue
        major, minor, inode = fields[6].split(":")
        if (int(major, 16), int(minor, 16)) == device and int(inode) == info.st_ino:
            return True
    return False


def worker(case, argv):
    tty.setraw(0)
    composer_margin = 3 if case == "unicode-near-width" else 2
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
    rollout = None
    wrong_rollout = None

    def assistant(message):
        if case == "resume-response-item":
            record = {"type": "response_item", "payload": {
                "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": message}]}}
        else:
            record = {"type": "event_msg", "payload": {
                "type": "agent_message", "message": message}}
        rollout.write(json.dumps(record) + "\n")

    if case in RECOVERY_CASES:
        sessions = Path(os.environ["CODEX_HOME"]) / "sessions"
        session = Path("session").read_text()
        rollout_path = sessions / f"rollout-{session}.jsonl"
        if argv[0] != "resume":
            rollout_path.write_text(
                json.dumps({"type": "session_meta", "payload": {
                    "id": session, "cwd": str(Path.cwd()), "source": "cli"}}) + "\n"
                + json.dumps({"type": "event_msg", "payload": {
                    "type": "user_message", "message": argv[-1]}}) + "\n"
            )
            Path(os.environ["WFC_REPORT"]).write_text("source checkpoint\n")
            wait_for(Path("stop-source").exists)
            return
        assert argv[-2] == session
        rollout = rollout_path.open("a", buffering=1)
        for i in range(70):
            assistant(f"Prior history item {i:02}")
        wrong_rollout = sessions / f"rollout-{uuid.uuid4()}.jsonl"

    def render():
        cols, rows = os.get_terminal_size(0)
        body = wrap(draft, cols, composer_margin) if draft else ["›"]
        composer = ["\x1b[1m›\x1b[0m" + body[0][1:], *body[1:], "", "  model · fixture"]
        if draft and case in QUEUE_FOOTER:
            composer.append("  \x1b[1mtab\x1b[0m to queue message")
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

    def expire_fixture_lease():
        # Reproduce expiry after Enter, before the first successful read of the
        # new entry. The controller still holds the original scope lock.
        state = Path(os.environ["WFC_STATE"])
        with (state / "messages.lock").open("r+") as ledger:
            fcntl.flock(ledger, fcntl.LOCK_EX)
            owners = state / "controller-owners.json"
            snapshot = json.loads(owners.read_text())
            snapshot[os.environ["WFC_SCOPE"]]["until"] = time.time() - 1
            updated = owners.with_suffix(".fixture")
            updated.write_text(json.dumps(snapshot))
            updated.chmod(0o600)
            updated.replace(owners)
            record("lease-expired", b"expired")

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
    if case in CONTINUES:
        Path(os.environ["WFC_REPORT"]).write_text("round one\n")
        record("callback.json", callback("done", "--report", os.environ["WFC_REPORT"],
                                         "--attempt", os.environ["WFC_ATTEMPT"]))
    if case in REPLIES:
        record("callback.json", callback("ask", "Are you ready?", "--attempt", os.environ["WFC_ATTEMPT"]))
    while time.monotonic() < deadline:
        if case in RECOVERY_CASES:
            if Path("publish-done").exists() and not Path("callback.json").exists():
                Path(os.environ["WFC_REPORT"]).write_text("resumed worker finished\n")
                record("callback.json", callback("done", "--report", os.environ["WFC_REPORT"],
                                                 "--attempt", os.environ["WFC_ATTEMPT"]))
            if Path("foreign-draft").exists() and not Path("foreign-ready").exists():
                draft = "foreign text"
                render()
                record("foreign-ready", b"ready")
            if Path("switch-view").exists() and not Path("wrong-view").exists():
                original_history = history[:]
                history[:] = [f"• Other thread item {i:02}" for i in range(70)] + [
                    "", "• A different project", f"  {SHARED_RESPONSE_LINE}", "  Different result.", "",
                ]
                draft = ""
                render()
                record("wrong-view", b"ready")
            if Path("show-stale-view").exists() and not Path("stale-view").exists():
                history[:] = original_history[:-2] + [""]
                render()
                record("stale-view", b"ready")
            if Path("show-newest-view").exists() and not Path("newest-view").exists():
                history[:] = original_history[:-4] + ["• Different newest response", ""]
                render()
                record("newest-view", b"ready")
            if Path("switch-thread").exists() and not Path("wrong-thread").exists():
                rollout.close()
                opening = rollout_path.read_text().splitlines()[:2]
                meta = json.loads(opening[0])
                meta["payload"]["id"] = wrong_rollout.stem.removeprefix("rollout-")
                wrong_rollout.write_text(json.dumps(meta) + "\n" + opening[1] + "\n")
                rollout = wrong_rollout.open("a", buffering=1)
                history[:] = original_history
                render()
                record("wrong-thread", b"ready")
            if Path("restore-thread").exists() and not Path("thread-restored").exists():
                rollout.close()
                rollout = rollout_path.open("a", buffering=1)
                record("thread-restored", b"ready")
        size = os.get_terminal_size(0)
        if size != painted:
            if case == "restore-reflow" and submitted and size.columns == 64:
                history[:] = [f"• Reflowed history item {i:02}" for i in range(18)] + [""]
            if draft and size.columns > 64 and case in LATE_REDRAWS:
                # Hold the assignment reread after the first wide capture.
                # Make the kernel observe output before the first Enter check.
                with (Path(os.environ["WFC_STATE"]) / "messages.lock").open("r+") as ledger:
                    fcntl.flock(ledger, fcntl.LOCK_EX)
                    render()
                    wait_for(lambda: waiting_on(ledger))
                    if case == "continue-replaced-after-read":
                        draft = draft.replace("New task", "Old task", 1)
                        render()
                    else:
                        sys.stdout.write("\x1b[0m")
                        sys.stdout.flush()
                    record("late-redraw", b"applied")
                    time.sleep(.1)
            else:
                render()
            painted = size
            record("size.json", json.dumps(size).encode())
        if case == "guard" and draft == "alpha beta" and Path("replace").exists():
            draft = "alphabeta"
            render()
        if case in ("continue", "continue-redraw") and inputs and Path("finish-round").exists() and not Path("round-two.json").exists():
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
            if case in DRAFT_RECOVERY_CASES and draft.startswith(REMINDER_PREFIX):
                # Codex progresses independently between paste and Enter.
                history.extend([f"• {RESUMED_RESPONSE}", f"  {SHARED_RESPONSE_LINE}", f"  {RESPONSE_END}", ""])
                assistant("\n".join((RESUMED_RESPONSE, SHARED_RESPONSE_LINE, RESPONSE_END)))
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
            if rollout:
                rollout.write(json.dumps({"type": "event_msg", "payload": {
                    "type": "user_message", "message": draft}}) + "\n")
            if case == "restore-owner-lost":
                expire_fixture_lease()
            if case in OLD_ENTRIES:
                history[:] = (anchors[1:] if case == "old-entry-tail" else anchors) + old_entry
                # Show the same old entry again after a plausible scroll, with
                # its original instance missing from the top of the viewport.
                while len(history) < os.get_terminal_size(0).lines - 3:
                    history.append(f"• Later history item {len(history):02}")
            elif case != "resume-unknown":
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


def exercise(binary, root, case, baseline=False):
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
    if "WFC_BUNDLED_CGROUP_ROOT" in os.environ:
        env["WFC_BUNDLED_CGROUP_ROOT"] = os.environ["WFC_BUNDLED_CGROUP_ROOT"]
    if case in RECOVERY_CASES:
        env["CODEX_HOME"] = str(home / "codex")
        (home / "codex" / "sessions").mkdir(parents=True)
        (root / "session").write_text(str(uuid.uuid4()))
    scope = "bundled-composer-fixture"
    initial_rows = 24 if case == "unicode-near-width" else 22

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
    took_over = False

    def take_over():
        nonlocal took_over
        replacement = cli("takeover", "--scope", scope, "--owner", "next-fixture-owner", "--lease", "180")
        env["WFC_CONTROLLER_TOKEN"] = replacement["token"]
        took_over = True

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
        source_group = Path(launch["create"]["identity"]["containment"]["path"])
        if case in RECOVERY_CASES:
            (root / "stop-source").touch()
            wait_for(lambda: status()["backendObservation"].get("cleanup") == "confirmed")
            resumed = cli("resume", dispatch)
            assert resumed["result"] == "accepted", resumed
            assert resumed["attempt"] != attempt
            assert resumed["session"] == (root / "session").read_text()
            launch = status()
            ticket, attempt = launch["create"]["ticket"], resumed["attempt"]
            assert not source_group.exists()
        terminal("resize", cols=64, rows=initial_rows)
        size_file = root / "size.json"
        wait_for(lambda: size_file.is_file() and json.loads(size_file.read_text()) == [64, initial_rows])
        before = wait_for(lambda: ready(read(), case, initial_rows))
        assert before["last_input"] == 0
        if case in OLD_ENTRIES:
            first = wrap(REMINDER_PREFIX + REMINDER, 64)[0].rstrip()
        if case == "old-entry":
            assert first in before["data"]["text"]
        if case == "old-entry-tail":
            top = before["data"]["text"].splitlines()[0]
            assert first not in before["data"]["text"] and top.startswith("  ")
        (root / "start").touch()
        if case in RECOVERY_CASES:
            exercise_recovery(cli, root, case, dispatch, attempt, ticket, read, status, baseline)
            print(f"BUNDLED_COMPOSER_PASS {case}", flush=True)
            return
        if case in (*CONTINUES, *REPLIES):
            callback_file = root / "callback.json"
            wait_for(callback_file.is_file)
            callback = json.loads(callback_file.read_text())
        if case in CONTINUES:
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

        if case in PREFLIGHT_ERRORS:
            assert PREFLIGHT_ERRORS[case] in cli(*args, code=1)
            assert read()["last_input"] == 0 and not (root / "entered.json").exists()
            assert cli("nudge", dispatch, "--text", "short reminder")["result"] == "accepted"
            assert read()["last_input"] == 2
        elif case in ("continue", "continue-redraw", "nudge", "word-wrap", "space-wrap", "literal-arrow",
                      "restore-reflow", "restore-owner-lost", "reply", "reply-empty", "reply-one-anchor",
                      "unicode-near-width"):
            if case in ("continue", "continue-redraw"):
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
            elif case == "restore-owner-lost":
                result = cli(*args)
                take_over()
                restore = result["viewportRestore"]
                assert restore["result"] == "not-restored" and restore["authorization"] == "lost"
                assert restore["expected"]["cols"] == 64 and restore["observed"]["cols"] > 64
                assert status()["audit"][-1]["viewportRestore"] == restore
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
            if case in ("continue", "continue-redraw"):
                assert str(next_task) in entered and result["attempt"] in entered
            else:
                assert entered == expected
        else:
            failure = cli(*args, code=1)
            sent_enter = case in OLD_ENTRIES
            assert ("uncertain" if sent_enter else "enter-not-sent") in failure, failure
            if case in REPLACEMENTS:
                assert "exact single-line draft" in failure, failure
            if case == "continue-replaced-after-read":
                assert "before Enter could be retried" in failure, failure
            if case == "reply-draft":
                reply, = [message for message in status()["messages"] if message["type"] == "reply"]
                assert reply["category"] == "enter-not-sent"
            else:
                current = status()
                audit = current["audit"][-1]
                assert audit["result"] == "uncertain"
                assert audit["inputResult"] == ("uncertain" if sent_enter else "enter-not-sent")
                assert audit.get("draftResult") == (None if sent_enter else "may-remain")
                assert not any(message["type"] in ("nudge", "continue") for message in current["messages"])
                if case in CONTINUES:
                    assert current["state"] == "unknown" and current["round"] == 2
                    assert current["rounds"][0]["attempt"] == attempt and report.read_text() == "round one\n"
            assert "pending" in cli(*args, code=1)
            assert "pending" in cli("nudge", dispatch, "--text", "replace draft", code=1)
            assert read()["last_input"] == (2 if sent_enter else 1)
            assert (root / "entered.json").exists() == sent_enter
            if sent_enter:
                assert json.loads((root / "entered.json").read_text()) == [expected]
        if case in LATE_REDRAWS:
            assert (root / "late-redraw").is_file()
        if case == "restore-owner-lost":
            assert read()["data"]["cols"] > 64
        else:
            restored = read()["data"]
            assert (restored["cols"], restored["rows"]) == (64, initial_rows)
    finally:
        if case == "restore-owner-lost" and (root / "lease-expired").is_file() and not took_over:
            take_over()
        close = cli("close", dispatch)
        assert close["result"] == "completed" and close["cleanup"] == "confirmed", close
        assert not Path(launch["create"]["identity"]["containment"]["path"]).exists()
    print(f"BUNDLED_COMPOSER_PASS {case}", flush=True)


def exercise_recovery(cli, root, case, dispatch, attempt, ticket, read, status, baseline):
    reminder_text = "check resumed task"
    nudge = ("nudge", dispatch, "--text", reminder_text, "--message-id", "resumed-nudge")
    failure = cli(*nudge, code=1)
    prior = status()["audit"][-1]
    submitted = case == "resume-unknown"
    assert prior["result"] == "uncertain"
    if submitted:
        assert "uncertain" in failure and prior["inputResult"] == "uncertain", failure
    else:
        assert "enter-not-sent" in failure and prior["inputResult"] == "enter-not-sent", failure
        if not baseline:
            assert prior["draftResult"] == "may-remain"
        assert "Codex input sequence or viewport history could not be verified before nudge Enter" in failure
        assert RESUMED_RESPONSE in read()["data"]["text"]
    sequence = 2 if submitted else 1
    assert read()["last_input"] == sequence
    entered_file = root / "entered.json"
    assert entered_file.exists() == submitted

    (root / "publish-done").touch()
    wait_for((root / "callback.json").exists)
    callback = json.loads((root / "callback.json").read_text())
    receipt, = cli("wait", "--scope", "bundled-composer-fixture", "--dispatch", dispatch, "--timeout", 2)["messages"]
    assert receipt["attempt"] == attempt
    assert (receipt["id"], receipt["messageId"]) == (callback["message"], callback["messageId"])
    ack = cli("ack", callback["messageId"])
    assert ack["state"] == "processed" and ack["message"] == callback["message"]
    done = status()["messages"][0]
    assert done["state"] == "processed" and done["messageId"] == callback["messageId"]
    task = root / "next.md"
    task.write_text("next isolated task\n")
    follow = ("continue", dispatch, "--task", task, "--report", root / "next-report.md")

    def blocked(reason):
        error = cli(*follow, code=1)
        assert reason in error, error
        row = status()
        assert [event for event in row["audit"] if event["id"] == prior["id"]] == [prior]
        assert row["attempt"] == attempt and row["messages"] == [done]
        assert read()["last_input"] == sequence

    if submitted:
        blocked("input is pending or uncertain")
        assert json.loads(entered_file.read_text()) == [REMINDER_PREFIX + reminder_text]
        return
    if baseline:
        (root / "switch-view").touch()
        wait_for((root / "wrong-view").exists)
        (root / "switch-thread").touch()
        wait_for((root / "wrong-thread").exists)
        (root / "restore-thread").touch()
        wait_for((root / "thread-restored").exists)
        wait_for(lambda: RESUMED_RESPONSE in read()["data"]["text"] and reminder_text not in read()["data"]["text"])
        blocked("input is pending or uncertain")
        return
    occupied = "does not show a verified empty writable composer"
    blocked(occupied)
    (root / "foreign-draft").touch()
    wait_for((root / "foreign-ready").exists)
    wait_for(lambda: "foreign text" in read()["data"]["text"])
    blocked(occupied)
    assert "foreign text" in read()["data"]["text"]
    (root / "switch-view").touch()
    wait_for((root / "wrong-view").exists)
    wait_for(lambda: "Other thread item" in read()["data"]["text"])
    blocked("the visible Codex history does not match the original rollout")
    (root / "show-stale-view").touch()
    wait_for((root / "stale-view").exists)
    wait_for(lambda: RESUMED_RESPONSE in read()["data"]["text"] and RESPONSE_END not in read()["data"]["text"])
    blocked("the visible Codex history does not match the original rollout")
    (root / "show-newest-view").touch()
    wait_for((root / "newest-view").exists)
    wait_for(lambda: "Different newest response" in read()["data"]["text"])
    blocked("the visible Codex history does not match the original rollout")
    (root / "switch-thread").touch()
    wait_for((root / "wrong-thread").exists)
    blocked("could not verify the original live Codex rollout")
    (root / "restore-thread").touch()
    wait_for((root / "thread-restored").exists)
    rollout = root / "home" / "codex" / "sessions" / f'rollout-{(root / "session").read_text()}.jsonl'
    history_size = rollout.stat().st_size
    for stale, reason in [
        (b'{"type":', "Codex rollout has an incomplete or unreadable record"),
        ((json.dumps({"type": "event_msg", "payload": {
            "type": "user_message", "message": REMINDER_PREFIX + reminder_text}}) + "\n").encode(),
         "the nudge already occurs in the original Codex rollout"),
    ]:
        with rollout.open("ab") as history:
            history.write(stale)
        blocked(reason)
        with rollout.open("r+b") as history:
            history.truncate(history_size)

    with ThreadPoolExecutor(max_workers=2) as clients:
        answers = list(clients.map(lambda _: cli(*follow), range(2)))
    result, = [answer for answer in answers if not answer.get("duplicate")]
    replay, = [answer for answer in answers if answer.get("duplicate")]
    assert replay == {**result, "duplicate": True}
    assert result["round"] == 2 and result["attempt"] != attempt
    assert cli(*follow) == {**result, "duplicate": True}
    assert "input is pending or uncertain" in cli(*nudge, code=1)
    row = status()
    assert row["dispatch"] == dispatch and row["backendHandle"] == ticket
    assert row["messages"][0] == done
    assert [event for event in row["audit"] if event["id"] == prior["id"]] == [prior]
    assert row["audit"][-1]["recoversDraft"] == prior["id"]
    entered, = json.loads(entered_file.read_text())
    assert str(task) in entered and result["attempt"] in entered
    assert read()["last_input"] == 3
    recorded = [json.loads(line)["payload"].get("message") for line in rollout.read_text().splitlines()]
    assert recorded.count(entered) == 1 and REMINDER_PREFIX + reminder_text not in recorded


def ready(snapshot, case, initial_rows):
    data = snapshot["data"]
    marker = "• Retained history item" if case in OLD_ENTRIES else "• Prior history item 69"
    if case == "reply-empty":
        marker = "›"
    if (data["cols"] == 64 and data["rows"] == initial_rows and "model · fixture" in data["text"]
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

        def empty():
            view = call("read", styled=True)
            return view if "model · fixture" in view["text"] else None

        before = wait_for(empty)
        assert before["guardedPaste"] is True
        revision = before["viewportRevision"]
        assert call("input", text=PASTE.decode() + "alpha beta" + END_PASTE.decode(),
                    ifViewport=revision) == {"written": True, "viewportRevision": revision}

        def visible(text):
            view = call("read", styled=True)
            return view if "› " + text in view["text"] else None

        original = wait_for(lambda: visible("alpha beta"))["viewportRevision"]
        (root / "replace").touch()
        replaced = wait_for(lambda: visible("alphabeta"))["viewportRevision"]
        assert original != replaced
        assert call("input", text=PASTE.decode() + "foreign" + END_PASTE.decode(),
                    ifViewport=original) == {"written": False, "viewport_changed": True}
        assert visible("alphabeta"), "stale guarded paste altered a foreign draft"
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
        worker(sys.argv[2], sys.argv[3:])
    else:
        binary = Path(sys.argv[1]).resolve(strict=True)
        for case in sys.argv[2:] or ("viewport-guard", *CASES):
            if case not in (*CASES, "viewport-guard", "resume-recovery-base"):
                raise SystemExit(f"unknown bundled composer fixture case {case!r}")
            with tempfile.TemporaryDirectory(prefix="wfc-composer-") as directory:
                if case == "viewport-guard":
                    exercise_viewport_guard(binary, Path(directory).resolve())
                elif case == "resume-recovery-base":
                    exercise(binary, Path(directory).resolve(), "resume-recovery", baseline=True)
                else:
                    exercise(binary, Path(directory).resolve(), case)
