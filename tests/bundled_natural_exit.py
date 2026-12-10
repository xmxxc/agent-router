"""Public Linux regression: python3 tests/bundled_natural_exit.py /path/to/wfc.

Requires the same delegated cgroup or user-service setup as bundled_handoff.py.
"""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time


HOST = r'''import os, signal, sys, time
from pathlib import Path
while not Path("finish").exists():
    time.sleep(.02)
if sys.argv[1] == "signal":
    os.kill(os.getpid(), signal.SIGTERM)
sys.exit(int(sys.argv[1]))
'''


def exercise(binary, root, outcome, code, sig):
    root.mkdir()
    (root / "home").mkdir()
    (root / "task.md").write_text("Exit fixture\n")
    (root / "host.py").write_text(HOST)
    (root / "launch.json").write_text(json.dumps({"hosts": {"codex": {"command": [
        sys.executable, str(root / "host.py"), outcome
    ]}}}))
    env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"),
           "LC_ALL": "C.UTF-8", "WFC_STATE": str(root / "state")}
    delegation = os.environ.get("WFC_BUNDLED_CGROUP_ROOT") or os.environ.get("WFC_TEST_DELEGATION")
    if delegation:
        env["WFC_BUNDLED_CGROUP_ROOT"] = delegation

    def cli(*args):
        result = subprocess.run([binary, *map(str, args)], cwd=root, env=env,
                                capture_output=True, text=True, timeout=35)
        assert result.returncode == 0, (args, result.returncode, result.stderr)
        return json.loads(result.stdout)

    env["WFC_CONTROLLER_TOKEN"] = cli("acquire", "--scope", "exit-fixture",
                                      "--owner", "fixture", "--lease", "180")["token"]
    launch = cli("dispatch", "--host", "codex", "--backend", "bundled", "--scope", "exit-fixture",
                 "--cwd", root, "--task", root / "task.md", "--report", root / "report.md",
                 "--launch-config", root / "launch.json")
    dispatch = launch["dispatch"]
    group = Path(launch["create"]["identity"]["containment"]["path"])
    try:
        (root / "finish").touch()
        messages = cli("wait", "--scope", "exit-fixture", "--dispatch", dispatch, "--timeout", "20")["messages"]
        message, = messages
        assert message["kind"] == "process_exit", message
        evidence = message["fault"]["evidence"]
        assert (evidence["exitCode"], evidence["signal"]) == (code, sig), evidence
        row, = cli("status", "--dispatch", dispatch)["dispatches"]
        expected = {"state": "exited", "exit_code": code, "signal": sig}
        assert row["worker"] == expected, row["worker"]
        assert row["rounds"][-1]["result"] == expected, row["rounds"]
        assert not group.exists(), "cleanup must precede the observed result"
    finally:
        cli("close", dispatch)
        deadline = time.monotonic() + 12
        while group.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        assert not group.exists(), "fixture left a cgroup behind"


if __name__ == "__main__":
    executable = str(Path(sys.argv[1]).resolve(strict=True))
    with tempfile.TemporaryDirectory(prefix="wfc-bundled-exit-") as temp:
        for index, (outcome, code, sig) in enumerate((("23", 23, None), ("0", 0, None),
                                                       ("signal", None, signal.SIGTERM))):
            exercise(executable, Path(temp) / str(index), outcome, code, sig)
