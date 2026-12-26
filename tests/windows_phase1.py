"""Opt-in Windows field test. See docs/roadmap/01.md before using real chats or models."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import uuid

from phase1_ack import BASE, BINARY, ROOT


def turns(path):
    with path.open(encoding="utf-8") as lines:
        return [event["payload"]["type"] for event in map(json.loads, lines)
                if event["type"] == "event_msg" and event["payload"]["type"] in
                ("task_started", "task_complete", "turn_aborted")]


def chat(home, thread, role):
    path, = (home / "sessions").rglob(f"rollout-*-{thread}.jsonl")
    with path.open(encoding="utf-8") as lines:
        meta = json.loads(next(lines))["payload"]
        if (meta["id"] != str(thread) or meta["originator"] != "Codex Desktop"
                or Path(meta["cwd"]) != ROOT or meta.get("source") == "exec"):
            raise ValueError("wrong Desktop chat or project")
        if not any(json.loads(line)["payload"].get("last_agent_message") == f"READY-{role}"
                   for line in lines if "task_complete" in line):
            raise ValueError(f"missing READY-{role} in the dedicated test chat")
    if turns(path)[-1] != "task_complete":
        raise ValueError("test chat is not idle")
    return path


def wait_until(check, reason, seconds=120):
    deadline = time.monotonic() + seconds
    while not check():
        if time.monotonic() >= deadline:
            raise TimeoutError(reason)
        time.sleep(1)


def verify_history(history, dispatch, marker, followup):
    messages = history["messages"]
    users = [i for i, m in enumerate(messages) if m["type"] == "user"]
    if len(users) != (2 if followup else 1):
        raise RuntimeError("unexpected number of native prompts")
    original = json.dumps(messages[:users[1]] if followup else messages)
    if dispatch not in original or marker not in original or "difference=3" not in original:
        raise RuntimeError("missing original task or result")
    if followup:
        if marker in json.dumps(messages[users[1]]):
            raise RuntimeError("prompt leaked marker")
        parts = [p for m in messages[users[1]+1:] if m["type"] == "assistant" for p in m["content"]]
        if (any(p["type"] == "tool" for p in parts)
                or not any(p["type"] == "text" and marker in p["text"] for p in parts)):
            raise RuntimeError("expected recall from history without tools")


def run(args):
    if args.a == args.b:
        raise ValueError("two separate Desktop test chats required")
    home = Path(os.environ["CODEX_HOME"])
    a, b = chat(home, args.a, "A"), chat(home, args.b, "B")
    before_a, before_b = turns(a), turns(b)
    scope = "phase1-" + uuid.uuid4().hex
    work = BASE / "project" / scope
    work.mkdir(parents=True)
    subprocess.run(["git", "init", "-q", str(work.parent)], check=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CODEX_", "WFC_", "OPENCODE_"))}
    env.update(CODEX_HOME=str(home), WFC_STATE=str(BASE / scope / "state"),
               PATH=str(args.codex.parent) + os.pathsep + env["PATH"])

    def wfc(*command, **changes):
        return json.loads(subprocess.check_output([BINARY, *command], cwd=work, timeout=40,
                                                  env={**env, **changes}))

    report = work / "report.md"
    marker = "WFCMARK-" + uuid.uuid4().hex[:16]
    if args.synthetic:
        report.write_text(marker, encoding="utf-8")
        row = wfc("dispatch", "--scope", scope, "--cwd", work, "--role", "WFC-phase1-ACK",
                  "--task", report, "--report", report, "--", sys.executable, "-c", "pass")
        wfc("done", "--attempt", row["attempt"], "--report", report, WFC_DISPATCH=row["dispatch"])
    else:
        control = BASE / scope
        control.mkdir()
        (control / "request.json").write_text(json.dumps({"thread": str(args.a), "expires": time.time() + 300}))
        print("Send only to A, then let it end the turn:", flush=True)
        print(f"Run python tests/phase1_ack.py --start {scope} and reply only with its output.", flush=True)
        wait_until(lambda: (control / "start").is_file() and (control / "start").read_text() == str(args.a),
                   "missing one-shot request from A")
        # All per-run directories live beneath the same repository and share
        # the native project. Only the task, report and WFC state are separate.
        (work / "sample.txt").write_text("before=4\nafter=7\n" + marker, encoding="utf-8")
        (work / "task.md").write_text(
            "Run python finish.py once via shell. Report the marker and difference printed. "
            "The script submits the report. Do not run other commands.", encoding="utf-8")
        (work / "finish.py").write_text(
            "from pathlib import Path\nimport os, subprocess\n"
            "a,b,token=Path('sample.txt').read_text().splitlines()\n"
            "result=token+' difference='+str(int(b.split('=')[1])-int(a.split('=')[1]))\n"
            "Path(os.environ['WFC_REPORT']).write_text(result)\n"
            "subprocess.run([os.environ['WFC_BIN'],'done','--attempt',os.environ['WFC_ATTEMPT'],"
            "'--report',os.environ['WFC_REPORT']],check=True,stdout=subprocess.DEVNULL)\nprint(result)\n",
            encoding="utf-8")
        env.update(OPENCODE_DISABLE_DEFAULT_PLUGINS="1", OPENCODE_CONFIG_CONTENT=json.dumps({
            "permission": {"*": "deny", "shell": {"*": "deny", "python finish.py": "allow"}, "read": "allow"},
            "enabled_providers": ["deepseek"], "provider": {"deepseek": {
                "name": "DeepSeek", "npm": "@ai-sdk/deepseek", "options": {"baseURL": "https://api.deepseek.com"},
                "models": {"deepseek-v4-flash": {"name": "DeepSeek V4 Flash"}}}}}))
        config = work / "launch.json"
        config.write_text(json.dumps({"hosts": {"opencode": {"command": [str(args.opencode)]}}}), encoding="utf-8")
        row = wfc("dispatch", "--host", "opencode", "--scope", scope, "--cwd", work,
                  "--role", "WFC-phase1-ACK", "--model", "deepseek/deepseek-v4-flash",
                  "--task", "task.md", "--report", report, "--launch-config", config)

    def status():
        return wfc("status", "--dispatch", row["dispatch"])["dispatches"][0]

    if not args.synthetic:
        try:
            wait_until(lambda: status()["worker"]["state"] == "exited", "worker did not finish")
            if status()["worker"]["exit_code"] != 0 or report.read_text() != marker + " difference=3":
                raise RuntimeError("invalid worker result")
        finally:
            if wfc("close", row["dispatch"])["result"] != "completed":
                raise RuntimeError("cleanup unconfirmed")
        wait_until(lambda: turns(a) == before_a + ["task_started", "task_complete"], "A did not finish")
        before_a = turns(a)

    message, = status()["messages"]
    mid = message["messageId"]
    if message["type"] != "done" or message["state"] != "unsent" or turns(b) != before_b:
        raise RuntimeError("invalid source or control chat changed")
    with (BASE / (mid + ".json")).open("x", encoding="utf-8") as out:
        json.dump(dict(thread=str(args.a), scope=scope, dispatch=row["dispatch"], expires=time.time()+900), out)
    subprocess.run([BINARY, "relay", "--codex-thread", str(args.a), "--queue", "--scope", scope, "--for", "8"],
                   cwd=work, env=env, check=True, timeout=25)
    wait_until(lambda: status()["messages"][0]["state"] == "processed", "no ACK, inspect before retrying")
    wait_until(lambda: turns(a) == before_a + ["task_started", "task_complete"], "unexpected turns in A")
    if mid not in a.read_text(encoding="utf-8") or mid in b.read_text(encoding="utf-8") or turns(b) != before_b:
        raise RuntimeError("wrong destination or control chat changed")
    print("Desktop A processed the original receipt. B unchanged.")
    if args.synthetic:
        return

    def oc(*command):
        return subprocess.check_output([args.opencode, *command], cwd=work, env=env, timeout=90)

    session = row["hostSession"]
    listing = json.loads(oc("session", "list", "--standalone", "--format", "json"))
    if not any(item["id"] == session and row["dispatch"] in item["title"] for item in listing):
        raise RuntimeError("missing from native list")
    verify_history(json.loads(oc("session", "export", "--standalone", session)), row["dispatch"], marker, False)
    config = json.loads(env["OPENCODE_CONFIG_CONTENT"])
    config["permission"] = {"*": "deny"}
    env["OPENCODE_CONFIG_CONTENT"] = json.dumps(config)
    answer = oc("run", "--standalone", "--session", session, "--model", "deepseek/deepseek-v4-flash",
                "Reply only with the WFCMARK token from the previous shell result. Do not use tools.")
    history = json.loads(oc("session", "export", "--standalone", session))
    verify_history(history, row["dispatch"], marker, True)
    if marker.encode() not in answer:
        raise RuntimeError("native recall failed")
    print("OpenCode listed the task and recalled the original marker after restart.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--a", type=uuid.UUID, required=True)
    parser.add_argument("--b", type=uuid.UUID, required=True)
    parser.add_argument("--codex", type=Path, required=True, help="Absolute path to Desktop's codex.exe")
    parser.add_argument("--opencode", type=Path, help="Absolute path to opencode.exe")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--synthetic", action="store_true")
    mode.add_argument("--live-deepseek", action="store_true", help="Use paid OpenCode inference and follow-up")
    args = parser.parse_args()
    if not args.codex.is_absolute() or args.codex.name.lower() != "codex.exe" or not args.codex.is_file():
        parser.error("expected absolute path to Desktop codex.exe")
    if args.live_deepseek and not (args.opencode and args.opencode.is_absolute() and args.opencode.is_file()):
        parser.error("provide --opencode for the live test")
    run(args)
