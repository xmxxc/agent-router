"""Windows phase 2. Real Codex app-server and queue, loopback-only Responses API."""
import argparse
import json
import os
import subprocess as sp
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.server import ThreadingHTTPServer
from pathlib import Path

from windows_codex_managed import Model


class BusyModel(Model):
    def respond(self, request):
        # Keep the first busy turn open until the test has submitted two waves.
        if "BUSY-A" in str(request["input"]) and not self.server.busy.is_set():
            self.server.busy.set()
            if not self.server.release.wait(45):
                self.send_error(408)
                return
        latest = str(request["input"][-1])
        if any(token in latest for token in ("MULTI-BEGIN", "MULTI-FIRST")):
            return super().respond(request, json.dumps({"wfcQuestion": "Confirm next step?"}))
        if "MULTI-SECOND" in latest:
            return super().respond(request, "MULTI-DONE")
        if "DIALOG-TASK-" in latest:
            marker = latest.split("DIALOG-TASK-", 1)[1][0]
            return super().respond(request, json.dumps({"wfcQuestion": f"Choose for {marker}?"}))
        if "DIALOG-ANSWER-" in latest:
            marker = latest.split("DIALOG-ANSWER-", 1)[1][0]
            return super().respond(request, f"DIALOG-DONE-{marker}")
        try:
            super().respond(request, "B" if "Use A or B?" in latest else "READY")
        except ConnectionError:
            if "BUSY-A" not in latest:
                raise


class Harness:
    def __init__(self, root, wfc, server):
        self.root, self.wfc, self.server = root, wfc, server
        exe = Path(os.environ["CODEX_APP_RUNTIME_CLI_PATH"]).resolve(strict=True)
        home = root / "home"
        home.mkdir()
        self.work = root / "work"
        self.work.mkdir()
        self.env = {k: v for k, v in os.environ.items()
                    if not k.upper().startswith(("CODEX_", "WFC_", "OPENAI_", "OPENCODE_", "GIT_"))}
        self.env.update(CODEX_HOME=str(home), WFC_STATE=str(root / "state"),
                        CODEX_APP_RUNTIME_CLI_PATH=str(exe),
                        PATH=str(exe.parent) + os.pathsep + self.env["PATH"],
                        GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file")
        (home / "config.toml").write_text(f"""model_provider="localtest"
model="gpt-5.4"
[model_providers.localtest]
name="localtest"
base_url="http://127.0.0.1:{server.server_port}/v1"
wire_api="responses"
[features]
daemon_auto_start=false
plugins=false
remote_plugin=false
""", encoding="utf-8")

    def command(self, *args, **changes):
        result = sp.run([self.wfc, *args], cwd=self.work, env={**self.env, **changes},
                        capture_output=True, timeout=45)
        assert result.returncode == 0, (args, result.stderr)
        return json.loads(result.stdout)

    def report(self, scope, name):
        path = self.work / (name + ".md")
        path.write_text(name, encoding="utf-8")
        row = self.command("dispatch", "--scope", scope, "--cwd", self.work, "--role", "test",
                           "--task", path, "--report", path, "--", sys.executable, "-c", "pass")
        receipt = self.command("done", "--attempt", row["attempt"], "--report", path,
                               WFC_DISPATCH=row["dispatch"])
        return row["dispatch"], receipt["messageId"]

    def messages(self, dispatch):
        return self.command("status", "--dispatch", dispatch)["dispatches"][0]["messages"]

    def relay(self, thread, scope, seconds=6):
        sp.run([self.wfc, "relay", "--codex-thread", thread, "--queue",
                "--scope", scope, "--for", str(seconds)],
               env=self.env, cwd=self.work, check=True, timeout=seconds + 15)

    @contextmanager
    def online(self, *args, turns=1):
        wait = ["--wait-next"] if turns == 1 else ["--wait-turns", str(turns)]
        with sp.Popen([self.wfc, "codex", *args, *wait], cwd=self.work,
                      env=self.env, stdout=sp.PIPE) as proc:
            try:
                yield proc
            finally:
                self.server.release.set()
                if proc.poll() is None:
                    proc.kill()

    def history(self, thread):
        return self.command("codex", "history", thread)["turns"]

    def confirm(self, mid, **changes):
        first = self.command("ack", mid, **changes)
        again = self.command("ack", mid, **changes)
        assert first["messageId"] == again["messageId"] == mid
        assert first["state"] == again["state"] == "processed"
        assert first["statusVersion"] == again["statusVersion"]
        assert not first["duplicate"] and again["duplicate"]


def event(pool, proc):
    line = pool.submit(proc.stdout.readline).result(timeout=40)
    assert line, proc.poll()
    row = json.loads(line)
    assert row["status"] == "completed"
    return row["threadId"]


def delegate(h):
    title = "WFC · 只读检查"
    task = h.work / "test task.md"
    task.write_text("WORKER-MARKER", encoding="utf-8")
    args = ("codex", "delegate", "--title", title, "--task", task)
    missing = sp.run([h.wfc, *args], env=h.env, cwd=h.work, capture_output=True, timeout=10)
    assert missing.returncode and b"CODEX_THREAD_ID" in missing.stderr and not h.server.requests, missing.stderr
    aid = h.command("codex", "start", "CONTROLLER-MARKER")["threadId"]
    with ThreadPoolExecutor(2) as pool, h.online("resume", aid, "BUSY-A") as parent:
        assert h.server.busy.wait(15)
        future = pool.submit(h.command, *args, "--model", "gpt-5.4-mini", "--effort", "high",
                             CODEX_THREAD_ID=aid, PATH=os.defpath)
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            status = h.command("status")
            if status["dispatches"] and status["dispatches"][0].get("last"):
                break
            if future.done():
                raise AssertionError(future.result())
            time.sleep(0.15)
        assert status["dispatches"][0]["last"]["state"] == "unsent"
        assert any(w["kind"] == "relay" and w["thread"] == aid for w in status["waiters"])
        h.server.release.set()
        assert event(pool, parent) == aid
        row = future.result(timeout=30)
        assert row["threadId"] != aid and row["title"] == title
        assert event(pool, parent) == aid
    message, = h.messages(row["dispatch"])
    assert message["scope"] == row["scope"] and message["state"] == "received"
    assert message["type"] == "done" and message["messageId"] == row["messageId"]
    report = json.loads(Path(message["report"]).read_text(encoding="utf-8"))
    assert report["answer"] == "READY" and report["threadId"] == row["threadId"]
    saved, = h.command("status", "--dispatch", row["dispatch"])["dispatches"]
    native = saved["codexTask"]
    assert Path(saved["cwd"]).samefile(h.work) and native["title"] == title
    assert native["threadId"] == row["threadId"] and saved["worker"]["state"] == "exited"
    assert native["requestedModel"] == native["model"] == "gpt-5.4-mini"
    assert native["requestedEffort"] == "high"
    worker, = [r for r in h.server.requests if "WORKER-MARKER" in str(r["input"][-1])]
    assert (worker["model"], worker["reasoning"]["effort"]) == ("gpt-5.4-mini", "high")
    assert all(r["model"] == "gpt-5.4" for r in h.server.requests if r is not worker)
    assert row["messageId"] in str(h.history(aid)[-1]["items"])
    child = h.command("codex", "history", row["threadId"])
    assert child["name"] == title and len(child["turns"]) == 1
    assert "WORKER-MARKER" in str(child["turns"]) and "CONTROLLER-MARKER" not in str(child["turns"])
    assert h.command("codex", "resume", child["id"], "FOLLOW-UP")["threadId"] == child["id"]
    assert "WORKER-MARKER" in str(h.server.requests[-1]["input"])
    h.confirm(row["messageId"])
    task.write_text("WFC-FAIL-FIXTURE", encoding="utf-8")
    with ThreadPoolExecutor(1) as pool, h.online("resume", aid, "EXPECT-FAULT") as parent:
        assert event(pool, parent) == aid
        failed = sp.run([h.wfc, *args], cwd=h.work, env={**h.env, "CODEX_THREAD_ID": aid},
                        capture_output=True, timeout=40)
        assert failed.returncode and b"turn ended with status" in failed.stderr, failed.stderr
        fault = json.loads(failed.stdout)
        assert event(pool, parent) == aid
    failed_row, = h.command("status", "--dispatch", fault["dispatch"])["dispatches"]
    assert failed_row["status"] == "failed" and failed_row["codexTask"]["controller"] == aid
    assert failed_row["codexTask"]["threadId"] == fault["threadId"] != aid
    assert failed_row["codexTask"]["turnId"] == fault["turnId"]
    notice, = failed_row["messages"]
    assert notice["type"] == "exited" and notice["kind"] == "turn_failed"
    assert notice["state"] == "received" and notice["messageId"] in str(h.history(aid)[-1])
    assert "WFC-FAIL-FIXTURE" in str(h.history(fault["threadId"]))
    h.confirm(notice["messageId"])
    h.relay(aid, fault["scope"], 1)
    assert len(h.messages(fault["dispatch"])) == 1
    status = h.command("status")
    assert not status["waiters"] and not status["undelivered"]
    assert len(h.history(aid)) == 5
    assert len(list((h.root / "state/codex-reports").glob("*.json"))) == 1
    print("PASS named Codex delegate, busy original wake, ACK, resume and no false done on failure")


def interrupted(h):
    aid = h.command("codex", "start", "CONTROLLER")["threadId"]
    other = h.command("codex", "start", "UNRELATED")["threadId"]
    task = h.work / "paused.md"
    task.write_text("BUSY-A", encoding="utf-8")
    args = [h.wfc, "codex", "delegate", "--task", task, "--title", "Pause"]
    for mode in ("lost", "cancel"):
        h.server.busy.clear()
        h.server.release.clear()
        with sp.Popen(args, cwd=h.work, env={**h.env, "CODEX_THREAD_ID": aid},
                      stdout=sp.PIPE, stderr=sp.DEVNULL) as proc:
            try:
                assert h.server.busy.wait(15)
                live, = [row for row in h.command("status")["dispatches"] if row["status"] == "online"]
                dispatch = live["dispatch"]
                native = live["codexTask"]
                assert native["threadId"] != aid and native["turnId"] and native["controller"] == aid
                if mode == "lost":
                    proc.kill()
                    proc.wait(timeout=10)
                    h.relay(other, live["scope"], 2)
                    lost, = h.messages(dispatch)
                    assert lost["state"] == "unsent", lost
                    receipt, = h.command("wait", "--dispatch", dispatch, "--timeout", "2")["messages"]
                    assert receipt["kind"] == "supervisor_lost" and receipt["type"] == "unknown"
                    assert receipt["runtimeEvidence"]["turnId"] == native["turnId"]
                    h.confirm(receipt["messageId"])
                else:
                    rejected = sp.run([h.wfc, "codex", "cancel", dispatch], cwd=h.work,
                                      env={**h.env, "CODEX_THREAD_ID": native["threadId"]},
                                      capture_output=True, timeout=5)
                    assert rejected.returncode and b"original controller" in rejected.stderr, rejected.stderr
                    result = h.command("codex", "cancel", dispatch, CODEX_THREAD_ID=aid)
                    assert result["cancelRequested"] is True
                    proc.wait(timeout=10)
                h.relay(aid, live["scope"], 1)
                final, = h.command("status", "--dispatch", dispatch)["dispatches"]
                assert final["status"] == ("cancelled" if mode == "cancel" else "unknown"), final
                assert len(final["messages"]) == (0 if mode == "cancel" else 1)
            finally:
                h.server.release.set()
                if proc.poll() is None:
                    proc.kill()
    print("PASS interrupted native task keeps thread, one unknown notice, owner-only cancel stays quiet")


def dialog(h):
    # Three simultaneous workers have independent native histories and return routes.
    config = Path(h.env["CODEX_HOME"]) / "config.toml"
    before = config.read_bytes()
    cases = {
        "A": (["--model", "gpt-5.4-mini", "--effort", "high"], "gpt-5.4-mini", "high"),
        "B": (["--effort", "low"], "gpt-5.4", "low"),
        "C": ([], "gpt-5.4", None),
    }
    with ThreadPoolExecutor(6) as pool, h.online("start", "PARENT-A", turns=2) as a, \
            h.online("start", "PARENT-B", turns=2) as b, h.online("start", "PARENT-C", turns=2) as c:
        parents = dict(zip("ABC", (a, b, c)))
        ids = {key: event(pool, parent) for key, parent in parents.items()}
        jobs = {}
        for key, (options, _, _) in cases.items():
            task = h.work / f"{key}.md"
            task.write_text(f"DIALOG-TASK-{key}", encoding="utf-8")
            jobs[key] = pool.submit(sp.run, [h.wfc, "codex", "delegate", *options, "--questions",
                                    "--title", f"Review {key}", "--task", task], cwd=h.work,
                                    env={**h.env, "CODEX_THREAD_ID": ids[key]}, capture_output=True, timeout=115)
        questions = {}
        for key, parent in parents.items():
            assert event(pool, parent) == ids[key]
            row, = [r for r in h.command("status")["dispatches"] if r["codexTask"]["controller"] == ids[key]]
            assert row["status"] == "waiting-human", row
            assert row["codexTask"]["title"] == f"Review {key}"
            _, expected_model, _ = cases[key]
            assert row["codexTask"]["model"] == expected_model
            msg, = h.messages(row["dispatch"])
            assert msg["question"] == f"Choose for {key}?" and msg["state"] == "received"
            questions[key] = msg
        def answer(key):
            qid = str(questions[key]["id"])
            wrong = ids["B" if key == "A" else "A"]
            def reject(thread):
                response = sp.run([h.wfc, "reply", qid, "WRONG"], cwd=h.work,
                                  env={**h.env, "CODEX_THREAD_ID": thread}, capture_output=True, timeout=5)
                assert response.returncode, response.stdout
            reject(wrong)
            h.command("reply", qid, f"DIALOG-ANSWER-{key}", CODEX_THREAD_ID=ids[key])
            reject(ids[key])
        list(pool.map(answer, "CAB"))
        for key, parent in parents.items():
            assert event(pool, parent) == ids[key]
            job = jobs[key].result(timeout=30)
            assert job.returncode == 0, job.stderr
            row = json.loads(job.stdout)
            question, reply, done = h.messages(row["dispatch"])
            assert question["state"] == "processed" and reply["inputResult"] == "accepted"
            assert done["type"] == "done" and done["state"] == "received"
            assert done["messageId"] == row["messageId"] != question["messageId"]
            h.confirm(done["messageId"])
            first, second = h.history(row["threadId"])
            assert f"DIALOG-TASK-{key}" in str(first) and f"DIALOG-ANSWER-{key}" in str(second)
            assert "WRONG" not in str(second) and f"DIALOG-DONE-{key}" in str(second)
            assert json.loads(Path(row["report"]).read_text(encoding="utf-8"))["answer"] == f"DIALOG-DONE-{key}"
            base, ask, finish = h.history(ids[key])
            assert question["messageId"] in str(ask) and done["messageId"] in str(finish)
            assert all(q["messageId"] not in str([base, ask, finish]) for k, q in questions.items() if k != key)
            _, expected_model, expected_effort = cases[key]
            for marker in ("DIALOG-TASK-", "DIALOG-ANSWER-"):
                req, = [r for r in h.server.requests if marker + key in str(r["input"][-1])]
                assert req["model"] == expected_model
                if expected_effort is not None:
                    assert req["reasoning"]["effort"] == expected_effort
    assert config.read_bytes() == before
    print("PASS three Codex question/reply/done loops, original threads, no duplicate or cross-chat answers")


def multi(h, single=False):
    task = h.work / "multi.md"
    task.write_text("MULTI-BEGIN", encoding="utf-8")
    answers = ("MULTI-FIRST",) if single else ("MULTI-FIRST", "MULTI-SECOND")
    options = ["--questions"] if single else ["--max-questions", "2"]
    with ThreadPoolExecutor(1) as pool, h.online("start", "MULTI-PARENT", turns=len(answers)+1) as parent:
        aid = event(pool, parent)
        env = {**h.env, "CODEX_THREAD_ID": aid}
        args = [h.wfc, "codex", "delegate", "--title", "Two decisions", "--task", task,
                *options, "--model", "gpt-5.4-mini", "--effort", "high"]
        with sp.Popen(args, cwd=h.work, env=env, stdout=sp.PIPE) as proc:
            try:
                questions = []
                for answer in answers:
                    assert event(pool, parent) == aid
                    row, = h.command("status")["dispatches"]
                    current = h.messages(row["dispatch"])[-1]
                    assert current["type"] == "question" and current["question"] == "Confirm next step?"
                    assert current["state"] == "received"
                    if questions:
                        assert current["id"] != questions[0]["id"]
                        stale = sp.run([h.wfc, "reply", str(questions[0]["id"]), "STALE"],
                                       cwd=h.work, env=env, capture_output=True, timeout=10)
                        assert stale.returncode
                    questions.append(current)
                    h.command("reply", str(current["id"]), answer, CODEX_THREAD_ID=aid)
                assert event(pool, parent) == aid
                out, _ = proc.communicate(timeout=15)
                receipt = json.loads(out)
                final, = h.command("status", "--dispatch", receipt["dispatch"])["dispatches"]
                assert final["codexTask"]["questionCount"] == final["codexTask"]["maxQuestions"] == len(answers)
                if single:
                    assert proc.returncode and receipt["kind"] == "question_limit"
                    q, reply, notice = final["messages"]
                    assert q["state"] == "processed" and reply["inputResult"] == "accepted"
                    assert notice["type"] == "blocked" and notice["kind"] == "question_limit"
                    h.confirm(notice["messageId"])
                    print("PASS --questions still stops at one question without a false done")
                    return
                assert proc.returncode == 0
                thread = receipt["threadId"]
                assert thread == row["codexTask"]["threadId"]
                q1, r1, q2, r2, done = h.messages(receipt["dispatch"])
                assert q1["state"] == q2["state"] == "processed"
                assert r1["inputResult"] == r2["inputResult"] == "accepted"
                assert done["type"] == "done" and done["messageId"] == receipt["messageId"]
                turns = h.history(thread)
                assert len(turns) == 3 and "MULTI-DONE" in str(turns[-1]) and "STALE" not in str(turns)
                child_requests = [r for r in h.server.requests if r["model"] == "gpt-5.4-mini"]
                assert len(child_requests) == 3
                assert all(r["reasoning"]["effort"] == "high" for r in child_requests)
                h.confirm(done["messageId"])
            finally:
                if proc.poll() is None:
                    proc.kill()
    print("PASS two identical questions, distinct replies, one native thread and one completion")


def takeover(h, *, writable=False, revoke=None):
    task = h.work / "question.md"
    task.write_text("DIALOG-TASK-H", encoding="utf-8")
    with ThreadPoolExecutor(1) as pool, h.online("start", "KEEP-HISTORY", turns=2) as parent:
        aid = event(pool, parent)
        env = {**h.env, "CODEX_THREAD_ID": aid}
        options = ["--workspace-write"] if writable else []
        with sp.Popen([h.wfc, "codex", "delegate", "--title", "Hand off", "--task", task, "--questions", *options],
                      cwd=h.work, env=env, stdout=sp.PIPE, stderr=sp.DEVNULL) as proc:
            try:
                assert event(pool, parent) == aid
                row, = [r for r in h.command("status")["dispatches"] if r["codexTask"]["controller"] == aid]
                thread = row["codexTask"]["threadId"]
                question, = h.messages(row["dispatch"])
                if revoke:
                    revoke()
                else:
                    h.command("codex", "resume", thread, "USER-TOOK-OVER")
                result = sp.run([h.wfc, "reply", str(question["id"]), "OBSOLETE"], env=env,
                                cwd=h.work, capture_output=True, timeout=10)
                assert result.returncode, result.stdout
                assert event(pool, parent) == aid and proc.wait(timeout=10) != 0
                q, reply, stop = h.messages(row["dispatch"])
                assert q["withdrawn"] and reply["inputResult"] == "not-submitted", reply
                assert stop["kind"] == ("project_trust_required" if revoke else "conversation_changed")
                turns = h.history(thread)
                assert "OBSOLETE" not in str(turns)
                if revoke:
                    assert len(turns) == 1
                else:
                    assert len(turns) == 2 and "USER-TOOK-OVER" in str(turns)
                h.confirm(stop["messageId"])
            finally:
                if proc.poll() is None:
                    proc.kill()
    print("PASS stale reply withheld after", "trust revocation" if revoke else "manual takeover")


def cancel_question(h, *, writable=False):
    aid = h.command("codex", "start", "PARENT")["threadId"]
    task = h.work / "pending.md"
    task.write_text("DIALOG-TASK-Q", encoding="utf-8")
    options = ["--workspace-write"] if writable else []
    with h.online("resume", aid, "BUSY-A"), sp.Popen(
            [h.wfc, "codex", "delegate", "--title", "Pending", "--task", task, "--questions", *options],
            env={**h.env, "CODEX_THREAD_ID": aid}, cwd=h.work, stderr=sp.DEVNULL) as proc:
        try:
            assert h.server.busy.wait(15)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                rows = [r for r in h.command("status")["dispatches"] if r["codexTask"]["controller"] == aid]
                if rows and rows[0]["status"] == "waiting-human":
                    break
                time.sleep(0.1)
            row, = rows
            assert row["last"]["state"] == "unsent"
            h.command("codex", "cancel", row["dispatch"], CODEX_THREAD_ID=aid)
            assert proc.wait(timeout=5) != 0
            final, = h.command("status", "--dispatch", row["dispatch"])["dispatches"]
            assert final["status"] == "cancelled" and final["last"]["withdrawn"]
            assert len(final["messages"]) == 1
        finally:
            if proc.poll() is None:
                proc.kill()
    print("PASS cancelling a question before delivery withdraws it while original chat is busy")


def batch(h):
    aid = h.command("codex", "start", "READY-A")["threadId"]
    with (ThreadPoolExecutor(4) as pool, h.online("start", "READY-B") as b,
          h.online("resume", aid, "BUSY-A") as a):
        bid = event(pool, b)
        assert aid != bid and h.server.busy.wait(15)
        group = [h.report("alpha", "A1"), h.report("alpha", "A2")]
        other = h.report("beta", "B1")
        h.relay(aid, "alpha", 3)
        for dispatch, mid in group:
            receipt, = h.messages(dispatch)
            assert receipt["messageId"] == mid and receipt["state"] == "unsent", receipt
        group.append(h.report("alpha", "A3"))
        with ThreadPoolExecutor(2) as relays:
            sends = [relays.submit(h.relay, tid, scope) for tid, scope in [(aid, "alpha"), (bid, "beta")]]
            h.server.release.set()
            assert event(pool, a) == aid
            for send in sends:
                send.result(timeout=25)
        assert event(pool, a) == aid and event(pool, b) == bid
        assert a.wait(timeout=10) == b.wait(timeout=10) == 0
    for tid, count, expected, excluded in [(aid, 3, group, [other]), (bid, 2, [other], group)]:
        turns = h.history(tid)
        assert len(turns) == count
        wake = str(turns[-1]["items"])
        for dispatch, mid in expected:
            assert mid in wake and mid not in str(turns[:-1])
            msg, = h.messages(dispatch)
            assert msg["state"] == "received" and msg["messageId"] == mid
            h.confirm(mid)
        assert all(mid not in str(turns) for _, mid in excluded)
    assert len(h.server.requests) == 5
    print("PASS busy A: 2+1 messages in one wake, B: one independent wake, four idempotent ACKs")


def question(h, opencode, *, attach_task):
    from windows_question_native import verify

    scope = "phase2-ask-attached" if attach_task else "phase2-ask"
    work = h.root / scope
    work.mkdir()
    with ThreadPoolExecutor(1) as pool, h.online("start", "READY-Q", turns=2) as controller:
        thread = event(pool, controller)

        def on_question(root, env, number, dispatch):
            msg, = h.messages(dispatch)
            assert msg["id"] == number
            assert event(pool, controller) == thread
            saved = h.history(thread)
            assert len(saved) == 2 and msg["messageId"] in str(saved[-1]["items"])
            # Only this controlled fixture maps an exact response to a WFC reply.
            answers = [i["text"] for i in saved[-1]["items"] if i["type"] == "agentMessage"]
            assert answers == ["B"], answers
            assert h.messages(dispatch)[0]["state"] == "received"

        # Keep one return channel open before dispatch and through both wakes.
        args = [h.wfc, "relay", "--codex-thread", thread, "--queue", "--scope", scope, "--for", "120"]
        with sp.Popen(args, env=h.env, cwd=h.work) as relay:
            try:
                deadline = time.monotonic() + 10
                while not any(w["pid"] == relay.pid and w["thread"] == thread and w["scope"] == scope
                              for w in h.command("status")["waiters"]):
                    assert relay.poll() is None and time.monotonic() < deadline
                    time.sleep(.1)
                dispatch = verify(h.wfc, opencode, work, on_question, {**h.env, "WFC_SCOPE": scope},
                                  attach_task=attach_task)
                assert event(pool, controller) == thread and controller.wait(timeout=10) == 0
                question, reply, done = h.messages(dispatch)
                assert question["state"] == "processed" and done["state"] == "received"
                assert relay.poll() is None
            finally:
                if relay.poll() is None:
                    relay.terminate()
                relay.wait(timeout=8)
        turns = h.history(thread)
        assert len(turns) == 3 and done["messageId"] in str(turns[-1]["items"])
        assert question["messageId"] not in str(turns[-1]["items"])
        h.confirm(done["messageId"])
        assert not h.command("status")["waiters"]
    print(f"PASS {scope} on one relay: OpenCode ask -> Codex B -> driver reply -> same OpenCode done "
          "-> same Codex received and exited -> driver ACK by ID")


def stop(h, opencode):
    from windows_stop import verify_native

    work = h.root / "worker"
    work.mkdir()
    scope = "phase2-stop"
    with ThreadPoolExecutor(1) as pool, h.online("start", "READY-STOP") as controller:
        thread = event(pool, controller)
        dispatch = verify_native(h.wfc, opencode, work, h.env, scope)
        msg, = h.messages(dispatch)
        assert msg["state"] == "unsent" and msg["kind"] == "turn_stopped"
        h.relay(thread, scope)
        assert event(pool, controller) == thread and controller.wait(timeout=10) == 0
        turns = h.history(thread)
        assert len(turns) == 2
        wake = str(turns[-1]["items"])
        assert msg["messageId"] in wake and "missing_report" in wake
        h.confirm(msg["messageId"])
        h.relay(thread, scope, 2)
        receipt, = h.messages(dispatch)
        assert receipt["state"] == "processed" and receipt["messageId"] == msg["messageId"]
    print("PASS OpenCode turn without report -> one original Codex wake, processed after relay restart")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wfc", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--question", type=Path, metavar="OPENCODE_EXE")
    mode.add_argument("--stop", type=Path, metavar="OPENCODE_EXE")
    mode.add_argument("--delegate", action="store_true")
    mode.add_argument("--interrupted", action="store_true")
    mode.add_argument("--dialog", action="store_true")
    mode.add_argument("--multi", action="store_true")
    mode.add_argument("--question-limit", action="store_true")
    mode.add_argument("--takeover", action="store_true")
    mode.add_argument("--cancel-question", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="wfc phase2 ") as tmp, ThreadingHTTPServer(
            ("127.0.0.1", 0), BusyModel) as server:
        server.busy = threading.Event()
        server.release = threading.Event()
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            harness = Harness(Path(tmp), args.wfc.resolve(strict=True), server)
            if args.multi or args.question_limit:
                multi(harness, args.question_limit)
            elif args.cancel_question:
                cancel_question(harness)
            elif args.takeover:
                takeover(harness)
            elif args.dialog:
                dialog(harness)
            elif args.interrupted:
                interrupted(harness)
            elif args.delegate:
                delegate(harness)
            elif args.question:
                for attach in (False, True):
                    question(harness, args.question.resolve(strict=True), attach_task=attach)
            elif args.stop:
                stop(harness, args.stop.resolve(strict=True))
            else:
                batch(harness)
        finally:
            server.release.set()
            server.shutdown()
