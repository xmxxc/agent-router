"""Windows bundled stop notifications. Run with wfc.exe and optionally opencode.exe."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer


def fixture(args):
    if args[0] == "api":
        body = json.loads(args[4])
        print(json.dumps({"data": {**body, "location": {"directory": os.getcwd()}}}))
        return
    assert args[:3] == ["run", "--standalone", "--session"]
    report = Path(os.environ["WFC_REPORT"])
    if report.stem in ("question", "supervisor", "pending"):
        if "[router] Answer to question" not in args[-1]:
            subprocess.run([os.environ["WFC_BIN"], "ask", "A or B?", "--attempt",
                            os.environ["WFC_ATTEMPT"]], check=True)
            if report.stem == "pending":
                # Keep the native child alive so the supervisor cannot start
                # the answer before the test has observed its durable claim.
                for _ in range(400):
                    if report.exists():
                        break
                    time.sleep(.05)
        else:
            assert args[-1].endswith(": B")
        return
    if report.stem == "done":
        report.write_text("done before exit", encoding="utf-8")
        subprocess.run([os.environ["WFC_BIN"], "done", "--attempt", os.environ["WFC_ATTEMPT"],
                        "--report", report], check=True)
    if report.stem == "recover":
        for _ in range(200):
            if report.exists():
                break
            time.sleep(.05)
    if report.stem in ("cancel", "disconnect", "kernel"):
        print("retrying", flush=True)
        report.write_text("progress", encoding="utf-8")
        time.sleep(60)
    sys.exit(37)


def environment(root, base_env=None):
    env = {k: v for k, v in (base_env or os.environ).items()
           if not k.upper().startswith(("WFC_", "OPENCODE_", "CODEX_", "OPENAI_"))}
    env["WFC_STATE"] = (base_env or {}).get("WFC_STATE", str(root / "state"))
    return env


def verify_native(binary, exe, root, base_env=None, scope="stop"):
    from windows_opencode_native import Model
    from windows_product import until

    env = environment(root, base_env)
    for k in ("CONFIG", "DATA", "STATE", "CACHE"):
        env[f"XDG_{k}_HOME"] = str(root / k.lower())
    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        provider = {"npm": "@ai-sdk/openai-compatible", "name": "mock", "models": {"local": {"name": "local"}},
                    "options": {"baseURL": f"http://127.0.0.1:{server.server_port}/v1", "apiKey": "fixture"}}
        env.update(OPENCODE_DISABLE_MODELS_FETCH="1", OPENCODE_DISABLE_DEFAULT_PLUGINS="1",
                   OPENCODE_CONFIG_CONTENT=json.dumps({"permission": {"*": "deny"},
                       "enabled_providers": ["mock"], "provider": {"mock": provider}}))
        cfg = root / "launch.json"
        cfg.write_text(json.dumps({"hosts": {"opencode": {"command": [str(exe)]}}}), encoding="utf-8")
        task = root / "task.md"
        task.write_text("Finish the turn without a report.", encoding="utf-8")

        def run(*args):
            return json.loads(subprocess.check_output(args, cwd=root, env=env, timeout=40))

        row = run(binary, "dispatch", "--host", "opencode", "--cwd", root, "--scope", scope,
                  "--task", task, "--report", root / "stop.md", "--launch-config", cfg, "--model", "mock/local")
        dispatch = row["dispatch"]
        try:
            def stopped():
                status, = run(binary, "status", "--dispatch", dispatch)["dispatches"]
                return status if status["messages"] and status["backendAlive"] is False else None

            status = until(stopped, limit=25)
            notice, = status["messages"]
            assert status["worker"]["exit_code"] == 0 and status["status"] == "blocked"
            assert notice["type"] == "blocked" and notice["kind"] == "turn_stopped"
            assert notice["fault"]["category"] == "missing_report" and notice["state"] == "unsent"
            assert notice["runtimeEvidence"]["session"] == row["hostSession"]
            assert notice["runtimeEvidence"]["exitCode"] == 0
            history = run(exe, "session", "export", "--standalone", row["hostSession"])
            assert "LOCAL_REPLY" in str(history["messages"])
            return dispatch
        finally:
            server.shutdown()
            assert run(binary, "close", dispatch)["jobActiveProcesses"] == 0


def verify(binary, root):
    from windows_product import Process, until

    env = environment(root)
    task = root / "task.md"
    task.write_text("Test stop observation", encoding="utf-8")
    cfg = root / "launch.json"
    cfg.write_text(json.dumps({"hosts": {"opencode": {
        "runtime": [sys.executable], "command": [str(Path(__file__).resolve())]
    }}}), encoding="utf-8")

    def cli(*args, expected=0):
        p = subprocess.run([binary, *args], env=env, cwd=root, capture_output=True, timeout=25)
        assert p.returncode == expected, (args, p.stdout, p.stderr)
        return json.loads(p.stdout)

    for mode in ("exit", "done", "cancel", "disconnect", "question", "recover", "kernel",
                 "supervisor", "pending"):
        report = root / f"{mode}.md"
        row = cli("dispatch", "--host", "opencode", "--cwd", root, "--task", task,
                  "--report", report, "--launch-config", cfg)
        dispatch = row["dispatch"]

        def status():
            return cli("status", "--dispatch", dispatch)["dispatches"][0]

        def quiet():
            assert cli("wait", "--dispatch", dispatch, "--timeout", "0", expected=3)["messages"] == []

        try:
            if mode == "recover":
                identity = row["create"]["identity"]["runtime"]
                runtime = Process(identity["pid"], identity["creation"])
                # Temporarily prevent the Inbox rename without touching any
                # committed receipt. The next wait must repair the missed stop.
                unavailable = Path(env["WFC_STATE"]) / "messages.pending"
                unavailable.mkdir()
                try:
                    report.touch()
                    assert runtime.exited(10000)
                    assert not status()["messages"]
                finally:
                    unavailable.rmdir()
                    runtime.close()
                assert cli("close", dispatch)["closeEffect"] == "already-exited"
                # Place the missing receipt past the first recovery slice.
                records = Path(env["WFC_STATE"]) / "dispatches"
                for n in range(20):
                    (records / f"000-neighbor-{n}").touch()
                recovered, = cli("wait", "--scope", row["scope"], "--timeout", "0")["messages"]
                assert recovered["kind"] == "process_exit" and recovered["runtimeEvidence"]["exitCode"] == 37
                quiet()
            elif mode in ("supervisor", "pending"):
                until(lambda: status()["status"] == "waiting-human")
                question, = status()["messages"]
                assert question["state"] == "unsent"
                reply = None
                identity = row["create"]["identity"]["worker"]
                supervisor = Process(identity["pid"], identity["creation"], own_runtime=True)
                try:
                    if mode == "pending":
                        reply = subprocess.Popen([binary, "reply", str(question["id"]), "B"],
                                                 env=env, cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                        until(lambda: status()["messages"][-1].get("inputResult") == "pending")
                    assert supervisor.api.TerminateProcess(supervisor.handle, 19)
                    assert supervisor.exited(5000)
                    if reply:
                        partial = status()
                        assert partial["status"] == "unknown" and partial["backendAlive"] is True
                        assert not partial["messages"][0].get("withdrawn")
                        # Even a matching code and ticket cannot authenticate a
                        # different supervisor that reused the same PID.
                        execution = Path(env["WFC_STATE"]) / "windows-bundled" / row["windowsExecution"]
                        stale = {"ticket": row["create"]["ticket"], "session": row["hostSession"],
                                 "supervisor": {**identity, "creation": "1"}, "exitCode": 19}
                        (execution / "opencode-exit.json").write_text(json.dumps(stale), encoding="utf-8")
                        report.touch()
                    until(lambda: status()["backendAlive"] is False)
                    notice, = cli("wait", "--dispatch", dispatch, "--timeout", "5")["messages"]
                    assert notice["kind"] == "supervisor_lost" and notice["fault"]["requiresDecision"]
                    assert notice["runtimeEvidence"]["supervisorExitCode"] == 19
                    assert "exitCode" not in notice["runtimeEvidence"]
                    final = status()
                    assert final["status"] == "unknown" and final["worker"]["diagnostic"]
                    assert final["messages"][0]["withdrawn"] is True
                    if reply:
                        assert final["messages"][1]["inputResult"] == "not-submitted"
                        assert reply.wait(timeout=5) != 0
                    refused = subprocess.run([binary, "reply", str(question["id"]), "REPLAY"],
                                             env=env, cwd=root, capture_output=True, timeout=5)
                    assert refused.returncode != 0
                    quiet()
                finally:
                    supervisor.close()
                    if reply:
                        report.touch()
                        reply.communicate(timeout=25)
            elif mode == "question":
                question, = cli("wait", "--dispatch", dispatch, "--timeout", "10")["messages"]
                assert question["type"] == "question"
                assert status()["status"] == "waiting-human"
                quiet()
                cli("reply", str(question["id"]), "B")
                stopped, = cli("wait", "--dispatch", dispatch, "--timeout", "10")["messages"]
                assert stopped["kind"] == "turn_stopped" and stopped["runtimeEvidence"]["exitCode"] == 0
                assert status()["status"] == "blocked"
                quiet()
            elif mode in ("exit", "done"):
                until(lambda: status()["messages"] and status()["backendAlive"] is False)
                terminal = status()
                assert terminal["worker"]["exit_code"] == 37
                notice, = terminal["messages"]
                if mode == "exit":
                    assert terminal["status"] == "failed"
                    assert notice["type"] == "exited" and notice["kind"] == "process_exit"
                    assert notice["runtimeEvidence"]["exitCode"] == 37
                    assert notice["runtimeEvidence"]["session"] == row["hostSession"]
                else:
                    assert notice["type"] == "done" and terminal["status"] == "completed"
                assert notice["state"] == "unsent"
                received, = cli("wait", "--dispatch", dispatch, "--timeout", "1")["messages"]
                assert received["messageId"] == notice["messageId"]
                quiet()
                assert len(status()["messages"]) == 1
            else:
                until(report.exists)
                quiet()
                if mode == "cancel":
                    assert cli("close", dispatch)["worker"]["state"] == "cancelled"
                    assert status()["status"] == "cancelled"
                else:
                    target = "kernel" if mode == "kernel" else "runtime"
                    identity = row["create"]["identity"][target]
                    runtime = Process(identity["pid"], identity["creation"], own_runtime=True)
                    try:
                        assert runtime.api.TerminateProcess(runtime.handle, 1)
                        assert runtime.exited(5000)
                    finally:
                        runtime.close()
                    if mode == "kernel":
                        until(lambda: status()["backendAlive"] is False)
                        lost = status()
                        assert lost["status"] == "unknown" and lost["worker"]["diagnostic"], lost["worker"]
                    else:
                        lost = status()
                        assert lost["status"] == "unknown" and lost["backendAlive"] is None
                        assert lost["backendObservation"]["diagnostic"]
                quiet()
                assert not status()["messages"]
        finally:
            closed = cli("close", dispatch)
            if mode == "disconnect":
                assert closed["result"] == "uncertain"
            else:
                assert closed["jobActiveProcesses"] == 0
        print("PASS", mode)


if __name__ == "__main__":
    if sys.argv[1] in ("api", "run"):
        fixture(sys.argv[1:])
    else:
        with tempfile.TemporaryDirectory(prefix="wfc stop ") as tmp:
            verify(Path(sys.argv[1]).resolve(), Path(tmp))
        if len(sys.argv) == 3:
            with tempfile.TemporaryDirectory(prefix="wfc stop native ") as tmp:
                verify_native(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(tmp))
                print("PASS OpenCode standalone ended without a report")
