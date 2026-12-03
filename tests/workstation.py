"""Scoped Linux startup through the public CLI. Pass --live for the user-service test."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

BINARY = Path(sys.argv.pop(1)).resolve()
LIVE = "--live" in sys.argv
if LIVE:
    sys.argv.remove("--live")


class Workstation(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory(prefix="wfc-workstation-")
        self.addCleanup(sandbox.cleanup)
        self.root = Path(sandbox.name)
        self.state = self.root / "state"
        self.policy = self.root / "policy.json"
        self.codex = self.root / "codex"
        self.cwd = self.root / "work"
        self.tasks = self.root / "tasks"
        self.reports = self.root / "reports"
        self.runtime = self.root / "runtime"
        self.sibling = self.root / "sibling"
        self.fake_cgroup = self.root / "fake-cgroup"
        for path in (self.cwd, self.tasks, self.reports, self.runtime, self.sibling, self.fake_cgroup):
            path.mkdir(mode=0o700)
        self.task = self.tasks / "task.md"
        self.task.write_text("workstation fixture\n")
        self.report = self.reports / "report.md"
        self.codex.write_text("#!/bin/sh\nexit 97\n")
        self.codex.chmod(0o700)
        self.seat = {
            "id": "seat-1", "scope": "scope", "role": "worker",
            "access": "implement", "cwd": str(self.cwd), "tasks": str(self.tasks),
            "reports": str(self.reports), "runtime": str(self.runtime),
            "codex": str(self.codex), "expiresAt": int(time.time()) + 1800,
        }
        self.policy.write_text(json.dumps([self.seat]))
        self.policy.chmod(0o600)
        self.env = {
            "PATH": "/usr/bin:/bin", "HOME": str(self.root),
            "WFC_STATE": str(self.state), "WFC_WORKSTATION_CONFIG": str(self.policy),
            "WFC_BUNDLED_CGROUP_ROOT": str(self.fake_cgroup),
        }
        self.env["WFC_OWNER_TOKEN"] = self.cli(
            "owner", "acquire", "--scope", "scope", "--owner", "test",
        )["token"]

    def cli(self, *args, code=0, env=None):
        result = subprocess.run(
            [BINARY, *args], cwd=self.root, env=self.env if env is None else env,
            capture_output=True, text=True, timeout=35,
        )
        self.assertEqual(result.returncode, code, (args, result.stdout, result.stderr))
        return json.loads(result.stdout) if result.stdout else result.stderr

    def dispatch(self, report=None, cwd=None, *, code=0, env=None):
        return self.cli(
            "dispatch", "--host", "codex", "--task", self.task, "--cwd", cwd or self.cwd,
            "--report", report or self.report, "--scope", "scope", "--role", "worker",
            code=code, env=env,
        )

    def refused(self, category, *, report=None, cwd=None):
        diagnostic = self.dispatch(report, cwd, code=1)
        self.assertIn("preflight", diagnostic)
        rows = self.cli("status")["dispatches"]
        row, = rows
        self.assertEqual(row["create"]["category"], category, row["create"]["diagnostic"])
        self.assertEqual(row["create"]["result"], "definitely-not-sent")
        self.assertEqual(row["worker"]["state"], "not_started")
        self.assertTrue(row["create"]["diagnostic"])
        return row

    def test_implemented_workstation_checks_real_writes_before_delegation(self):
        row = self.refused("bundled_delegation_unavailable")
        self.assertEqual(row["workstation"]["dispatch"], row["dispatch"])
        self.assertTrue((self.runtime / "codex").is_dir())
        self.assertEqual(list(self.cwd.iterdir()), [])
        closed = self.cli("close", row["dispatch"])
        self.assertEqual(closed["worker"]["state"], "not_started")

    def test_review_candidate_is_read_only(self):
        self.seat["access"] = "review"
        self.policy.write_text(json.dumps([self.seat]))
        self.refused("bundled_delegation_unavailable")
        self.assertEqual(list(self.cwd.iterdir()), [])
        self.assertTrue((self.runtime / "codex").is_dir())

    def test_misconfigured_workstation_has_no_writes(self):
        self.seat["codex"] = str(self.root / "missing-codex")
        self.policy.write_text(json.dumps([self.seat]))
        self.refused("workstation_denied")
        self.assertEqual(list(self.runtime.iterdir()), [])

    def test_report_may_not_redirect_out_of_the_workstation(self):
        destination = self.sibling / "never-created"
        self.report.symlink_to(destination)
        self.refused("workstation_denied")
        self.assertFalse(destination.exists())

    def test_outside_report_parent_is_not_created(self):
        destination = self.root / "not-created" / "report.md"
        self.refused("workstation_denied", report=destination)
        self.assertFalse(destination.parent.exists())

    def test_scope_role_cannot_use_another_workstation(self):
        self.refused("workstation_denied", cwd=self.sibling)
        self.assertEqual(list(self.sibling.iterdir()), [])

    def test_workstation_roots_must_not_overlap(self):
        other = {**self.seat, "id": "seat-2", "scope": "other", "cwd": str(self.sibling)}
        self.policy.write_text(json.dumps([self.seat, other]))
        self.refused("workstation_denied")

    def test_expired_workstation_cannot_prepare_the_runtime(self):
        self.seat["expiresAt"] = 1
        self.policy.write_text(json.dumps([self.seat]))
        self.refused("workstation_stale")
        self.assertEqual(list(self.runtime.iterdir()), [])

    def test_actual_permission_failure_is_a_preflight_result(self):
        self.reports.chmod(0o500)
        try:
            self.refused("workstation_path_unwritable")
        finally:
            self.reports.chmod(0o700)
        self.assertEqual(list(self.reports.iterdir()), [])

    def test_shared_file_inode_cannot_be_granted_write_access(self):
        outside = self.sibling / "shared"
        outside.write_text("sibling content")
        os.link(outside, self.cwd / "alias")
        row = self.refused("workstation_path_unwritable")
        self.assertIn("hardlink aliases", row["create"]["diagnostic"])
        self.assertEqual(outside.read_text(), "sibling content")

    def test_incompatible_launcher_is_explicitly_unsupported(self):
        error = self.cli(
            "dispatch", "--host", "codex", "--network", "--task", self.task,
            "--cwd", self.cwd, "--report", self.report, "--scope", "scope",
            "--role", "worker", code=1,
        )
        self.assertIn("default sandbox options", error)
        row, = self.cli("status")["dispatches"]
        self.assertEqual(row["create"]["category"], "workstation_unsupported")
        self.assertEqual(row["worker"]["state"], "not_started")

    def test_unknown_original_launch_stays_unknown_without_backend_evidence(self):
        row = self.refused("bundled_delegation_unavailable")
        dispatch = row["dispatch"]
        path = self.state / "dispatches" / f"{dispatch}.json"
        record = json.loads(path.read_text())
        create = record["create"]
        create.pop("category")
        create.update(result="uncertain", diagnostic="fixture lost the startup response")
        record["worker"] = {"state": "unknown"}
        path.write_text(json.dumps(record))
        observed, = self.cli("status", "--dispatch", dispatch)["dispatches"]
        self.assertEqual(observed["create"], create)
        self.assertEqual(observed["backendResult"], "uncertain")
        self.assertEqual(observed["worker"]["state"], "unknown")

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_review_receipt_once_and_cleanup(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        self.seat["access"] = "review"
        self.policy.write_text(json.dumps([self.seat]))
        self.codex.write_text("""#!/bin/sh
set -eu
test -z "${WFC_OWNER_TOKEN:-}"
test -z "${WFC_CONTROLLER_TOKEN:-}"
test -z "${WFC_STATE:-}"
if "$WFC_BIN" status >"$TMPDIR/status" 2>&1; then exit 90; fi
grep -q worker_callback_only "$TMPDIR/status"
if /usr/bin/touch "$PWD/forbidden" 2>/dev/null; then exit 91; fi
if /usr/bin/touch "$PWD/../sibling/forbidden" 2>/dev/null; then exit 92; fi
if /usr/bin/touch "$WFC_TASK" 2>/dev/null; then exit 93; fi
printf 'receipt fixture\n' >"$WFC_REPORT"
for trial in 1 2 3 4 5; do
  if "$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT" >"$TMPDIR/receipt"; then
    "$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT" >"$TMPDIR/replay"
    exec /usr/bin/sleep 30
  fi
  /usr/bin/sleep 1
done
exit 94
""")
        try:
            row = self.dispatch()
        except AssertionError:
            for original in self.cli("status")["dispatches"]:
                if original["worker"]["state"] != "not_started":
                    subprocess.run(
                        [BINARY, "close", original["dispatch"]], cwd=self.root,
                        env=self.env, timeout=15, check=False,
                    )
            raise
        dispatch = row["dispatch"]
        try:
            message, = self.cli("wait", "--scope", "scope", "--timeout", "10")["messages"]
            self.assertEqual((message["type"], message["dispatch"]), ("done", dispatch))
            self.assertIsInstance(message["id"], int)
            fields = ("attempt", "dirty", "head", "report", "role", "round", "scope")
            body = {key: message[key] for key in fields}
            ack = self.cli("ack", str(message["id"]), "--body",
                           json.dumps(body, sort_keys=True, separators=(",", ":")))
            self.assertEqual(ack["state"], "processed")
            self.assertEqual(self.cli("wait", "--scope", "scope", "--timeout", "0", code=3)["messages"], [])
            replay = self.runtime / "tmp" / "replay"
            deadline = time.monotonic() + 5
            while not replay.exists() or not replay.stat().st_size:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.05)
            repeated = json.loads(replay.read_text())
            self.assertTrue(repeated["duplicate"])
            self.assertEqual(repeated["message"], message["id"])
            service = row["create"]["identity"]["userService"]["unit"]
            props = subprocess.check_output(
                ["/usr/bin/systemctl", "--user", "show", "-p", "Delegate", "-p", "ActiveState", service],
                text=True, timeout=5,
            )
            self.assertIn("Delegate=yes", props)
            self.assertIn("ActiveState=active", props)
        finally:
            self.assertEqual(self.cli("close", dispatch)["result"], "completed")
        deadline = time.monotonic() + 5
        while subprocess.run(
            ["/usr/bin/systemctl", "--user", "is-active", "--quiet", service], timeout=5,
        ).returncode == 0:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        self.assertEqual(list(self.cwd.iterdir()), [])
        self.assertEqual(list(self.sibling.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
