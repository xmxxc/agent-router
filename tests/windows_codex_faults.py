"""Exercise Codex protocol boundaries without a model, credentials, or Desktop."""
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time
import uuid

from fixtures import codex_direct, windows_unix


# Python runs these two local scripts as "app-server --stdio" and "queue ...".
SERVER = r'''
import json, os, sys, uuid
from pathlib import Path
thread = dict(id=str(uuid.uuid4()), cwd=os.getcwd())
turn = dict(id=str(uuid.uuid4()), status="completed", items=[])
mode = os.environ["TEST_MODE"]
resumed = False
if mode.startswith("resume_") and Path("asked.json").exists():
    thread, turn = json.loads(Path("asked.json").read_text())
def send(**msg):
    print(json.dumps(msg), flush=True)
for line in sys.stdin:
    rpc = json.loads(line)
    if "method" not in rpc:
        Path("unexpected-reply").touch()
        continue
    if "id" not in rpc:
        continue
    result = {}
    if rpc["method"] == "config/read":
        project = str(Path.cwd().parent) if mode.startswith("trust_link_") else os.getcwd()
        if mode == "trust_slash_key":
            project = Path(project).as_posix()
        extended = "\\\\?\\" + project[0].swapcase() + project[1:]
        if mode == "sandbox_extra_root":
            project = extended
        config = dict(projects={project: dict(trust_level="trusted")})
        if mode == "resume_untrusted" and resumed:
            config["projects"][project]["trust_level"] = "untrusted"
        if mode == "trust_conflict":
            config["projects"][extended] = dict(trust_level="untrusted")
        if mode == "trust_link_denied":
            config["projects"][os.getcwd() + "\\"] = dict(trust_level="untrusted")
        layer = "project" if mode == "trust_project_only" else "user"
        result = dict(config=config, layers=[dict(name=dict(type=layer), config=config)])
    elif rpc["method"] in ("thread/start", "thread/resume"):
        if mode.startswith("trust_"):
            Path("unexpected-thread").touch()
        result = dict(thread=thread, sandbox=dict(type="readOnly"), model="fixture")
        if mode == "model_mismatch":
            result["model"] = "unexpected-model"
        if mode.startswith("sandbox_") or mode in ("resume_workspace", "resume_untrusted"):
            result.update(cwd=os.getcwd(), approvalPolicy="on-request", sandbox=dict(
                type="workspaceWrite", networkAccess=mode == "sandbox_network",
                writableRoots=[str(Path.cwd().parent)] if mode == "sandbox_extra_root" else [],
                excludeTmpdirEnvVar=True, excludeSlashTmp=True))
        if rpc["method"] == "thread/resume":
            resumed = True
            turns = [turn]
            if mode == "resume_changed":
                turns.append(dict(turn, id=str(uuid.uuid4())))
            if mode == "resume_workspace":
                Path("draft.txt").write_text("edit during resume")
            result["thread"] = dict(thread, turns=turns)
    elif rpc["method"] == "thread/read":
        result = dict(thread=dict(thread, turns=[turn]))
    elif rpc["method"] == "turn/start":
        if mode == "model_mismatch" or mode.startswith("sandbox_"):
            Path("unexpected-turn").touch()
        send(id=rpc["id"], result=dict(turn=turn))
        if mode in ("unconfirmed_question", "unsent_question", "delayed_question") or mode.startswith("resume_"):
            if mode.startswith("resume_"):
                if Path("asked.json").exists():
                    Path("unexpected-turn").touch()
                Path("asked.json").write_text(json.dumps([thread, turn]))
            turn["items"] = [dict(type="agentMessage", phase="final_answer", text='{"wfcQuestion":"Proceed?"}')]
            send(method="turn/completed",params=dict(threadId=thread["id"], turn=turn))
        elif mode == "unsent_done":
            turn["items"] = [dict(type="agentMessage", phase="final_answer", text="Complete")]
            send(method="turn/completed",params=dict(threadId=thread["id"], turn=turn))
        elif mode == "missing_answer":
            turn["items"] = [dict(type="agentMessage", phase="commentary", text="working")]
            send(method="turn/completed",params=dict(threadId=thread["id"], turn=turn))
        elif mode == "turn_unknown":
            sys.exit(0)
        else:
            method = "item/commandExecution/requestApproval" if mode == "approval_required" else "item/tool/requestUserInput"
            send(id=71, method=method, params=dict(threadId=thread["id"],turnId=turn["id"]))
        continue
    send(id=rpc["id"], result=result)
'''
QUEUE = r'''
from pathlib import Path
import os, sys
assert sys.argv[1:3] == ["--thread", os.environ["CODEX_THREAD_ID"]]
if os.environ.get("TEST_MODE") == "unconfirmed_question":
    import time
    Path("submitting").touch()
    time.sleep(30)
with (Path(os.environ["WFC_STATE"]).parent / "queue.jsonl").open("a", encoding="utf-8") as out:
    print(sys.argv[4], file=out)
if os.environ.get("TEST_MODE") == "delayed_question":
    import time
    Path("submitted").touch()
    deadline = time.monotonic() + 12
    while not Path("release-queue").exists():
        assert time.monotonic() < deadline
        time.sleep(.025)
'''


def checkout(root, mode):
    if mode in ("trust_empty_git", "trust_head_only"):
        work = root / mode
        (work / ".git").mkdir(parents=True)
        if mode == "trust_head_only":
            (work / ".git" / "HEAD").write_text("ref: refs/heads/test\n", encoding="utf-8")
    elif mode.startswith("trust_link_"):
        work = root / mode
        work.mkdir()
        admin = root / ".git" / "worktrees" / mode
        admin.mkdir(parents=True)
        (work / ".git").write_text(f"gitdir: {admin}\n", encoding="utf-8")
        registered = root if mode == "trust_link_misdirected" else work
        (admin / "gitdir").write_text(f"{registered / '.git'}\n", encoding="utf-8")
        (admin / "commondir").write_text("../..\n", encoding="utf-8")
        if mode != "trust_link_no_head":
            (admin / "HEAD").write_text("ref: refs/heads/test\n", encoding="utf-8")
    else:
        return root
    for name in ("app-server", "queue", "task.md"):
        (work / name).write_bytes((root / name).read_bytes())
    return work


def changed_during_resume(root, wfc, env, mode, kind):
    work = root / mode
    work.mkdir()
    sp.run(["git", "init", "-q"], cwd=work, env=env, check=True)
    for name in ("app-server", "queue", "task.md"):
        (work / name).write_bytes((root / name).read_bytes())
    env = {**env, "TEST_MODE": mode}
    flags = ["--workspace-write"] if mode in ("resume_workspace", "resume_untrusted") else []
    asked = json.loads(sp.check_output([wfc, "codex", "delegate", "--title", "check resume",
                                       "--task", "task.md", "--park-questions", *flags],
                                      env=env, cwd=work, timeout=10))
    denied = sp.run([wfc, "reply", str(asked["questionId"]), "stale"], cwd=work, env=env,
                    capture_output=True, timeout=10)
    if mode == "resume_workspace":
        assert (work / "draft.txt").read_text() == "edit during resume"
    assert not (work / "unexpected-turn").exists(), f"turn started after {mode}"
    assert denied.returncode and json.loads(denied.stdout)["kind"] == kind, denied
    row, = json.loads(sp.check_output([wfc, "status", "--dispatch", asked["dispatch"]],
                                      env=env, cwd=work, timeout=5))["dispatches"]
    question, reply, stop = row["messages"]
    assert question["withdrawn"] and reply["inputResult"] == "not-submitted" and stop["kind"] == kind
    print("PASS", mode, "during thread/resume blocks a stale turn")


def parked_delivery(root, wfc, env, rollout):
    def cli(*args, **changes):
        return json.loads(sp.check_output([wfc, *args], env={**env, **changes}, cwd=root, timeout=6))

    def empty_wait(*filters, **changes):
        caller = {k: v for k, v in {**env, **changes}.items() if v is not None}
        wait = sp.run([wfc, "wait", "--timeout", "0", *filters], env=caller,
                      cwd=root, capture_output=True, timeout=6)
        assert wait.returncode == 3 and json.loads(wait.stdout) == {"messages": [], "timedOut": True}, wait

    def unsent(mode="unsent_question", parked=True):
        # A busy controller keeps the queue idle until the supervisor is killed.
        title = "offline-" + str(uuid.uuid4())
        flags = ["--park-questions"] if parked else []
        with sp.Popen([wfc, "codex", "delegate", "--title", title, "--task", "task.md", *flags],
                      env={**env, "TEST_MODE": mode},
                      cwd=root, stdout=sp.PIPE, stderr=sp.PIPE) as proc:
            try:
                deadline = time.monotonic() + 10
                while True:
                    if mode == "unsent_question":
                        pending = [q for q in cli("codex", "pending")["questions"] if q["title"] == title]
                    else:
                        pending = [r["last"] for r in cli("status")["dispatches"]
                                   if (r.get("codexTask") or {}).get("title") == title
                                   and r["worker"]["state"] == "exited" and r.get("last")]
                    if pending:
                        notice, = pending
                        assert notice["state"] == "unsent", notice
                        return notice
                    assert proc.poll() is None and time.monotonic() < deadline
                    time.sleep(.025)
            finally:
                proc.kill()
                proc.wait(timeout=5)

    def relay(home, *options):
        with codex_direct.session(socket, home, env["CODEX_THREAD_ID"], "idle") as peer:
            sp.run([wfc, "relay", "--codex", "--codex-socket", socket, "--for", "1", *options],
                   cwd=root, env={**env, "CODEX_HOME": str(home)}, check=True, timeout=6)
            return peer.submitted

    home = Path(env["CODEX_HOME"])
    other = root / "copied-home"
    (other / "sessions").mkdir(parents=True)
    (other / "sessions" / rollout.name).write_bytes(rollout.read_bytes())
    socket = root / "private" / "peer.sock"
    windows_unix.private_directory(socket.parent)
    original = rollout.read_bytes()
    with rollout.open("a", encoding="utf-8") as out:
        print(json.dumps(dict(type="event_msg", payload=dict(type="task_started"))), file=out)
    try:
        first = unsent()
        for caller in (dict(CODEX_THREAD_ID=str(uuid.uuid4())), dict(CODEX_HOME=str(other)),
                       dict(CODEX_THREAD_ID=None), dict(CODEX_HOME=str(root / "absent"))):
            empty_wait("--scope", first["scope"], **caller)
            empty_wait("--dispatch", first["dispatch"], **caller)
            empty_wait(**caller)
        # A foreign question must not hide an ordinary message in the same poll.
        plain = cli("dispatch", "--scope", first["scope"], "--cwd", root, "--role", "test",
                    "--task", "task.md", "--report", "task.md", "--", sys.executable, "-c", "pass")
        done = cli("done", "--attempt", plain["attempt"], "--report", "task.md",
                   WFC_DISPATCH=plain["dispatch"])
        received, = cli("wait", "--timeout", "0", CODEX_HOME=str(other))["messages"]
        assert received["messageId"] == done["messageId"]
        cli("ack", done["messageId"], CODEX_HOME=str(other))
        assert not cli("codex", "pending", CODEX_HOME=str(other))["questions"]
        assert not relay(other, "--scope", first["scope"]), "copied home received scoped question"
        assert not relay(other), "copied home received global question"
        assert cli("codex", "pending")["questions"] == [first]
        sent, = relay(home)
        assert sent[-1] == [first["messageId"]]
        cli("codex", "cancel", first["dispatch"])
        assert not cli("codex", "pending")["questions"]
        print("PASS wait and relay preserve the original wake while unrelated messages remain claimable")

        question = unsent()
        cancel = ["codex", "cancel", question["dispatch"]]
        scratch = Path(env["WFC_STATE"]) / "messages.pending"
        scratch.mkdir()  # Fail the atomic inbox replacement once.
        try:
            failed = sp.run([wfc, *cancel], cwd=root, env=env, capture_output=True, timeout=6)
            assert failed.returncode and b"messages.pending" in failed.stderr, failed
        finally:
            scratch.rmdir()
        row, = cli("status", "--dispatch", question["dispatch"])["dispatches"]
        assert row["status"] == row["state"] == "unknown" and row["codexTask"]["cancelRequested"], row
        assert not relay(home), "cancelled question was sent after a failed withdrawal"
        empty_wait("--dispatch", question["dispatch"])
        assert not cli("codex", "pending")["questions"]
        for _ in range(2):
            assert cli(*cancel)["cancelRequested"]
        row, = cli("status", "--dispatch", question["dispatch"])["dispatches"]
        notice, = row["messages"]
        assert row["status"] == "cancelled" and notice["withdrawn"] and not notice["delivered"]
        print("PASS cancellation survives a failed ledger write, prevents a late wake and is retryable")

        damaged = unsent()
        healthy = unsent()
        record = Path(env["WFC_STATE"]) / "dispatches" / (damaged["dispatch"] + ".json")
        saved = record.read_bytes()
        try:
            for broken in (json.dumps(dict(json.loads(saved), role=None)).encode(), b"{"):
                record.write_bytes(broken)
                assert cli("codex", "pending")["questions"] == [healthy]
                assert not cli("codex", "pending", CODEX_HOME=str(other))["questions"]
            cli("codex", "cancel", healthy["dispatch"])
            empty_wait()
            record.unlink()
            assert not cli("codex", "pending")["questions"]
            empty_wait()
            assert not relay(home), "orphaned parked question was sent without a dispatch"
        finally:
            record.write_bytes(saved)
        ledger = Path(env["WFC_STATE"]) / "messages.json"
        saved = ledger.read_bytes()
        try:
            ledger.write_bytes(b"[")
            failed = sp.run([wfc, "codex", "pending"], cwd=root, env=env, capture_output=True, timeout=6)
            assert failed.returncode and not failed.stdout and b"read controller messages" in failed.stderr, failed
        finally:
            ledger.write_bytes(saved)
        assert cli("codex", "pending")["questions"] == [damaged]
        received, = cli("wait", "--timeout", "0")["messages"]
        assert received["messageId"] == damaged["messageId"]
        cli("codex", "cancel", damaged["dispatch"])
        assert not cli("codex", "pending")["questions"]
        print("PASS pending skips only unverifiable assignments and fails on a damaged message ledger")

        done = unsent("unsent_done")
        empty_wait("--scope", done["scope"], CODEX_THREAD_ID=str(uuid.uuid4()))
        empty_wait(CODEX_THREAD_ID=None)
        unbound = unsent("unsent_done", parked=False)
        notice, = cli("wait", "--timeout", "0", CODEX_HOME=str(other))["messages"]
        assert notice["type"] == "done" and notice["messageId"] == unbound["messageId"]
        cli("ack", notice["messageId"], CODEX_HOME=str(other))
        notice, = cli("wait", "--timeout", "0")["messages"]
        assert notice["type"] == "done" and notice["messageId"] == done["messageId"]
        cli("ack", notice["messageId"])
        print("PASS only opt-in terminal receipts require the original thread and home")
    finally:
        rollout.write_bytes(original)


def cancel_during_queue(root, wfc, env):
    with sp.Popen([wfc, "codex", "delegate", "--title", "queue race", "--task", "task.md",
                   "--park-questions"], cwd=root, env={**env, "TEST_MODE": "delayed_question"},
                  stdout=sp.PIPE, stderr=sp.PIPE) as proc:
        try:
            deadline = time.monotonic() + 10
            while not (root / "submitted").exists():
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(.025)
            question, = json.loads(sp.check_output([wfc, "codex", "pending"], cwd=root, env=env,
                                                   timeout=5))["questions"]
            assert question["state"] == "unknown" and not question["delivered"]
            sp.check_output([wfc, "codex", "cancel", question["dispatch"]], cwd=root, env=env, timeout=5)
        finally:
            (root / "release-queue").touch()
        out, err = proc.communicate(timeout=10)
        assert proc.returncode and not out, (out, err)
    row, = json.loads(sp.check_output([wfc, "status", "--dispatch", question["dispatch"]],
                                      cwd=root, env=env, timeout=5))["dispatches"]
    notice, = row["messages"]
    assert row["status"] == "cancelled" and notice["withdrawn"] and notice["delivered"]
    assert notice["state"] == "received" and notice["messageId"] == question["messageId"]
    queued = (root / "queue.jsonl").read_text(encoding="utf-8").splitlines()
    assert sum(notice["messageId"] in line for line in queued) == 1
    refused = sp.run([wfc, "reply", str(question["questionId"]), "late"], cwd=root,
                     env=env, capture_output=True, timeout=5)
    assert refused.returncode and not refused.stdout, refused
    print("PASS late queue success records delivery without reviving a cancelled question")


def run(root):
    wfc = Path(sys.argv[1]).resolve(strict=True)
    tid = str(uuid.uuid4())
    home = root / "home"
    (home / "sessions").mkdir(parents=True)
    rollout = home / "sessions" / f"rollout-test-{tid}.jsonl"
    rollout.write_text(
        json.dumps(dict(type="session_meta", payload=dict(id=tid))) + "\n", encoding="utf-8")
    env = {k: v for k, v in os.environ.items()
           if not k.upper().startswith(("CODEX_", "WFC_", "OPENAI_", "OPENCODE_", "GIT_"))}
    env.update(CODEX_HOME=str(home), CODEX_THREAD_ID=tid, CODEX_APP_RUNTIME_CLI_PATH=sys.executable,
               WFC_STATE=str(root / "state"), PYTHONUTF8="1",
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file")
    sp.run(["git", "init", "-q"], cwd=root, env=env, check=True)
    for name, text in [("app-server", SERVER), ("queue", QUEUE), ("task.md", "test")]:
        (root / name).write_text(text, encoding="utf-8")
    for invalid in (["--model"], ["--effort", "--questions"], ["--model", " "],
                    ["--effort", "low", "--effort", "high"], ["--model", "a", "--model", "b"],
                    ["--questions", "--questions"], ["--max-questions", "0"],
                    ["--max-questions", "9"], ["--questions", "--max-questions", "2"],
                    ["--workspace-write", "--workspace-write"], ["--park-questions", "--park-questions"]):
        rejected = sp.run([wfc, "codex", "delegate", "--title", "reject", "--task", "task.md", *invalid],
                          cwd=root, env=env, capture_output=True, timeout=5)
        assert rejected.returncode and invalid[0].encode() in rejected.stderr, rejected.stderr
    assert not json.loads(sp.check_output([wfc, "status"], cwd=root, env=env))["dispatches"]
    for i, mode in enumerate(["approval_required", "interaction_required", "missing_answer", "turn_unknown",
                              "model_mismatch", "sandbox_network", "sandbox_extra_root", "trust_project_only",
                              "trust_empty_git", "trust_head_only", "trust_slash_key", "trust_conflict", "trust_link_no_head",
                              "trust_link_misdirected", "trust_link_denied"], 1):
        work = checkout(root, mode)
        options = ["--model", "requested-model"] if mode == "model_mismatch" else []
        if mode.startswith(("sandbox_", "trust_")):
            options = ["--workspace-write"]
        result = sp.run([wfc, "codex", "delegate", "--title", mode, "--task", "task.md", *options],
                        cwd=work, env={**env, "TEST_MODE": mode}, capture_output=True, timeout=15)
        assert result.returncode != 0 and result.stdout, result.stderr
        receipt = json.loads(result.stdout)
        row, = json.loads(sp.check_output([wfc, "status", "--dispatch", receipt["dispatch"]],
                                          cwd=root, env=env, timeout=5))["dispatches"]
        notice, = row["messages"]
        assert not (work / "unexpected-turn").exists() and not (work / "unexpected-thread").exists(), mode
        if mode == "model_mismatch":
            assert row["codexTask"]["model"] == "unexpected-model" and receipt["turnId"] is None
        assert notice["type"] == row["status"] == ("unknown" if mode == "turn_unknown" else "blocked"), row
        kind = "sandbox_mismatch" if mode.startswith("sandbox_") else mode
        if mode.startswith("trust_"):
            kind = "project_trust_required"
            assert receipt["threadId"] is None, mode
        assert notice["kind"] == receipt["kind"] == kind and notice["state"] == "received"
        assert notice["runtimeEvidence"]["turnId"] == receipt["turnId"]
        queued = (root / "queue.jsonl").read_text(encoding="utf-8").splitlines()
        assert len(queued) == i and notice["messageId"] in queued[-1] and kind in queued[-1]
        assert not (work / "unexpected-reply").exists() and not Path(row["report"]).exists()
        Path(row["report"]).write_text("late report", encoding="utf-8")
        late = sp.run([wfc, "done", "--attempt", row["attempt"], "--report", row["report"]],
                      cwd=root, env={**env, "WFC_DISPATCH": row["dispatch"]}, capture_output=True, timeout=5)
        assert late.returncode and b"only the native Codex supervisor" in late.stderr
        print("PASS", mode)
    help_text = sp.check_output([wfc, "codex", "pending", "--help"], cwd=root, env=env)
    assert b"wfc codex pending" in help_text and b"--park-questions" in help_text
    changed_during_resume(root, wfc, env, "resume_changed", "conversation_changed")
    changed_during_resume(root, wfc, env, "resume_workspace", "workspace_changed")
    changed_during_resume(root, wfc, env, "resume_untrusted", "project_trust_required")
    cancel_during_queue(root, wfc, env)
    parked_delivery(root, wfc, env, rollout)
    env["TEST_MODE"] = "unconfirmed_question"
    with sp.Popen([wfc, "codex", "delegate", "--title", "offline", "--task", "task.md",
                   "--park-questions"], cwd=root, env=env, stdout=sp.PIPE, stderr=sp.PIPE) as proc:
        try:
            deadline = time.monotonic() + 12
            while not (root / "submitting").exists():
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(.025)
        finally:
            proc.kill()
            proc.wait(timeout=5)

    def pending():
        return json.loads(sp.check_output([wfc, "codex", "pending"], cwd=root, env=env))["questions"]

    question, = pending()
    assert question["state"] == "unknown" and not question["delivered"]
    ledger = Path(env["WFC_STATE"]) / "messages.json"
    entry, = (m for m in json.loads(ledger.read_bytes()) if m["id"] == question["questionId"])
    resolve = [wfc, "resolve", question["messageId"], "--actor", "fixture", "--reason", "queue interrupted",
               "--evidence", "mock stopped before enqueue", "--body-hash", entry["body_hash"],
               "--outcome", "unsent", "--claim-version", str(entry["statusVersion"])]
    for caller in (dict(CODEX_THREAD_ID=str(uuid.uuid4())), dict(CODEX_HOME=str(root / "copied-home"))):
        rejected = sp.run(resolve, cwd=root, env={**env, **caller}, capture_output=True, timeout=5)
        assert rejected.returncode and not rejected.stdout and pending() == [question], rejected
    refused = sp.run([wfc, "reply", str(question["questionId"]), "X"], cwd=root, env=env,
                     capture_output=True, timeout=5)
    assert refused.returncode and b"delivery" in refused.stderr and not refused.stdout
    assert pending() == [question]
    assert json.loads(sp.check_output(resolve, cwd=root, env=env, timeout=5))["state"] == "unsent"
    sp.check_output([wfc, "codex", "cancel", question["dispatch"]], cwd=root, env=env, timeout=5)
    assert not pending()
    print("PASS interrupted question delivery cannot start a new turn or consume the question")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory))
