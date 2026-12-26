"""Real OpenCode 2.x CLI and session store, with a loopback-only model fixture.

python tests/windows_opencode_native.py PATH/TO/wfc.exe PATH/TO/opencode.exe
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time


TASK_BODY = "Session identity probe · 中文任务正文"


class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        content = "LOCAL_REPLY"
        if TASK_BODY in str(request["messages"]):
            content += " GOT_TASK"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for delta, reason in [({"role": "assistant", "content": content}, None), ({}, "stop")]:
            event = {"id": "chatcmpl-local", "object": "chat.completion.chunk", "created": 123,
                     "model": "local", "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")


def verify(binary, exe, root, port):
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("OPENCODE_", "WFC_"))}
    for k in ("CONFIG", "DATA", "STATE", "CACHE"):
        env[f"XDG_{k}_HOME"] = str(root / k.lower())
    provider = {"npm": "@ai-sdk/openai-compatible", "name": "mock", "models": {"local": {"name": "local"}},
                "options": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "fixture"}}
    env.update(WFC_STATE=str(root / "state-wfc"), OPENCODE_DISABLE_MODELS_FETCH="1",
               OPENCODE_DISABLE_DEFAULT_PLUGINS="1", OPENCODE_CONFIG_CONTENT=json.dumps({
                   "permission": {"*": "deny"}, "enabled_providers": ["mock"], "provider": {"mock": provider}}))
    cfg = root / "launch.json"
    cfg.write_text(json.dumps({"hosts": {"opencode": {"command": [str(exe)]}}}), encoding="utf-8")

    def run(*args):
        return subprocess.check_output(args, cwd=root, env=env, timeout=30)

    def wfc(*args):
        return json.loads(run(binary, *args))

    sessions = {}
    try:
        task = root / "检查 任务.md"
        task.write_text(TASK_BODY, encoding="utf-8")
        for role, attach in (("Review receipts", False), ("Check session history", True)):
            row = wfc("dispatch", "--host", "opencode", "--role", role, "--cwd", root, "--task", task,
                      "--report", root / f"{role}.md", "--launch-config", cfg, "--model", "mock/local",
                      *(["--attach-task"] if attach else []))
            sessions[row["dispatch"]] = (row["hostSession"], role, attach)
            assert TASK_BODY not in str(row)
        assert len(sessions) == len({session for session, _, _ in sessions.values()}) == 2
        for dispatch, (session, role, attach) in sessions.items():
            for _ in range(100):
                row = wfc("status", "--dispatch", dispatch)["dispatches"][0]
                if row["worker"]["state"] == "exited":
                    break
                time.sleep(.1)
            assert row["worker"]["exit_code"] == 0 and row["hostSession"] == session
            assert TASK_BODY not in str(row)
            before = json.loads(run(exe, "session", "export", "--standalone", session))["messages"]
            assert ("GOT_TASK" in str(before)) == attach
            listing = json.loads(run(exe, "session", "list", "--standalone", "--format", "json"))
            assert row["host"] == "opencode" and Path(row["cwd"]).samefile(root)
            title = row["opencodeRequest"]["title"]
            assert role in title and dispatch in title
            assert any(item["id"] == session and item["title"] == title for item in listing)
            marker = "FOLLOWUP-" + dispatch
            run(exe, "run", "--standalone", "--session", session, "--model", "mock/local", marker)
        for dispatch, (session, _, attach) in sessions.items():
            data = json.loads(run(exe, "session", "export", "--standalone", session))
            history = json.dumps(data["messages"])
            assert f"(dispatch {dispatch})" in history
            assert "FOLLOWUP-" + dispatch in history and history.count("LOCAL_REPLY") >= 2
            users = [m for m in data["messages"] if m["type"] == "user"]
            assert [m["text"].count(TASK_BODY) for m in users] == [int(attach), 0]
            assert all(other not in history for other in sessions if other != dispatch)
    finally:
        for dispatch in sessions:
            assert wfc("close", dispatch)["jobActiveProcesses"] == 0


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="wfc native ") as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            verify(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(tmp), server.server_port)
        finally:
            server.shutdown()
