"""Windows native Codex. Parked questions survive all WFC processes exiting."""
import json
from pathlib import Path
import subprocess as sp
import sys
import threading
from concurrent.futures import ThreadPoolExecutor

from windows_codex_write import linked_workspace, run_loopback
from windows_phase2 import event


def park(h, marker="MULTI-BEGIN", *options):
    task = h.root / "task.md"
    task.write_text(marker, encoding="utf-8")
    with ThreadPoolExecutor(1) as pool, h.online("start", "PARK-PARENT") as parent:
        owner = event(pool, parent)
        result = h.command("codex", "delegate", "--title", "Overnight", "--task", task,
                           "--park-questions", *options, CODEX_THREAD_ID=owner)
        assert event(pool, parent) == owner
        assert parent.wait(timeout=12) == 0
    assert result["type"] == "question" and result["parked"] is True
    status = h.command("status", "--dispatch", result["dispatch"])
    row, = status["dispatches"]
    assert row["status"] == "waiting-human" and row["backendAlive"] is False
    assert row["worker"]["state"] == "waiting" and not status["waiters"]
    question, = row["messages"]
    assert question["id"] == result["questionId"] and question["messageId"] == result["messageId"]
    assert question["state"] == "received" and row["codexTask"]["controller"] == owner
    assert result["threadId"] != owner
    return owner, result


def resume(h, owner, question, answer):
    with ThreadPoolExecutor(1) as pool, h.online("resume", owner, "BACK-AT-DESK") as parent:
        assert event(pool, parent) == owner
        output = h.command("reply", str(question["questionId"]), answer, CODEX_THREAD_ID=owner)
        assert event(pool, parent) == owner
        assert parent.wait(timeout=12) == 0
    assert output["replied"] == question["questionId"]
    assert output["threadId"] == question["threadId"]
    assert output["dispatch"] == question["dispatch"]
    return output


def denied(h, owner, *args, cwd=None, **changes):
    run = sp.run([h.wfc, *args], cwd=cwd or h.work, capture_output=True, timeout=15,
                 env={**h.env, "CODEX_THREAD_ID": owner, **changes})
    assert run.returncode and not run.stdout, (args, run.stdout, run.stderr)


def dialogue(h):
    owner, first = park(h, "MULTI-BEGIN", "--max-questions", "2",
                        "--model", "gpt-5.4-mini", "--effort", "high")
    h.relay(owner, first["scope"], 1)
    assert [m["type"] for m in h.messages(first["dispatch"])] == ["question"]
    print("PASS parked question has no live process, relay or false supervisor_lost")
    other = h.command("codex", "start", "UNRELATED")["threadId"]
    assert h.command("codex", "pending", CODEX_THREAD_ID=other) == {"questions": []}
    pending, = h.command("codex", "pending", CODEX_THREAD_ID=owner)["questions"]
    assert pending["question"] == "Confirm next step?" and pending["title"] == "Overnight"
    assert Path(pending["cwd"]).samefile(h.work)
    for key in ("questionId", "dispatch", "threadId", "messageId"):
        assert pending[key] == first[key]
    assert h.messages(first["dispatch"])[0]["state"] == "received"
    print("PASS pending only lists this controller's question and does not acknowledge it")
    args = ("reply", str(first["questionId"]), "STALE")
    denied(h, other, *args)
    denied(h, owner, *args, cwd=h.root)
    denied(h, owner, *args, CODEX_HOME=str(h.root))
    denied(h, owner, *args[:2], "  ")
    denied(h, other, "codex", "cancel", first["dispatch"])
    assert len(h.messages(first["dispatch"])) == 1
    second = resume(h, owner, first, "MULTI-FIRST")
    denied(h, owner, *args)
    assert second["parked"] and second["questionId"] != first["questionId"]
    pending, = h.command("codex", "pending", CODEX_THREAD_ID=owner)["questions"]
    assert pending["questionId"] == second["questionId"]
    done = resume(h, owner, second, "MULTI-SECOND")
    assert done["type"] == "done" and not done["parked"]
    assert h.command("codex", "pending", CODEX_THREAD_ID=owner) == {"questions": []}
    history = h.messages(done["dispatch"])
    assert [m["type"] for m in history] == ["question", "reply", "question", "reply", "done"]
    assert [m["inputResult"] for m in history[1::2]] == ["accepted", "accepted"]
    child = h.history(done["threadId"])
    assert len(child) == 3 and "MULTI-DONE" in str(child[-1])
    assert len(h.history(other)) == 1
    requests = [r for r in h.server.requests if r["model"] == "gpt-5.4-mini"]
    assert len(requests) == 3 and all(r["reasoning"]["effort"] == "high" for r in requests)
    denied(h, other, "ack", done["messageId"])
    denied(h, owner, "ack", done["messageId"], CODEX_HOME=str(h.root))
    denied(h, "", "ack", done["messageId"])
    assert h.messages(done["dispatch"])[-1]["state"] == "received"
    h.confirm(done["messageId"], CODEX_THREAD_ID=owner)
    print("PASS two process restarts, one thread, chosen model/effort, two answers and one done")
    owner, parked = park(h, "DIALOG-TASK-Q")
    cancel = h.command("codex", "cancel", parked["dispatch"], CODEX_THREAD_ID=owner)
    assert cancel["cancelRequested"]
    denied(h, owner, "reply", str(parked["questionId"]), "TOO-LATE")
    row, = h.command("status", "--dispatch", parked["dispatch"])["dispatches"]
    assert row["status"] == "cancelled" and row["backendAlive"] is False
    assert len(row["messages"]) == 1 and row["messages"][0]["withdrawn"] is True
    assert h.command("codex", "pending", CODEX_THREAD_ID=owner) == {"questions": []}
    assert len(h.history(parked["threadId"])) == 1
    print("PASS stale, wrong owner, wrong home/cwd, empty and cancelled replies do not run")


def stopped(h, owner, question, answer, kind):
    with ThreadPoolExecutor(1) as pool, h.online("resume", owner, "BACK-AT-DESK") as parent:
        assert event(pool, parent) == owner
        output = sp.run([h.wfc, "reply", str(question["questionId"]), answer], cwd=h.work,
                        env={**h.env, "CODEX_THREAD_ID": owner}, timeout=45, capture_output=True)
        assert output.returncode and json.loads(output.stdout)["kind"] == kind, output
        assert event(pool, parent) == owner
    original, reply, notice = h.messages(question["dispatch"])
    assert original["withdrawn"] and reply["inputResult"] == "not-submitted"
    assert notice["kind"] == kind and notice["type"] == "blocked"
    assert answer not in str(h.history(question["threadId"]))
    assert not h.command("codex", "pending", CODEX_THREAD_ID=owner)["questions"]
    h.confirm(notice["messageId"], CODEX_THREAD_ID=owner)


def workspace(h):
    repo, config = linked_workspace(h)
    with config.open("a", encoding="utf-8") as f:
        f.write(f"[projects.'{repo}']\ntrust_level=\"trusted\"\n")
    before = config.read_bytes()
    draft = h.work / "draft file.txt"
    draft.write_text("original", encoding="utf-8")
    owner, question = park(h, "DIALOG-TASK-W", "--workspace-write")
    draft.write_text("modified", encoding="utf-8")
    stopped(h, owner, question, "WRITE-PLEASE", "workspace_changed")
    result = h.work / "review-result.txt"
    assert not result.exists()
    for args in (["add", draft.name], ["-c", "user.name=test", "-c", "user.email=test@example.org",
                                      "commit", "-m", "tracked draft"]):
        sp.run(["git", *args], cwd=h.work, env=h.env, capture_output=True, check=True)
    draft.write_text("one edit", encoding="utf-8")
    owner, question = park(h, "DIALOG-TASK-W", "--workspace-write")
    draft.write_text("two edit", encoding="utf-8")
    stopped(h, owner, question, "WRITE-PLEASE", "workspace_changed")
    owner, question = park(h, "DIALOG-TASK-W", "--workspace-write")
    sp.run(["git", "switch", "-c", "same-tip"], cwd=h.work, env=h.env, capture_output=True, check=True)
    stopped(h, owner, question, "WRITE-PLEASE", "workspace_changed")
    assert not result.exists()
    print("PASS equally sized tracked and untracked edits and a branch change at the same HEAD block replies")
    owner, question = park(h, "DIALOG-TASK-W", "--workspace-write")
    done = resume(h, owner, question, "WRITE-PLEASE")
    assert done["type"] == "done" and result.read_text().strip() == "WFC-WRITE-OK"
    assert config.read_bytes() == before and not (repo / result.name).exists()
    h.confirm(done["messageId"], CODEX_THREAD_ID=owner)
    owner, question = park(h, "DIALOG-TASK-W", "--workspace-write")
    revoked = before.replace(b'trust_level="trusted"', b'trust_level="untrusted"')
    config.write_bytes(revoked)
    stopped(h, owner, question, "REVOKED", "project_trust_required")
    assert config.read_bytes() == revoked
    print("PASS parked workspace write, changed draft withheld and revoked trust preserved")


def takeover(h):
    owner, question = park(h, "DIALOG-TASK-H")
    h.command("codex", "resume", question["threadId"], "PERSON-CONTINUED")
    stopped(h, owner, question, "OBSOLETE", "conversation_changed")
    turns = h.history(question["threadId"])
    assert len(turns) == 2 and "PERSON-CONTINUED" in str(turns[-1])
    print("PASS manual takeover prevents a stale answer from reaching the child")


def race(h):
    owner, question = park(h, "DIALOG-TASK-R")
    gate = threading.Barrier(2, timeout=10)

    def send(answer):
        gate.wait()
        return sp.run([h.wfc, "reply", str(question["questionId"]), answer], cwd=h.work,
                      env={**h.env, "CODEX_THREAD_ID": owner}, timeout=45, capture_output=True)

    with ThreadPoolExecutor(2) as pool, h.online("resume", owner, "RACE-PARENT") as parent:
        assert event(pool, parent) == owner
        answers = ("DIALOG-ANSWER-X", "DIALOG-ANSWER-Y")
        results = list(pool.map(send, answers))
        assert event(pool, parent) == owner
        assert parent.wait(timeout=12) == 0
    win, = (i for i, r in enumerate(results) if r.returncode == 0)
    assert not results[1 - win].stdout
    done = json.loads(results[win].stdout)
    assert done["type"] == "done" and done["threadId"] == question["threadId"]
    turns = h.history(question["threadId"])
    assert len(turns) == 2 and answers[win] in str(turns[-1]) and answers[1 - win] not in str(turns)
    history = h.messages(question["dispatch"])
    assert [m["type"] for m in history] == ["question", "reply", "done"]
    assert history[1]["inputResult"] == "accepted"
    h.confirm(done["messageId"], CODEX_THREAD_ID=owner)
    print("PASS two simultaneous replies create just one native turn, one claim and one receipt")


def limit(h):
    owner, question = park(h)
    with ThreadPoolExecutor(1) as pool, h.online("resume", owner, "LIMIT-PARENT") as parent:
        assert event(pool, parent) == owner
        output = sp.run([h.wfc, "reply", str(question["questionId"]), "MULTI-FIRST"], cwd=h.work,
                        env={**h.env, "CODEX_THREAD_ID": owner}, timeout=45, capture_output=True)
        assert output.returncode and json.loads(output.stdout)["kind"] == "question_limit"
        assert event(pool, parent) == owner
    _, reply, stop = h.messages(question["dispatch"])
    assert reply["inputResult"] == "accepted" and stop["kind"] == "question_limit"
    assert not h.command("codex", "pending", CODEX_THREAD_ID=owner)["questions"]
    h.confirm(stop["messageId"], CODEX_THREAD_ID=owner)
    print("PASS question limit survives a process restart")


def interrupted(h):
    owner, question = park(h, "DIALOG-TASK-A")
    env = {**h.env, "CODEX_THREAD_ID": owner}
    args = [h.wfc, "reply", str(question["questionId"]), "BUSY-A"]
    h.server.busy.clear()
    h.server.release.clear()
    with sp.Popen(args, cwd=h.work, env=env, stdout=sp.PIPE, stderr=sp.DEVNULL) as proc:
        try:
            assert h.server.busy.wait(20)
            denied(h, owner, *args[1:])
            proc.kill()
            proc.wait(timeout=10)
        finally:
            h.server.release.set()
            if proc.poll() is None:
                proc.kill()
    for caller in ({}, dict(CODEX_THREAD_ID=question["threadId"]),
                   dict(CODEX_THREAD_ID=owner, CODEX_HOME=str(h.root))):
        wait = sp.run([h.wfc, "wait", "--dispatch", question["dispatch"], "--timeout", "0"],
                      cwd=h.work, env={**h.env, **caller}, capture_output=True, timeout=6)
        assert wait.returncode == 3 and not json.loads(wait.stdout)["messages"], wait
    notice, = h.command("wait", "--dispatch", question["dispatch"], "--timeout", "3",
                        CODEX_THREAD_ID=owner)["messages"]
    assert notice["kind"] == "supervisor_lost" and notice["type"] == "unknown"
    denied(h, owner, *args[1:])
    assert not h.command("codex", "pending", CODEX_THREAD_ID=owner)["questions"]
    assert len([r for r in h.server.requests if "BUSY-A" in str(r["input"][-1])]) == 1
    h.confirm(notice["messageId"], CODEX_THREAD_ID=owner)
    print("PASS an interrupted answer is never parked or submitted a second time")


if __name__ == "__main__":
    for case in (dialogue, workspace, takeover, limit, interrupted, race):
        if len(sys.argv) == 2 or case.__name__ in sys.argv[2:]:
            run_loopback(case, "wfc park ")
