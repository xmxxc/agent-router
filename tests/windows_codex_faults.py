"""Exercise Codex protocol boundaries without a model, credentials, or Desktop."""
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import uuid


# Python runs these two local scripts as "app-server --stdio" and "queue ...".
SERVER = r'''
import json, os, sys, uuid
from pathlib import Path
thread = dict(id=str(uuid.uuid4()), cwd=os.getcwd())
turn = dict(id=str(uuid.uuid4()), status="completed", items=[])
mode = os.environ["TEST_MODE"]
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
        if mode == "trust_conflict":
            config["projects"][extended] = dict(trust_level="untrusted")
        if mode == "trust_link_denied":
            config["projects"][os.getcwd() + "\\"] = dict(trust_level="untrusted")
        layer = "project" if mode == "trust_project_only" else "user"
        result = dict(config=config, layers=[dict(name=dict(type=layer), config=config)])
    elif rpc["method"] == "thread/start":
        if mode.startswith("trust_"):
            Path("unexpected-thread").touch()
        result = dict(thread=thread, sandbox=dict(type="readOnly"))
        if mode == "model_mismatch":
            result["model"] = "unexpected-model"
        if mode.startswith("sandbox_"):
            result.update(cwd=os.getcwd(), approvalPolicy="on-request", sandbox=dict(
                type="workspaceWrite", networkAccess=mode == "sandbox_network",
                writableRoots=[str(Path.cwd().parent)] if mode == "sandbox_extra_root" else [],
                excludeTmpdirEnvVar=True, excludeSlashTmp=True))
    elif rpc["method"] == "thread/read":
        result = dict(thread=dict(thread, turns=[turn]))
    elif rpc["method"] == "turn/start":
        if mode == "model_mismatch" or mode.startswith("sandbox_"):
            Path("unexpected-turn").touch()
        send(id=rpc["id"], result=dict(turn=turn))
        if mode == "missing_answer":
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
with (Path(os.environ["WFC_STATE"]).parent / "queue.jsonl").open("a", encoding="utf-8") as out:
    print(sys.argv[4], file=out)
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


def run(root):
    sp.run(["git", "init", "-q"], cwd=root, check=True)
    wfc = Path(sys.argv[1]).resolve(strict=True)
    tid = str(uuid.uuid4())
    home = root / "home"
    (home / "sessions").mkdir(parents=True)
    (home / "sessions" / f"rollout-test-{tid}.jsonl").write_text(
        json.dumps(dict(type="session_meta", payload=dict(id=tid))) + "\n", encoding="utf-8")
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("CODEX_", "WFC_", "OPENAI_"))}
    env.update(CODEX_HOME=str(home), CODEX_THREAD_ID=tid, CODEX_APP_RUNTIME_CLI_PATH=sys.executable,
               WFC_STATE=str(root / "state"), PYTHONUTF8="1")
    for name, text in [("app-server", SERVER), ("queue", QUEUE), ("task.md", "test")]:
        (root / name).write_text(text, encoding="utf-8")
    for invalid in (["--model"], ["--effort", "--questions"], ["--model", " "],
                    ["--effort", "low", "--effort", "high"], ["--model", "a", "--model", "b"],
                    ["--questions", "--questions"], ["--max-questions", "0"],
                    ["--max-questions", "9"], ["--questions", "--max-questions", "2"],
                    ["--workspace-write", "--workspace-write"]):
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


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory))
