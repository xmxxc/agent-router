"""Windows relay crash boundaries. Use only isolated, local Codex peers."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import uuid

from fixtures import codex_direct, windows_unix
from windows_product import until


def exercise(binary, root):
    home = root / "home"
    sessions = home / "sessions"
    sessions.mkdir(parents=True)
    env = {k: v for k, v in os.environ.items()
           if not k.upper().startswith(("WFC_", "CODEX_", "OPENAI_"))}
    env.update(CODEX_HOME=str(home), WFC_STATE=str(root / "state"))
    endpoint = root / "private" / "peer.sock"
    windows_unix.private_directory(endpoint.parent)
    thread = str(uuid.uuid4())
    rollout = sessions / f"rollout-fixture-{thread}.jsonl"
    rollout.write_text(json.dumps(dict(type="session_meta", payload=dict(id=thread))) + "\n",
                       encoding="utf-8")

    def cli(*args, **changes):
        return json.loads(sp.check_output([binary, *args], cwd=root, env={**env, **changes}, timeout=15))

    def prepare(scope, **changes):
        task = root / f"{uuid.uuid4()}.md"
        task.write_text("fixture report", encoding="utf-8")
        row = cli("dispatch", "--scope", scope, "--task", task, "--report", task, "--cwd", root,
                  "--role", "fixture", "--", sys.executable, "-c", "pass", **changes)
        return row, task

    def complete(row, task, **changes):
        receipt = cli("done", "--attempt", row["attempt"], "--report", task,
                      WFC_DISPATCH=row["dispatch"], **changes)
        return row["dispatch"], receipt["messageId"]

    def publish(scope, **changes):
        return complete(*prepare(scope, **changes), **changes)

    def state(record):
        dispatch, mid = record
        row, = cli("status", "--dispatch", dispatch)["dispatches"]
        message, = row["messages"]
        assert message["messageId"] == mid
        return message["state"]

    @contextmanager
    def relay(scope=None, **changes):
        args = [binary, "relay", "--codex-thread", thread, "--codex-socket", endpoint,
                "--for", "20"]
        if scope:
            args.extend(["--scope", scope])
        with sp.Popen(args, cwd=root, env={**env, **changes}, stderr=sp.PIPE) as child:
            try:
                yield child
                if not changes:
                    assert child.poll() is None, child.stderr.read()
            finally:
                if child.poll() is None:
                    child.kill()
                child.communicate(timeout=5)

    # All assignments exist before the probe. Two reports land while the
    # original thread is being checked and must join the first report.
    wave = [prepare("wave") for _ in range(3)]
    group = [complete(*wave[0])]
    with codex_direct.session(endpoint, home, thread, "idle") as peer:
        def during_read():
            peer.before_read = None
            group.extend(complete(*row) for row in wave[1:])

        peer.before_read = during_read
        with relay("wave"):
            until(lambda: peer.submitted)
            assert peer.submitted == [["turn/start", thread, codex_direct.NEW, [mid for _, mid in group]]]
            until(lambda: all(state(row) == "received" for row in group))
    print("PASS messages arriving during idle probe join the same turn")

    first, unrelated = publish("a"), publish("b")
    with codex_direct.session(endpoint, home, thread, "busy") as peer:
        with relay("a"):
            until(lambda: peer.reads)
            assert state(first) == "unsent" and not peer.attempts, peer.attempts
        assert state(first) == "unsent"
        with relay("a"), relay("a"):
            batch = [first, publish("a"), publish("a")]
            until(lambda: len(peer.reads) >= 3)
            assert [state(row) for row in batch] == ["unsent"] * 3
            peer.turns[0]["status"] = "completed"
            until(lambda: all(state(row) == "received" for row in batch))
            assert peer.submitted == [["turn/start", thread, codex_direct.NEW, [mid for _, mid in batch]]]
            assert state(unrelated) == "unsent"
    print("PASS busy restart, competing relays, one three-message turn and scope isolation")

    # Hold the accepted input out of history, then terminate the relay before
    # it can prove delivery. A restart may read history but must never resend.
    with codex_direct.session(endpoint, home, thread, "late") as peer:
        with relay("b"):
            until(lambda: peer.late is not None)
            assert state(unrelated) == "unknown"
        assert state(unrelated) == "unknown"
        reads = len(peer.reads)
        with relay("b"):
            until(lambda: len(peer.reads) >= reads + 2)
            assert state(unrelated) == "unknown" and peer.attempts == ["turn/start"]
            peer.turns[:] = [peer.late]
            until(lambda: state(unrelated) == "received")
            assert peer.attempts == ["turn/start"]
            ack = cli("ack", unrelated[1])
            assert ack["state"] == "processed" and not ack["duplicate"]
        peer.turns.clear()
        with relay("b"):
            until(lambda: cli("status")["waiters"])
            duplicate = cli("ack", unrelated[1])
            assert duplicate["duplicate"] and duplicate["statusVersion"] == ack["statusVersion"]
            assert state(unrelated) == "processed" and peer.attempts == ["turn/start"]
    print("PASS lost confirmation, history reconciliation, restart after ACK and duplicate ACK")

    # The legacy unscoped command must still partition its turns by scope.
    c, d = publish("c"), publish("d")
    with codex_direct.session(endpoint, home, thread, "idle") as peer, relay():
        until(lambda: state(c) == "received")
        assert state(d) == "unsent" and peer.readback == [c[1]]
        peer.turns[0]["status"] = "completed"
        until(lambda: state(d) == "received")
        assert [item[-1] for item in peer.submitted] == [[c[1]], [d[1]]]
    print("PASS unscoped relay separates scopes into two turns")

    waiting = publish("manual")
    with codex_direct.session(endpoint, home, thread, "busy") as peer, relay("manual"):
        until(lambda: peer.reads)
        message, = cli("wait", "--scope", "manual", "--timeout", "1")["messages"]
        assert message["messageId"] == waiting[1]
        peer.turns[0]["status"] = "completed"
        later = publish("manual")
        until(lambda: state(later) == "received")
        assert peer.readback == [later[1]] and state(waiting) == "received"
    print("PASS wait can consume a pending message while the controller is busy")

    # A withdrawal supersedes the original question even if its relay died
    # before confirming delivery. Other unresolved messages remain fenced.
    task = root / "ask.md"
    task.write_text("ask", encoding="utf-8")
    config = root / "host.json"
    fixture = Path(__file__).with_name("windows_stop.py").resolve()
    config.write_text(json.dumps({"hosts": {"opencode": {
        "runtime": [sys.executable], "command": [str(fixture)]
    }}}), encoding="utf-8")
    row = cli("dispatch", "--host", "opencode", "--scope", "lost", "--task", task, "--cwd", root,
              "--report", root / "question.md", "--launch-config", config)
    try:
        with codex_direct.session(endpoint, home, thread, "late") as peer, relay("lost"):
            until(lambda: peer.late is not None)
            msg, = cli("status", "--dispatch", row["dispatch"])["dispatches"][0]["messages"]
            assert msg["state"] == "unknown" and msg["type"] == "question"
    finally:
        assert cli("close", row["dispatch"])["jobActiveProcesses"] == 0
    later = publish("lost")
    with codex_direct.session(endpoint, home, thread, "idle") as peer, relay("lost"):
        until(lambda: state(later) == "received", limit=5)
        assert peer.readback == [later[1]]
    print("PASS withdrawn unknown question does not block the next notification")

    old = cli("owner", "acquire", "--scope", "lease")["token"]
    with relay("lease", WFC_CONTROLLER_TOKEN=old) as former:
        until(lambda: any(w["pid"] == former.pid for w in cli("status")["waiters"]))
        current = cli("owner", "takeover", "--scope", "lease")["token"]
        held = publish("lease", WFC_CONTROLLER_TOKEN=current)
        assert former.wait(timeout=5) == 1
        assert json.loads(former.stderr.read())["error"] == "stale_controller_owner"

    def fenced(*args):
        result = sp.run([binary, *args], cwd=root, env=dict(env, WFC_CONTROLLER_TOKEN=old),
                        capture_output=True, timeout=10)
        assert result.returncode == 1 and not result.stdout
        assert json.loads(result.stderr)["error"] == "stale_controller_owner", result.stderr

    fenced("relay", "--scope", "lease", "--codex-thread", thread, "--for", "1")
    fenced("wait", "--scope", "lease", "--timeout", "0")
    assert state(held) == "unsent"
    message, = cli("wait", "--scope", "lease", "--timeout", "1", WFC_CONTROLLER_TOKEN=current)["messages"]
    assert message["messageId"] == held[1]
    fenced("ack", held[1])
    assert state(held) == "received"
    assert cli("ack", held[1], WFC_CONTROLLER_TOKEN=current)["state"] == "processed"
    print("PASS retired lease cannot relay, claim or acknowledge a message")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="w106-") as temp:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(temp))
