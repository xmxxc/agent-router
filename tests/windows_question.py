"""Windows CLI question boundaries with an OpenCode command fixture."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def fixture(args):
    if args[0] == "api":
        body = json.loads(args[4])
        print(json.dumps({"data": {**body, "location": {"directory": os.getcwd()}}}))
        return
    assert args[:3] == ["run", "--standalone", "--session"]
    report = Path(os.environ["WFC_REPORT"])
    attempt = os.environ["WFC_ATTEMPT"]

    def command(*argv, fail=False):
        result = subprocess.run([os.environ["WFC_BIN"], *argv], capture_output=True, timeout=10)
        assert (result.returncode != 0) == fail, result.stderr
        return None if fail else json.loads(result.stdout)

    if "[router] Answer to question" not in args[-1]:
        command("ask", "A or B?", "--attempt", "a-" + "0" * 32, fail=True)
        receipt = command("ask", "A or B?", "--attempt", attempt)
        command("ask", "Different question?", "--attempt", attempt, fail=True)
        report.write_text("premature", encoding="utf-8")
        command("done", "--report", report, "--attempt", attempt, fail=True)
        report.unlink()
        report.with_suffix(".waiting").write_text(str(receipt["message"]), encoding="utf-8")
    else:
        with report.open("a", encoding="utf-8") as out:
            out.write(args[3] + " " + args[-1] + "\n")
        command("done", "--report", report, "--attempt", attempt)


def verify(binary, root):
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("WFC_", "OPENCODE_"))}
    env["WFC_STATE"] = str(root / "state")
    task = root / "task.md"
    task.write_text("Decision", encoding="utf-8")
    cfg = root / "launch.json"
    cfg.write_text(json.dumps({"hosts": {"opencode": {
        "runtime": [sys.executable], "command": [str(Path(__file__).resolve())]
    }}}), encoding="utf-8")

    def run(*args):
        return subprocess.run([binary, *args], cwd=root, env=env, capture_output=True, timeout=30)

    def cli(*args, expected=0):
        result = run(*args)
        assert result.returncode == expected, (result.stdout, result.stderr)
        return json.loads(result.stdout)

    def await_file(path):
        for _ in range(100):
            if path.exists() and path.stat().st_size:
                return path.read_text(encoding="utf-8")
            time.sleep(.1)
        raise TimeoutError(path.name)

    workers = []
    try:
        for name in ("first", "second"):
            report = root / f"{name}.md"
            row = cli("dispatch", "--host", "opencode", "--cwd", root, "--task", task,
                      "--report", report, "--launch-config", cfg, "--scope", "test")
            workers.append((row, report))
        (a, first), (b, second) = workers
        q1, q2 = [await_file(report.with_suffix(".waiting")) for _, report in workers]
        assert q1 != q2 and not first.exists() and not second.exists()
        assert cli("close", b["dispatch"])["jobActiveProcesses"] == 0
        assert run("reply", q2, "B").returncode != 0
        closed = cli("status", "--dispatch", b["dispatch"])
        question, = closed["dispatches"][0]["messages"]
        assert question["withdrawn"] is True
        assert not closed["undelivered"] and closed["dispatches"][0]["status"] == "cancelled", closed
        # Model an attempt rotation in the isolated, already-closed assignment.
        # A stale answer must fail the attempt check before host input is tried.
        record = Path(env["WFC_STATE"]) / "dispatches" / (b["dispatch"] + ".json")
        original = record.read_bytes()
        try:
            previous = json.loads(original)
            previous["attempt"] = "a-" + "f" * 32
            record.write_text(json.dumps(previous), encoding="utf-8")
            stale = run("reply", q2, "STALE")
            assert stale.returncode and b"attempt" in stale.stderr, stale.stderr
        finally:
            record.write_bytes(original)
        with ThreadPoolExecutor(2) as pool:
            results = list(pool.map(lambda answer: run("reply", q1, answer), ["A", "B"]))
        winner, = [choice for choice, result in zip("AB", results) if result.returncode == 0]
        assert run("reply", q1, "REPLAY").returncode != 0
        assert await_file(first) == f'{a["hostSession"]} [router] Answer to question {q1}: {winner}\n'
        assert not second.exists()
        done, = cli("wait", "--scope", "test", "--timeout", "5")["messages"]
        assert done["dispatch"] == a["dispatch"] and done["type"] == "done"
        assert not cli("wait", "--scope", "test", "--timeout", "0", expected=3)["messages"]
    finally:
        for row, _ in workers:
            assert cli("close", row["dispatch"])["jobActiveProcesses"] == 0


if __name__ == "__main__":
    if sys.argv[1] in ("api", "run"):
        fixture(sys.argv[1:])
    else:
        with tempfile.TemporaryDirectory(prefix="wfc question ") as tmp:
            verify(Path(sys.argv[1]).resolve(), Path(tmp))
