"""Real Windows Codex in a disposable linked worktree, with a loopback tool request."""
import json
import subprocess as sp
import sys
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from http.server import ThreadingHTTPServer
from pathlib import Path

from windows_phase2 import BusyModel, Harness, cancel_question, event, takeover


class WriteModel(BusyModel):
    def respond(self, request):
        latest = str(request["input"][-1])
        if "WRITE-PLEASE" not in latest:
            return super().respond(request)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        name = "manual.txt" if "MANUAL-WRITE-PLEASE" in latest else "review-result.txt"
        patch = f"*** Begin Patch\n*** Add File: {name}\n+WFC-WRITE-OK\n*** End Patch\n"
        item = dict(id="ctc_wfc", type="custom_tool_call", call_id="call_wfc", name="apply_patch",
                    input=patch, status="completed")
        for payload in [
            dict(type="response.created", response=dict(id="resp_wfc")),
            dict(type="response.output_item.done", item=item),
            dict(type="response.completed", response=dict(id="resp_wfc", status="completed", output=[item])),
        ]:
            self.wfile.write(f"event: {payload['type']}\ndata: {json.dumps(payload)}\n\n".encode())


def linked_workspace(h):
    repo = h.work
    h.work = h.root / "linked worktree"
    for args in (["init"], ["-c", "user.name=test", "-c", "user.email=test@example.org",
                           "commit", "--allow-empty", "-m", "initial"],
                 ["worktree", "add", "--detach", str(h.work)]):
        sp.run(["git", *args], env=h.env, cwd=repo, check=True, capture_output=True)
    config = Path(h.env["CODEX_HOME"]) / "config.toml"
    # Only this fixture selects MXC. WFC leaves the user's sandbox implementation alone.
    config.write_text(config.read_text(encoding="utf-8").replace(
        "[features]", "[features]\nprefer_mxc=true").replace('model="gpt-5.4"', 'model="gpt-6.1-sol"')
        + '\n[windows]\nsandbox="unelevated"\n',
        encoding="utf-8")
    return repo, config


def exercise(h):
    repo, config = linked_workspace(h)
    before = config.read_bytes()
    task = h.root / "check.md"
    result = h.work / "review-result.txt"
    task.write_text("WRITE-PLEASE", encoding="utf-8")
    with ThreadPoolExecutor(1) as pool, h.online("start", "UNTRUSTED-PARENT") as parent:
        aid = event(pool, parent)
        denied = sp.run([h.wfc, "codex", "delegate", "--title", "Untrusted", "--task", task,
                         "--workspace-write"], cwd=h.work, env={**h.env, "CODEX_THREAD_ID": aid},
                        capture_output=True, timeout=60)
        assert event(pool, parent) == aid
        receipt = json.loads(denied.stdout)
        assert denied.returncode and receipt["kind"] == "project_trust_required", receipt
        assert receipt["threadId"] is None and not result.exists()
        assert config.read_bytes() == before and len(h.server.requests) == 2
        h.confirm(receipt["messageId"])
    # Simulate a pre-existing user decision for the primary checkout only.
    with config.open("a", encoding="utf-8") as out:
        out.write(f"[projects.'{repo}']\ntrust_level=\"trusted\"\n")
    before = config.read_bytes()
    for write in (False, True):
        task.write_text("DIALOG-TASK-W" if write else "WRITE-PLEASE", encoding="utf-8")
        options = ["--workspace-write", "--questions"] if write else []
        with ThreadPoolExecutor(2) as pool, h.online("start", "WORKSPACE-PARENT", turns=2 if write else 1) as parent:
            aid = event(pool, parent)
            job = pool.submit(sp.run, [h.wfc, "codex", "delegate", "--title", "Write within workspace",
                              "--task", task, "--model", "gpt-6.1-sol", *options], cwd=h.work,
                              env={**h.env, "CODEX_THREAD_ID": aid}, capture_output=True, timeout=80)
            assert event(pool, parent) == aid
            if write:
                active, = [r for r in h.command("status")["dispatches"] if r["codexTask"]["controller"] == aid]
                assert active["codexTask"]["sandbox"] == "workspaceWrite"
                question, = h.messages(active["dispatch"])
                assert not result.exists()
                h.command("reply", str(question["id"]), "WRITE-PLEASE", CODEX_THREAD_ID=aid)
                assert event(pool, parent) == aid
            finished = job.result(timeout=15)
            assert finished.stdout, finished.stderr[-500:]
            receipt = json.loads(finished.stdout)
            row, = h.command("status", "--dispatch", receipt["dispatch"])["dispatches"]
            meta = row["codexTask"]
            expected = "workspaceWrite" if write else "readOnly"
            assert meta["requestedSandbox"] == meta["sandbox"] == expected
            if write:
                assert finished.returncode == 0 and row["worker"]["state"] == "exited", finished.stderr[-700:]
                assert receipt["threadId"] == active["codexTask"]["threadId"]
                assert result.read_text().strip() == "WFC-WRITE-OK"
            else:
                assert finished.returncode and receipt["kind"] == "approval_required", receipt
                assert not result.exists()
            assert not (repo / result.name).exists()
            h.confirm(receipt["messageId"])
    manual = sp.run([h.wfc, "codex", "resume", receipt["threadId"], "MANUAL-WRITE-PLEASE"],
                    cwd=h.work, env=h.env, capture_output=True, timeout=45)
    assert manual.returncode and b"approval" in manual.stderr.lower(), manual.stderr[-400:]
    assert not (h.work / "manual.txt").exists()
    takeover(h, writable=True)
    h.server.busy.clear()
    h.server.release.clear()
    cancel_question(h, writable=True)
    assert before == config.read_bytes()
    print("PASS default and manual resume read-only, write after reply in linked worktree, config untouched")
    revoked = before.replace(b'trust_level="trusted"', b'trust_level="untrusted"')
    takeover(h, writable=True, revoke=lambda: config.write_bytes(revoked))
    assert config.read_bytes() == revoked


def run_loopback(scenario, prefix):
    with tempfile.TemporaryDirectory(prefix=prefix) as tmp, ThreadingHTTPServer(
            ("127.0.0.1", 0), WriteModel) as server:
        server.busy = threading.Event()
        server.release = threading.Event()
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            scenario(Harness(Path(tmp), Path(sys.argv[1]).resolve(strict=True), server))
        finally:
            server.release.set()
            server.shutdown()


if __name__ == "__main__":
    run_loopback(exercise, "wfc-write-")
