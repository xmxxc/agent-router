"""Windows integration test. Real Codex, isolated home and loopback Responses model."""
import http.server
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import threading
import uuid
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager


class Model(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        self.respond(request)

    def respond(self, request, answer="READY"):
        if "WFC-FAIL-FIXTURE" in str(request["input"]):
            self.send_error(400, "Synthetic turn failure")
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        key = uuid.uuid4().hex
        msg = dict(id="msg_" + key, type="message", role="assistant",
                   content=[dict(type="output_text", text=answer)], phase="final_answer")
        for event in [
            dict(type="response.created", response=dict(id="resp_" + key)),
            dict(type="response.output_item.done", item=msg),
            dict(type="response.completed", response=dict(id="resp_" + key,
                                                          status="completed", output=[msg])),
        ]:
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode())


def exercise(root, server):
    wfc = Path(sys.argv[1]).resolve(strict=True)
    exe = Path(os.environ["CODEX_APP_RUNTIME_CLI_PATH"]).resolve(strict=True)
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("CODEX_", "OPENAI_", "WFC_", "GIT_"))}
    home, repo, tree = root / "home", root / "repo", root / "linked tree"
    home.mkdir()
    repo.mkdir()
    env.update(CODEX_HOME=str(home), CODEX_APP_RUNTIME_CLI_PATH=str(exe), WFC_STATE=str(root / "state"),
               PATH=str(exe.parent) + os.pathsep + env["PATH"],
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file")
    for args in [["init"], ["-c", "user.name=test", "-c", "user.email=test@example.org",
                           "commit", "--allow-empty", "-m", "initial"],
                 ["worktree", "add", "--detach", str(tree)]]:
        sp.run(["git", *args], env=env, cwd=repo, check=True, capture_output=True)
    unrelated = root / "unrelated"
    unrelated.mkdir()
    for folder in [tree, unrelated]:
        (folder / ".codex").mkdir()
        (folder / ".codex/config.toml").write_text('model="gpt-5.4-mini"\n', encoding="utf-8")
    config = home / "config.toml"
    config.write_text(f"""model_provider="localtest"
model="gpt-5.4"
[model_providers.localtest]
name="localtest"
base_url="http://127.0.0.1:{server.server_port}/v1"
wire_api="responses"
[features]
daemon_auto_start=false
plugins=false
remote_plugin=false
[projects.'{repo}']
trust_level="trusted"
""", encoding="utf-8")
    before = config.read_bytes()

    # Asking for usage must work without a configured executable or a model.
    for action in ("start", "resume", "history", "delegate", "cancel"):
        for flag in ("--help", "-h"):
            help_result = sp.run([wfc, "codex", action, flag], cwd=tree,
                                 env={**env, "CODEX_APP_RUNTIME_CLI_PATH": ""},
                                 capture_output=True, timeout=5)
            assert help_result.returncode == 0, help_result.stderr
            assert f"wfc codex {action}".encode() in help_result.stdout
    assert not server.requests and not (home / "sessions").exists()

    def run(*args, cwd=tree, rejected=None):
        count = len(server.requests)
        result = sp.run([wfc, "codex", *args], cwd=cwd, env=env, capture_output=True, timeout=45)
        if rejected:
            assert result.returncode != 0 and rejected in result.stderr, result.stderr
            assert not result.stdout and len(server.requests) == count
            return
        assert result.returncode == 0, result.stderr
        return [json.loads(line) for line in result.stdout.splitlines()]

    def relay(thread):
        def command(*args, **changes):
            return json.loads(sp.check_output([wfc, *args], cwd=tree, env={**env, **changes}, timeout=30))

        report = tree / "report.md"
        report.write_text("WAKE-A", encoding="utf-8")
        row = command("dispatch", "--scope", "managed-test", "--cwd", tree, "--role", "test",
                      "--task", report, "--report", report, "--", sys.executable, "-c", "pass")
        command("done", "--attempt", row["attempt"], "--report", report, WFC_DISPATCH=row["dispatch"])
        status = command("status", "--dispatch", row["dispatch"])["dispatches"][0]
        message, = status["messages"]
        assert message["state"] == "unsent"
        sp.run([wfc, "relay", "--codex-thread", thread, "--queue", "--scope", "managed-test", "--for", "8"],
               env=env, cwd=tree, check=True, timeout=25)
        return message["messageId"]

    @contextmanager
    def online(prompt):
        with sp.Popen([wfc, "codex", "start", prompt, "--wait-next"], cwd=tree,
                      env=env, stdout=sp.PIPE) as proc:
            try:
                yield proc
            finally:
                if proc.poll() is None:
                    proc.kill()

    with ThreadPoolExecutor(1) as pool, online("READY-A") as a, online("READY-B") as control:
        def event(proc):
            line = pool.submit(proc.stdout.readline).result(timeout=40)
            assert line, proc.poll()
            return json.loads(line)

        first = event(a)
        aid = first["threadId"]
        b = event(control)["threadId"]
        assert b != aid
        run("resume", aid, "concurrent writer", rejected=b"cannot acquire Codex thread")
        if "--relay" in sys.argv:
            marker = relay(aid)
        else:
            marker = "WAKE-A"
            sp.run([exe, "queue", "--thread", aid, "--message", marker, "--resume"],
                   env=env, cwd=tree, capture_output=True, check=True, timeout=15)
        second = event(a)
        assert second["threadId"] == aid and first["turnId"] != second["turnId"]
        assert a.wait(timeout=10) == 0 and control.poll() is None
    run("resume", aid, "wrong tree", cwd=repo, rejected=b"belongs to a different directory")
    run("history", aid, cwd=repo, rejected=b"belongs to a different directory")
    assert run("resume", aid, "FOLLOW-UP")[0]["threadId"] == aid
    assert marker in str(server.requests[-1]["input"])
    for thread, markers, excluded in [(aid, ["READY-A", marker, "FOLLOW-UP"], "READY-B"),
                                      (b, ["READY-B"], marker)]:
        history = run("history", thread)[0]
        assert history["id"] == thread and len(history["turns"]) == len(markers)
        for turn, expected in zip(history["turns"], markers):
            assert expected in str(turn["items"]) and excluded not in str(turn["items"])
            assert any(item["type"] == "agentMessage" and item["text"] == "READY" for item in turn["items"])
    assert [r["model"] for r in server.requests] == ["gpt-5.4-mini"] * 4
    assert "READY-A" in str(server.requests[-1]["input"]) and "READY-B" not in str(server.requests[-1]["input"])
    title = "WFC · 检查只读任务"
    named, = run("start", "UNRELATED", "--title", title, cwd=unrelated)
    saved, = run("history", named["threadId"], cwd=unrelated)
    assert saved["name"] == title and "UNRELATED" in str(saved["turns"])
    run("start", "--wait-next", rejected=b"wfc codex start")
    run("start", "--version", rejected=b"unexpected Codex option")
    run("start", "--help", "--title", title, rejected=b"unexpected Codex option")
    run("start", "bad title", "--title", "  ", rejected=b"invalid Codex title")
    assert server.requests[-1]["model"] == "gpt-5.4"
    failed = sp.run([wfc, "codex", "start", "WFC-FAIL-FIXTURE"], cwd=tree, env=env,
                    timeout=45, capture_output=True)
    assert failed.returncode != 0 and b"turn ended with status" in failed.stderr, failed.stderr
    receipt = json.loads(failed.stdout)
    assert receipt["status"] == "failed"
    saved, = run("history", receipt["threadId"])[0]["turns"]
    assert "WFC-FAIL-FIXTURE" in str(saved["items"])
    assert config.read_bytes() == before
    print("PASS managed Codex A/B, queue wake, resume, history, cwd isolation, unchanged trust")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(Path(tmp), server)
        finally:
            server.shutdown()
