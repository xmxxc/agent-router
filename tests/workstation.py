"""Scoped Linux startup through the public CLI. Pass --live for the user-service test."""
import hashlib
import json
import shlex
import shutil
import socket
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

ISOLATION = subprocess.run(
    ["/usr/bin/bwrap", "--unshare-user", "--unshare-net", "--ro-bind", "/", "/", "/usr/bin/true"],
    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
).returncode == 0
LOCAL_ISOLATION = unittest.skipUnless(ISOLATION, "requires Linux network namespace setup")


class Workstation(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="wfc-workstation-"))
        self.live_attempted = False
        self.addCleanup(self.clean_fixture)
        self.state = self.root / "state"
        self.allocation = self.root / "allocations"
        self.seat_dir = self.allocation / "seat-1"
        self.policy = self.allocation / ".wfc-policy.json"
        self.codex = self.root / "codex"
        self.cwd = self.seat_dir / "work"
        self.tasks = self.seat_dir / "tasks"
        self.reports = self.seat_dir / "reports"
        self.runtime = self.seat_dir / "runtime"
        self.sibling = self.root / "sibling"
        self.fake_cgroup = self.root / "fake-cgroup"
        for path in (self.state, self.allocation, self.seat_dir, self.cwd, self.tasks,
                     self.reports, self.runtime, self.sibling, self.fake_cgroup):
            path.mkdir(mode=0o700)
        self.task = self.tasks / "task.md"
        self.task.write_text("workstation fixture\n")
        self.task.chmod(0o600)
        self.report = self.reports / "report.md"
        self.codex.write_text("#!/bin/sh\nexit 97\n")
        self.codex.chmod(0o700)
        self.seat = {
            "id": "seat-1", "scope": "scope", "role": "worker",
            "access": "implement", "cwd": str(self.cwd), "tasks": str(self.tasks),
            "reports": str(self.reports), "runtime": str(self.runtime),
            "codex": str(self.codex), "expiresAt": int(time.time()) + 1800,
        }
        self.write_policy()
        self.policy.chmod(0o600)
        self.env = {
            "PATH": "/usr/bin:/bin", "HOME": str(self.root),
            "WFC_STATE": str(self.state), "WFC_WORKSTATION_CONFIG": str(self.policy),
            "WFC_BUNDLED_CGROUP_ROOT": str(self.fake_cgroup),
        }
        self.env["WFC_OWNER_TOKEN"] = self.cli(
            "owner", "acquire", "--scope", "scope", "--owner", "test",
        )["token"]

    def write_policy(self, seats=None):
        self.policy.write_text(json.dumps({
            "controllerState": str(self.state), "allocationRoot": str(self.allocation),
            "seats": [self.seat] if seats is None else seats,
        }))

    def freeze(self):
        self.seat["access"] = "review"
        self.seat["candidateSha256"] = subprocess.check_output(
            [BINARY, "--workstation-candidate-hash", self.cwd], text=True, timeout=5,
        ).strip()
        self.write_policy()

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

    @LOCAL_ISOLATION
    def test_implemented_workstation_checks_real_writes_before_delegation(self):
        row = self.refused("bundled_delegation_unavailable")
        self.assertEqual(row["workstation"]["dispatch"], row["dispatch"])
        self.assertTrue((self.runtime / "codex").is_dir())
        self.assertEqual(list(self.cwd.iterdir()), [])
        closed = self.cli("close", row["dispatch"])
        self.assertEqual(closed["worker"]["state"], "not_started")

    @LOCAL_ISOLATION
    def test_review_candidate_is_read_only(self):
        self.freeze()
        self.refused("bundled_delegation_unavailable")
        self.assertEqual(list(self.cwd.iterdir()), [])
        self.assertTrue((self.runtime / "codex").is_dir())

    def test_misconfigured_workstation_has_no_writes(self):
        self.seat["codex"] = str(self.root / "missing-codex")
        self.write_policy()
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
        self.write_policy([self.seat, other])
        self.refused("workstation_denied")

    def test_expired_workstation_cannot_prepare_the_runtime(self):
        self.seat["expiresAt"] = 1
        self.write_policy()
        self.refused("workstation_stale")
        self.assertEqual(list(self.runtime.iterdir()), [])

    @LOCAL_ISOLATION
    def test_actual_permission_failure_is_a_preflight_result(self):
        self.reports.chmod(0o500)
        try:
            self.refused("workstation_path_unwritable")
        finally:
            self.reports.chmod(0o700)
        self.assertEqual(list(self.reports.iterdir()), [])

    @LOCAL_ISOLATION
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
        row = self.refused("bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported")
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

    @unittest.skipIf(ISOLATION, "requires locally unavailable network isolation")
    def test_no_network_namespace_refuses_before_launch(self):
        self.refused("workstation_unsupported")
        self.assertEqual(list(self.runtime.iterdir()), [])

    def test_policy_cannot_grant_from_another_controller(self):
        other = self.root / "other-state"
        other.mkdir(mode=0o700)
        env = {**self.env, "WFC_STATE": str(other)}
        env.pop("WFC_OWNER_TOKEN")
        env["WFC_OWNER_TOKEN"] = self.cli(
            "owner", "acquire", "--scope", "scope", "--owner", "other", env=env,
        )["token"]
        error = self.dispatch(code=1, env=env)
        self.assertIn("different controller state", error)

    def test_policy_rewrite_does_not_move_the_allocation_to_another_state(self):
        self.refused("bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported")
        other = self.root / "other-state"
        other.mkdir(mode=0o700)
        env = {**self.env, "WFC_STATE": str(other)}
        env.pop("WFC_OWNER_TOKEN")
        env["WFC_OWNER_TOKEN"] = self.cli(
            "owner", "acquire", "--scope", "scope", "--owner", "other", env=env,
        )["token"]
        original = self.state
        self.state = other
        try:
            self.write_policy()
        finally:
            self.state = original
        error = self.dispatch(code=1, env=env)
        self.assertIn("already bound to another controller", error)

    def test_controller_does_not_follow_task_symlinks(self):
        self.task.unlink()
        self.task.symlink_to(self.sibling / "secret")
        self.refused("workstation_denied")

    def test_program_must_have_a_trusted_writer(self):
        self.codex.chmod(0o722)
        self.refused("workstation_denied")

    def test_request_recovers_original_prelaunch_reservation(self):
        category = "bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported"
        original = self.refused(category)
        dispatch = original["dispatch"]
        base = self.state / "dispatches" / dispatch
        saved = json.loads(base.with_suffix(".json").read_text())
        base.with_suffix(".json").unlink()
        saved.pop("create")
        saved["worker"] = {"state": "running"}
        saved["workerCallbackHash"] = "1" * 64
        base.with_suffix(".pending").write_text(json.dumps(saved))
        recovered = self.refused(category)
        self.assertEqual((recovered["dispatch"], recovered["attempt"]), (dispatch, original["attempt"]))

    def test_request_with_an_intent_is_not_launched_again_without_evidence(self):
        original = self.refused("bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported")
        dispatch = original["dispatch"]
        base = self.state / "dispatches" / dispatch
        saved = json.loads(base.with_suffix(".json").read_text())
        base.with_suffix(".json").unlink()
        saved.pop("create")
        saved["worker"] = {"state": "running"}
        saved["workerCallbackHash"] = "1" * 64
        base.with_suffix(".pending").write_text(json.dumps(saved))
        base.with_suffix(".workstation-intent").write_text(json.dumps({
            "dispatch": dispatch, "request": original["workstationRequest"],
            "attempt": original["attempt"], "scope": original["scope"],
        }))
        result = self.dispatch()
        self.assertEqual((result["dispatch"], result["result"]), (dispatch, "uncertain"))
        self.assertFalse((self.state / "bundled").exists())

    def test_close_archives_unused_grant_before_releasing_its_claim(self):
        row = self.refused("bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported")
        grants = self.state / "workstations"
        grants.mkdir(mode=0o700)
        claim = grants / (hashlib.sha256(b"seat-1").hexdigest() + ".json")
        claim.write_text(json.dumps(row["workstation"]))
        answer = self.cli("close", row["dispatch"])
        self.assertTrue(answer["workstationReleased"])
        self.assertFalse(claim.exists())
        held = json.loads((grants / "retired" / f"{row['dispatch']}.json").read_text())
        self.assertEqual(held["release"], "verified-unstarted")
        self.assertEqual(held["create"], row["create"])

    @LOCAL_ISOLATION
    def test_frozen_candidate_rejects_changed_contents(self):
        self.freeze()
        (self.cwd / "new").write_text("changed after freezing")
        row = self.refused("workstation_path_unwritable")
        self.assertIn("controller-frozen snapshot", row["create"]["diagnostic"])

    def clean_fixture(self):
        if self.live_attempted:
            try:
                for row in self.cli("status")["dispatches"]:
                    if row["worker"]["state"] != "not_started" or row.get("create", {}).get("ticket"):
                        self.until(lambda: self.cli("close", row["dispatch"])["result"] == "completed",
                                   timeout=8)
            except Exception as error:
                raise RuntimeError(f"unresolved fixture cleanup, state kept at {self.root}") from error
        shutil.rmtree(self.root)

    def successful_dispatch(self):
        self.live_attempted = True
        return self.dispatch()

    def until(self, predicate, timeout=5):
        deadline = time.monotonic() + timeout
        while True:
            value = predicate()
            if value:
                return value
            self.assertLess(time.monotonic(), deadline, "condition did not settle")
            time.sleep(0.05)

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_implementation_network_git_and_revocation(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        git = self.root / "git"
        gitdir = git / "worktrees" / "seat-1"
        gitdir.mkdir(parents=True, mode=0o700)
        git.chmod(0o700)
        (git / "objects").mkdir(mode=0o700)
        (gitdir / "commondir").write_text("../..\n")
        (self.cwd / ".git").write_text(f"gitdir: {gitdir}\n")
        self.seat["gitRead"] = str(git)
        self.write_policy()
        with socket.socket(socket.AF_INET) as tcp, socket.socket(socket.AF_UNIX) as abstract:
            tcp.bind(("127.0.0.1", 0))
            tcp.listen()
            abstract_name = "wfc-fixture-" + self.root.name
            abstract.bind("\0" + abstract_name)
            abstract.listen()
            probe = f"""
import socket
for family, endpoint in [(socket.AF_INET, ("127.0.0.1", {tcp.getsockname()[1]})),
                         (socket.AF_UNIX, "\\0" + {abstract_name!r})]:
    with socket.socket(family) as sock:
        sock.settimeout(1)
        try:
            sock.connect(endpoint)
        except OSError:
            continue
        raise SystemExit("escaped network namespace")
"""
            self.codex.write_text(f"""#!/bin/sh
set -eu
/usr/bin/python3 -c {shlex.quote(probe)}
printf 'implementation\n' > "$PWD/result"
printf 'run\n' > "$TMPDIR/result"
if touch {shlex.quote(str(self.sibling / "escaped"))} 2>/dev/null; then exit 81; fi
if touch {shlex.quote(str(git / "objects" / "escaped"))} 2>/dev/null; then exit 82; fi
if printf break > "$PWD/.git" 2>/dev/null; then exit 83; fi
printf ready > "$TMPDIR/ready"
for tick in $(/usr/bin/seq 1 300); do
  printf tick >> "$TMPDIR/live"
  /usr/bin/sleep 0.1
done
""")
            row = self.successful_dispatch()
            dispatch = row["dispatch"]
            try:
                self.assertEqual(row["create"]["startup"], "codex-entered")
                self.until(lambda: (self.runtime / "tmp" / "ready").exists())
                self.assertEqual((self.cwd / "result").read_text(), "implementation\n")
                self.assertEqual((self.runtime / "tmp" / "result").read_text(), "run\n")
                self.assertFalse((self.sibling / "escaped").exists())
                self.assertFalse((git / "objects" / "escaped").exists())
                self.write_policy([])
                service = row["create"]["identity"]["userService"]["unit"]
                self.until(lambda: subprocess.run(
                    ["/usr/bin/systemctl", "--user", "is-active", "--quiet", service], timeout=5,
                ).returncode != 0)
                stopped = (self.runtime / "tmp" / "live").stat().st_size
                time.sleep(0.2)
                self.assertEqual((self.runtime / "tmp" / "live").stat().st_size, stopped)
                queried, = self.cli("status", "--dispatch", dispatch)["dispatches"]
                self.assertEqual(queried["backendObservation"]["category"], "workstation_revoked")
                self.cli("nudge", dispatch, "--text", "denied after revocation", code=1)
            finally:
                self.assertEqual(self.cli("close", dispatch)["result"], "completed")

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_exec_failure_retains_original_audit(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        self.codex.write_text("#!/run/wfc/nonexistent-interpreter\n")
        self.live_attempted = True
        diagnostic = self.dispatch(code=1)
        self.assertIn("codex_exec_failed", diagnostic)
        row, = self.cli("status")["dispatches"]
        self.assertEqual(row["create"]["startup"], "unstarted")
        self.assertEqual(row["worker"]["state"], "not_started")
        self.assertEqual(self.dispatch()["dispatch"], row["dispatch"])

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_review_receipt_once_and_cleanup(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        self.freeze()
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
    "$WFC_BIN" done --report="$WFC_REPORT" --attempt="$WFC_ATTEMPT" >"$TMPDIR/replay"
    exec /usr/bin/sleep 30
  fi
  /usr/bin/sleep 1
done
exit 94
""")
        row = self.successful_dispatch()
        dispatch = row["dispatch"]
        try:
            message, = self.cli("wait", "--scope", "scope", "--timeout", "10")["messages"]
            self.assertEqual((message["type"], message["dispatch"]), ("done", dispatch))
            self.assertIsInstance(message["id"], int)
            fields = ("attempt", "dirty", "head", "report", "reportSnapshot", "role", "round", "scope")
            body = {key: message[key] for key in fields}
            ack = self.cli("ack", message["messageId"], "--body",
                           json.dumps(body, sort_keys=True, ensure_ascii=False))
            self.assertEqual(ack["state"], "processed")
            saved = Path(message["reportSnapshot"]["path"])
            self.assertEqual(saved.read_text(), "receipt fixture\n")
            self.report.write_text("changed after ACK\n")
            self.assertEqual(saved.read_text(), "receipt fixture\n")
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
