"""Run on Windows with python tests/windows_opencode.py PATH/TO/wfc.exe."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def fixture(args):
    if args[0] == "api":
        if os.getenv("API_FAILURE"):
            sys.exit("private fixture diagnostic")
        assert args[1:4] == ["--standalone", "session.create", "--data"]
        body = json.loads(args[4])
        if os.getenv("WRONG_ID"):
            body["id"] = "ses_wrong"
        directory = str(Path.cwd().parent) if os.getenv("WRONG_DIR") else os.getcwd()
        print(json.dumps({"data": {**body, "location": {"directory": directory}}}))
        return
    assert args[:3] == ["run", "--standalone", "--session"]
    assert "OPENCODE_CONFIG_CONTENT" not in os.environ
    Path(os.environ["WFC_REPORT"]).write_text(args[3], encoding="utf-8")
    time.sleep(60)


def test(binary, root):
    env = {k: v for k, v in os.environ.items()
           if not k.upper().startswith(("WFC_", "OPENCODE_"))}
    env["WFC_STATE"] = str(root / "state")
    task = root / "task.md"
    task.write_text("test", encoding="utf-8")
    config = root / "launch.json"
    config.write_text(json.dumps({"hosts": {"opencode": {
        "runtime": [sys.executable], "command": [str(Path(__file__).resolve())]
    }}}), encoding="utf-8")

    def cli(*args, fail=False):
        p = subprocess.run([binary, *args], cwd=root.parent, env=env, capture_output=True, timeout=25)
        assert (p.returncode != 0) == fail, (p.stdout, p.stderr)
        return p.stderr if fail else json.loads(p.stdout)

    def launch(report, fail=False):
        return cli("dispatch", "--host", "opencode", "--task", task, "--cwd", root,
                   "--report", report, "--launch-config", config, fail=fail)

    workers = []
    try:
        for n in range(2):
            report = root / f"report {n}.md"
            row = launch(report)
            workers.append(row["dispatch"])
            for _ in range(100):
                if report.exists() and report.stat().st_size:
                    break
                time.sleep(.05)
            assert report.read_text() == row["hostSession"]
        assert len(set(workers)) == 2
        rows = [cli("status", "--dispatch", k)["dispatches"][0] for k in workers]
        assert len({r["hostSession"] for r in rows}) == 2
        for n, row in enumerate(rows):
            assert row["hostSession"] == (root / f"report {n}.md").read_text()
        for key in ("WRONG_ID", "WRONG_DIR", "API_FAILURE"):
            env[key] = "1"
            bad = root / "invalid.md"
            error = launch(bad, fail=True)
            detail = b"creation failed" if key == "API_FAILURE" else b"identity mismatch"
            assert detail in error and b"private fixture" not in error, error
            assert not bad.exists()
            del env[key]
    finally:
        for k in workers:
            closed = cli("close", k)
            assert closed["result"] == "completed" and closed["jobActiveProcesses"] == 0


if __name__ == "__main__":
    if sys.argv[1] in ("api", "run"):
        fixture(sys.argv[1:])
    else:
        with tempfile.TemporaryDirectory(prefix="wfc opencode ") as tmp:
            test(Path(sys.argv[1]).resolve(), Path(tmp))
