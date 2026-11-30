"""Bounded Windows runtime lifecycle with a real kernel and fixture descendants."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import subprocess
import uuid

from windows_product import Process, assert_cleanup_after_exit_259, until


def lifecycle(binary, fixture, state, mode):
    dispatch = "d-" + uuid.uuid4().hex
    attempt = "a-" + uuid.uuid4().hex
    generation = uuid.uuid4().hex
    row = dict(dispatch=dispatch, attempt=attempt, round=1, windowsExecution=generation,
               host="codex", backend="bundled", scope="natural-exit")
    execution = state / "windows-bundled" / generation
    execution.mkdir(parents=True)
    records = state / "dispatches"
    records.mkdir(exist_ok=True)
    record = records / f"{dispatch}.json"
    report = execution / "fixture"
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith("WFC_")}
    env["WFC_STATE"] = str(state)

    def cli(*args):
        child = subprocess.run([binary, *args], env=env, capture_output=True, timeout=12)
        assert child.returncode == 0, (args, child.stderr, child.stdout)
        return json.loads(child.stdout)

    def status():
        result, = cli("status", "--dispatch", dispatch)["dispatches"]
        assert result["attempt"] == attempt, result
        return result

    request = dict(row, state=str(state), cwd=str(state), env={},
                   argv=[str(fixture), "fast"] if mode == "fast" else
                   [str(fixture), "natural", str(report)], exactProgram=True)
    with ExitStack() as handles, subprocess.Popen(
        [binary, "--windows-bundled"], env=env, stdin=subprocess.PIPE,
        creationflags=subprocess.CREATE_NO_WINDOW
    ) as runtime:
        def pin(identity):
            process = Process(identity["pid"], identity.get("creation"))
            handles.callback(process.close)
            return process

        def close():
            return cli("close", dispatch)

        try:
            runtime.stdin.write(json.dumps(request).encode() + b"\n")
            runtime.stdin.close()
            ready_path = execution / "ready.json"
            ready = until(lambda: json.loads(ready_path.read_text(encoding="utf-8"))
                          if ready_path.exists() else None)
            identity = ready["identity"]
            assert ready["result"] == "accepted" and identity["runtime"]["pid"] == runtime.pid
            runtime_process = pin(identity["runtime"])
            row.update(create=ready, backendHandle=ready["ticket"])
            record.write_text(json.dumps(row), encoding="utf-8")
            if mode != "fast":
                kernel, worker = pin(identity["kernel"]), pin(identity["worker"])
                pid_path = report.with_suffix(".pid")
                leaf_pid = until(lambda: pid_path.read_text() if pid_path.exists() else None)
                leaf = pin({"pid": int(leaf_pid)})
                assert not worker.exited() and not leaf.exited()
                report.with_suffix(".root-release").touch()
                assert worker.exit_code() == 259
                live = status()
                assert live["backendAlive"] is True and live["worker"]["exit_code"] == 259, live
                assert not leaf.exited(250) and not kernel.exited()
                assert status()["backendAlive"] is True
                print(json.dumps(dict(mode=mode, live=live["backendObservation"], leafPid=leaf_pid,
                                      leafCreation=leaf.creation)), flush=True)
                if mode == "natural":
                    report.with_suffix(".leaf-release").touch()
                    assert leaf.exit_code() == 31
                elif mode == "race":
                    with ThreadPoolExecutor(max_workers=1) as pool:
                        closing = pool.submit(close)
                        report.with_suffix(".leaf-release").touch()
                        race_receipt = closing.result(timeout=12)
                    leaf_code = leaf.exit_code()
                    assert leaf_code in (1, 31), leaf_code
                else:
                    assert close()["closeEffect"] == "termination-requested"
                    assert leaf.exit_code() == 1

            def finished():
                latest = status()
                return latest if latest["backendAlive"] is False else None

            terminal = until(finished)
            if mode != "fast":
                assert kernel.exited(5000)
            assert runtime_process.exited(5000)
            assert runtime.wait(timeout=5) == 0
            evidence = terminal["backendObservation"]
            assert_cleanup_after_exit_259(evidence, identity)
            assert terminal["worker"] == evidence["worker"] and terminal["backendResult"] == "completed", terminal
            if mode == "race":
                assert race_receipt == evidence
                assert evidence["closeEffect"] in ("already-exited", "termination-requested"), evidence
                if evidence["closeEffect"] == "already-exited":
                    assert leaf_code == 31, (evidence, leaf_code)
            else:
                assert evidence["closeEffect"] == ("termination-requested" if mode == "close" else "already-exited")
            assert close() == close() == evidence
            assert status()["backendObservation"] == evidence
            print(json.dumps(dict(mode=mode, terminal=evidence, runtimeExit=runtime.returncode)), flush=True)
        finally:
            if runtime.poll() is None:
                try:
                    if record.exists():
                        cleanup = close()
                        print(json.dumps(dict(mode=mode, fallbackClose=cleanup)), flush=True)
                        assert cleanup["resourceCleanup"] == "confirmed" and cleanup["jobActiveProcesses"] == 0
                        assert runtime.wait(timeout=5) == 0
                finally:
                    if runtime.poll() is None:
                        runtime.kill()
                        runtime.wait(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "fixture", "root"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--mode", choices=("fast", "natural", "close", "race"), default="fast")
    args = parser.parse_args()
    lifecycle(args.binary.resolve(), args.fixture.resolve(), args.root.resolve(), args.mode)
