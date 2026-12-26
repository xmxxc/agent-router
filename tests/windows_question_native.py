"""Windows #104. Real OpenCode, isolated session store and loopback-only model.

python tests/windows_question_native.py PATH/TO/wfc.exe PATH/TO/opencode.exe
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


TASK_BODY = "Ask the controller to choose A or B. Execute their choice."


class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        messages = request["messages"]
        users = [m for m in messages if m["role"] == "user"]
        read_task = TASK_BODY in str(messages[-1])
        if request.get("tools") and (messages[-1]["role"] == "user" or read_task):
            answer = "[router] Answer to question" in str(users[-1]) and ": B" in str(users[-1])
            action = "finish" if answer else ("ask" if read_task else "read")
            args = json.dumps({"command": f"python callback.py {action}", "description": action})
            delta = {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_" + action,
                     "type": "function", "function": {"name": "shell", "arguments": args}}]}
            reason = "tool_calls"
        else:
            delta, reason = {"role": "assistant", "content": "TURN_ENDED"}, "stop"
        for data, finish in [(delta, None), ({}, reason)]:
            event = {"id": "chatcmpl-local", "object": "chat.completion.chunk", "created": 123,
                     "model": "local", "choices": [{"index": 0, "delta": data, "finish_reason": finish}]}
            self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")


CALLBACK = """
from pathlib import Path
import os, subprocess, sys
def callback(*args):
    subprocess.run([os.environ["WFC_BIN"], *args, "--attempt", os.environ["WFC_ATTEMPT"]], check=True)
if sys.argv[1] == "read":
    print(Path("task.md").read_text(encoding="utf-8"))
elif sys.argv[1] == "ask":
    callback("ask", "Use A or B?", "--options", "A,B")
    callback("ask", "Use A or B?", "--options", "A,B")
else:
    Path(os.environ["WFC_REPORT"]).write_text("executed B", encoding="utf-8")
    callback("done", "--report", os.environ["WFC_REPORT"])
"""


def verify(binary, exe, root, on_question=None, base_env=None, *, attach_task=False):
    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            return exercise(binary, exe, root, server.server_port, on_question, base_env, attach_task)
        finally:
            server.shutdown()


def exercise(binary, exe, root, port, on_question, base_env, attach_task):
    env = {k: v for k, v in (base_env or os.environ).items()
           if not k.upper().startswith(("OPENCODE_", "WFC_"))}
    for k in ("CONFIG", "DATA", "STATE", "CACHE"):
        env[f"XDG_{k}_HOME"] = str(root / k.lower())
    provider = {"npm": "@ai-sdk/openai-compatible", "name": "mock", "models": {"local": {"name": "local"}},
                "options": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "fixture"}}
    scope = (base_env or {}).get("WFC_SCOPE", "question")
    shell = {"*": "deny", "python callback.py ask": "allow", "python callback.py finish": "allow"}
    if not attach_task:
        shell["python callback.py read"] = "allow"
    env.update(WFC_STATE=(base_env or {}).get("WFC_STATE", str(root / "wfc")), OPENCODE_DISABLE_MODELS_FETCH="1",
               OPENCODE_DISABLE_DEFAULT_PLUGINS="1", OPENCODE_CONFIG_CONTENT=json.dumps({
                   "permission": {"*": "deny", "shell": shell},
                   "enabled_providers": ["mock"], "provider": {"mock": provider}}))
    cfg = root / "launch.json"
    cfg.write_text(json.dumps({"hosts": {"opencode": {"command": [str(exe)]}}}), encoding="utf-8")
    (root / "callback.py").write_text(CALLBACK, encoding="utf-8")
    task, report = root / "task.md", root / "report.md"
    task.write_text(TASK_BODY, encoding="utf-8")

    def run(*args):
        return json.loads(subprocess.check_output(args, cwd=root, env=env, timeout=40))

    row = run(binary, "dispatch", "--host", "opencode", "--cwd", root, "--task", task, "--scope", scope,
              "--report", report, "--launch-config", cfg, "--model", "mock/local",
              *(["--attach-task"] if attach_task else []))
    dispatch, session = row["dispatch"], row["hostSession"]

    def status():
        return run(binary, "status", "--dispatch", dispatch)["dispatches"][0]

    def history():
        return run(exe, "session", "export", "--standalone", session)["messages"]

    try:
        for _ in range(120):
            state = status()
            if state["messages"] or state["worker"]["state"] == "exited":
                break
            time.sleep(.1)
        question, = state["messages"]
        assert question["type"] == "question" and question["options"] == ["A", "B"], question
        assert all(question[k] == row[k] for k in ("dispatch", "round", "attempt", "scope"))
        mid = question["id"]
        if on_question:
            on_question(root, env, mid, dispatch)
        else:
            received, = run(binary, "wait", "--dispatch", dispatch, "--timeout", "0")["messages"]
            assert received["id"] == mid
        assert not report.exists()
        deadline = time.monotonic() + 20
        while "TURN_ENDED" not in str(before := history()) and time.monotonic() < deadline:
            time.sleep(.2)
        first, = [m for m in before if m["type"] == "user"]
        assert "WFC_BIN ask" in str(first) and "TURN_ENDED" in str(before)
        assert status()["status"] == "waiting-human"
        assert run(binary, "reply", str(mid), "B")["replied"] == mid
        for _ in range(120):
            state = status()
            if state["worker"]["state"] == "exited":
                break
            time.sleep(.1)
        assert state["worker"]["exit_code"] == 0 and state["hostSession"] == session
        question, reply, done = state["messages"]
        assert question["state"] == "processed" and reply["inputResult"] == "accepted"
        assert done["type"] == "done" and report.read_text() == "executed B"
        users = [m for m in history() if m["type"] == "user"]
        assert len(users) == 2 and f"[router] Answer to question {mid}: B" in str(users[1])
        # OpenCode 2.0.12 expands Markdown --file into the user message text.
        assert [m["text"].count(TASK_BODY) for m in users] == [int(attach_task), 0]
        return dispatch
    finally:
        assert run(binary, "close", dispatch)["jobActiveProcesses"] == 0


if __name__ == "__main__":
    for attach in (False, True):
        with tempfile.TemporaryDirectory(prefix="wfc question ") as tmp:
            verify(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(tmp), attach_task=attach)
