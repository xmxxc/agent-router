"""Scoped Linux startup through the public CLI. Pass --live for the user-service test."""
import hashlib
import json
import resource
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

def bwrap_available(*namespaces):
    try:
        return subprocess.run(
            ["/usr/bin/bwrap", "--unshare-user", *namespaces, "--ro-bind", "/", "/", "/usr/bin/true"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
        ).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


ISOLATION = bwrap_available("--unshare-net")
LOCAL_ISOLATION = unittest.skipUnless(ISOLATION, "requires Linux network namespace setup")
LOCAL_MOUNTS = unittest.skipUnless(
    bwrap_available("--unshare-pid", "--unshare-ipc", "--proc", "/proc"),
    "requires Linux mount and PID namespace setup",
)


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

    def cli(self, *args, code=0, env=None, request=None):
        result = subprocess.run(
            [BINARY, *args], cwd=self.root, env=self.env if env is None else env,
            capture_output=True, text=True, timeout=35, input=request,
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
        outcome = self.dispatch(report, cwd, code=1)
        self.assertEqual(outcome["result"], "definitely-not-sent")
        self.assertEqual(outcome["create"]["category"], category)
        self.assertTrue(outcome["diagnostic"])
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
        self.assertFalse((self.allocation / ".wfc-controller.json").exists())

    @LOCAL_ISOLATION
    def test_actual_permission_failure_is_a_preflight_result(self):
        self.reports.chmod(0o500)
        try:
            row = self.refused("workstation_path_unwritable")
            self.assertEqual(row["create"]["startup"], "preflight")
            self.assertIn("create a temporary file", row["create"]["diagnostic"])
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
        self.assertIn("default sandbox options", error["diagnostic"])
        row, = self.cli("status")["dispatches"]
        self.assertEqual(row["create"]["category"], "workstation_unsupported")
        self.assertEqual(row["worker"]["state"], "not_started")

    def test_replay_returns_first_launch_after_the_record_advances(self):
        original = self.refused("bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported")
        dispatch, attempt = original["dispatch"], original["attempt"]
        path = self.state / "dispatches" / f"{dispatch}.json"
        original["create"]["result"] = "accepted"
        original["worker"] = {"state": "running"}
        original["executionId"] = attempt
        original["hostSession"] = "11111111-1111-4111-8111-111111111111"
        original["audit"] = [{"operation": "launch", "attempt": attempt}]
        original["rounds"] = [{"attempt": attempt, "round": 1}]
        original["workstationInitial"] = {name: original.get(name) for name in (
            "attempt", "round", "task", "report", "create", "worker", "backendHandle",
            "executionId", "audit", "rounds", "hostSession",
        )}
        updated = {**original, "round": 2, "attempt": "a-" + "b" * 32, "report": str(self.reports / "new.md"),
                   "executionId": "a-" + "b" * 32,
                   "hostSession": "22222222-2222-4222-8222-222222222222",
                   "audit": [{"operation": "resume", "attempt": "a-" + "b" * 32}],
                   "rounds": [{"attempt": "a-" + "b" * 32, "round": 2}],
                   "create": {"result": "uncertain", "attempt": "a-" + "b" * 32}}
        path.write_text(json.dumps(updated))
        replay = self.dispatch()
        self.assertEqual((replay["dispatch"], replay["attempt"], replay["round"], replay["result"],
                          replay["duplicate"]), (dispatch, attempt, 1, "accepted", True))
        self.assertEqual(replay["report"], str(self.report))
        for name in ("executionId", "audit", "rounds", "hostSession"):
            self.assertEqual(replay[name], original[name])
        self.assertEqual(json.loads(path.read_text())["attempt"], updated["attempt"])

        # Prior versions did not record the original session in the snapshot.
        updated["workstationInitial"].pop("hostSession")
        path.write_text(json.dumps(updated))
        legacy_replay = self.dispatch()
        self.assertNotIn("hostSession", legacy_replay)
        current, = self.cli("status", "--dispatch", dispatch)["dispatches"]
        self.assertEqual(current["attempt"], updated["attempt"])
        self.assertEqual(current["hostSession"], updated["hostSession"])

    def test_close_of_unresolved_resume_uses_its_own_audit(self):
        _, original, base = self.initial_pending()
        dispatch = original["dispatch"]
        intent = base.with_suffix(".workstation-intent")
        intent.write_text(json.dumps({
            "dispatch": dispatch, "request": original["workstationRequest"],
            "attempt": original["attempt"], "scope": original["scope"],
        }))
        old_intent = intent.read_bytes()
        path = base.with_suffix(".json")
        resumed = json.loads(base.with_suffix(".pending").read_text())
        base.with_suffix(".pending").unlink()
        attempt = "a-" + "b" * 32
        resumed.update(attempt=attempt, executionId=attempt,
                       create={"result": "uncertain", "attempt": attempt},
                       audit=[{"id": 8, "operation": "resume", "attempt": attempt,
                               "round": resumed["round"], "result": "uncertain"}])
        path.write_text(json.dumps(resumed))
        before = path.read_bytes()

        self.assertIn("resume audit 8 is unresolved", self.cli("close", dispatch, code=1))
        self.assertEqual(intent.read_bytes(), old_intent)
        intent.unlink()
        self.assertIn("resume audit 8 is unresolved", self.cli("close", dispatch, code=1))
        self.assertEqual(path.read_bytes(), before)
        self.assertFalse(intent.exists())

        # With no saved audit, the backend must report uncertainty for the
        # replacement. A still-present round-one intent doesn't belong to it.
        intent.write_bytes(old_intent)
        resumed.pop("audit")
        path.write_text(json.dumps(resumed))
        before = path.read_bytes()
        result = self.cli("close", dispatch)
        self.assertEqual((result["result"], result["attempt"]), ("uncertain", attempt))
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(intent.read_bytes(), old_intent)
        self.assertFalse((self.state / "bundled").exists())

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
        published = path.read_bytes()
        replay = self.dispatch(code=1)
        self.assertEqual(replay["create"], create)
        self.assertTrue(replay["duplicate"])
        self.assertEqual(path.read_bytes(), published)
        self.assertFalse((self.state / "bundled").exists())

    @unittest.skipIf(ISOLATION, "requires locally unavailable network isolation")
    def test_no_network_namespace_refuses_before_launch(self):
        self.refused("workstation_unsupported")
        self.assertEqual(list(self.runtime.iterdir()), [])

    @LOCAL_MOUNTS
    def test_allocation_cannot_cover_controller_state_through_a_bind_alias(self):
        actual_state = self.cwd / "controller"
        self.state.rename(actual_state)
        self.state.mkdir(mode=0o700)
        result = subprocess.run(
            ["/usr/bin/bwrap", "--unshare-user", "--ro-bind", "/", "/",
             "--bind", self.root, self.root, "--bind", actual_state, self.state,
             "--chdir", self.root, BINARY, "dispatch", "--host", "codex", "--backend", "bundled",
             "--task", self.task, "--cwd", self.cwd, "--report", self.report,
             "--scope", "scope", "--role", "worker"],
            env=self.env, capture_output=True, text=True, timeout=12,
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        reply = json.loads(result.stdout)
        self.assertEqual(reply["create"]["category"], "workstation_denied")
        self.assertIn("allocation backing overlaps controller state", reply["diagnostic"])
        self.assertFalse((self.allocation / ".wfc-controller.json").exists())

    def test_policy_cannot_grant_from_another_controller(self):
        other = self.root / "other-state"
        other.mkdir(mode=0o700)
        env = {**self.env, "WFC_STATE": str(other)}
        env.pop("WFC_OWNER_TOKEN")
        env["WFC_OWNER_TOKEN"] = self.cli(
            "owner", "acquire", "--scope", "scope", "--owner", "other", env=env,
        )["token"]
        error = self.dispatch(code=1, env=env)
        self.assertIn("different controller state", error["diagnostic"])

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
        self.assertIn("already bound to another controller", error["diagnostic"])

    def test_controller_does_not_follow_task_symlinks(self):
        self.task.unlink()
        self.task.symlink_to(self.sibling / "secret")
        self.refused("workstation_denied")

    @LOCAL_MOUNTS
    def test_codex_tool_bind_source_must_be_outside_writable_allocation(self):
        inside = self.cwd / "tool"
        outside = self.sibling / "tool"
        for path in (inside, outside):
            shutil.copy2(self.codex, path)

        def preflight(source):
            result = subprocess.run(
                ["/usr/bin/bwrap", "--unshare-user", "--ro-bind", "/", "/",
                 "--bind", self.root, self.root, "--ro-bind", source, self.codex,
                 "--chdir", self.root, BINARY, "dispatch", "--host", "codex",
                 "--task", self.task, "--cwd", self.cwd, "--report", self.report,
                 "--scope", "scope", "--role", "worker"],
                env=self.env, capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(result.returncode, 1, (result.stdout, result.stderr))
            return json.loads(result.stdout)

        rejected = preflight(inside)
        self.assertEqual(rejected["create"]["category"], "workstation_denied")
        self.assertIn("verify trusted workstation tool source", rejected["diagnostic"])
        self.assertIn("mount would expose controller or allocation state", rejected["diagnostic"])
        allowed = preflight(outside)
        self.assertIn(allowed["create"]["category"], ("workstation_unsupported", "bundled_delegation_unavailable"))
        self.assertNotIn("trusted workstation tool source", allowed["diagnostic"])
        self.assertFalse((self.state / "bundled").exists())

    def test_program_must_have_a_trusted_writer(self):
        self.codex.chmod(0o722)
        self.refused("workstation_denied")

    def initial_pending(self, *, keep_preflight=False):
        category = "bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported"
        original = self.refused(category)
        dispatch = original["dispatch"]
        base = self.state / "dispatches" / dispatch
        saved = json.loads(base.with_suffix(".json").read_text())
        if not keep_preflight:
            base.with_suffix(".json").unlink()
        saved.pop("create")
        saved["worker"] = {"state": "running"}
        saved["workerCallbackHash"] = "1" * 64
        base.with_suffix(".pending").write_text(json.dumps(saved))
        return category, original, base

    def test_request_recovers_original_prelaunch_reservation(self):
        category, original, base = self.initial_pending()
        pending = base.with_suffix(".pending").read_bytes()
        recovered = self.dispatch(code=1)
        self.assertEqual(recovered["create"]["category"], category)
        self.assertEqual((recovered["dispatch"], recovered["attempt"]),
                         (original["dispatch"], original["attempt"]))
        self.assertEqual(base.with_suffix(".pending").read_bytes(), pending)

    def test_pending_task_binding_survives_old_preflight_record(self):
        _, original, base = self.initial_pending(keep_preflight=True)
        pending = base.with_suffix(".pending")
        published = base.with_suffix(".json")
        before = pending.read_bytes()
        old_preflight = published.read_bytes()
        self.task.write_text("replacement after reservation\n")

        result = self.dispatch(code=1)
        self.assertEqual(result["create"]["category"], "workstation_task_changed")
        self.assertEqual(result["dispatch"], original["dispatch"])
        self.assertEqual(result["attempt"], original["attempt"])
        self.assertEqual(pending.read_bytes(), before)
        self.assertEqual(published.read_bytes(), old_preflight)
        self.assertFalse((self.state / "bundled").exists())
        closed = self.cli("close", original["dispatch"])
        self.assertEqual(closed["result"], "completed")
        replay = self.dispatch(code=1)
        self.assertTrue(replay["workstationRetired"])
        self.assertEqual(replay["create"]["category"], "workstation_unsubmitted")

    def test_preflight_recovery_refuses_special_pending_records(self):
        _, _, base = self.initial_pending(keep_preflight=True)
        pending = base.with_suffix(".pending")
        published = base.with_suffix(".json")
        before = published.read_bytes()
        pending.unlink()
        os.mkfifo(pending)
        error = self.dispatch(code=1)
        self.assertIn("expected a regular reservation", error)
        self.assertEqual(published.read_bytes(), before)
        self.assertFalse((self.state / "bundled").exists())

    def test_claim_scan_refuses_special_or_oversized_records(self):
        grants = self.state / "workstations"
        grants.mkdir(mode=0o700)
        claim = grants / "damaged.json"
        os.mkfifo(claim)
        self.assertIn("expected an unaliased regular file", self.dispatch(code=1))
        claim.unlink()
        with claim.open("wb") as file:
            file.truncate(1024 * 1024 + 1)
        self.assertIn("exceeds its size limit", self.dispatch(code=1))
        self.assertFalse((self.state / "bundled").exists())

    def test_pending_request_cannot_replace_original_task_contents(self):
        _, original, base = self.initial_pending()
        before = base.with_suffix(".pending").read_bytes()
        self.task.write_text("replacement content at original path\n")
        result = self.dispatch(code=1)
        self.assertEqual(result["create"]["category"], "workstation_task_changed")
        self.assertEqual(base.with_suffix(".pending").read_bytes(), before)
        self.assertEqual(result["dispatch"], original["dispatch"])
        self.assertFalse((self.state / "bundled").exists())

    def test_original_expired_pending_can_retire_without_rebinding(self):
        _, original, base = self.initial_pending()
        prior = base.with_suffix(".pending").read_bytes()
        self.seat["expiresAt"] = 1
        self.write_policy()
        denied = self.dispatch(code=1)
        self.assertEqual(denied["create"]["category"], "workstation_stale")
        self.assertEqual(base.with_suffix(".pending").read_bytes(), prior)
        self.assertEqual(self.cli("close", original["dispatch"])["result"], "completed")
        self.seat["expiresAt"] = int(time.time()) + 1800
        self.write_policy()
        replay = self.dispatch(code=1)
        self.assertEqual(replay["dispatch"], original["dispatch"])
        self.assertTrue(replay["workstationRetired"])
        self.assertEqual(replay["create"]["category"], "workstation_unsubmitted")

    def test_original_pending_can_retire_after_owner_takeover(self):
        _, original, base = self.initial_pending()
        grants = self.state / "workstations"
        grants.mkdir(mode=0o700)
        claim = grants / (hashlib.sha256(b"seat-1").hexdigest() + ".json")
        claim.write_text(json.dumps(original["workstation"]))
        new = self.cli("owner", "takeover", "--scope", "scope", "--owner", "successor")
        dispatch = original["dispatch"]
        self.cli("close", dispatch, code=1)
        self.env["WFC_OWNER_TOKEN"] = new["token"]
        closed = self.cli("close", dispatch)
        self.assertTrue(closed["workstationReleased"])
        self.assertFalse(claim.exists())
        self.assertFalse(base.with_suffix(".pending").exists())
        self.assertFalse(base.with_suffix(".workstation-intent").exists())
        replay = self.dispatch(code=1)
        self.assertEqual((replay["dispatch"], replay["attempt"], replay["result"], replay["duplicate"]),
                         (dispatch, original["attempt"], "definitely-not-sent", True))
        self.assertTrue(replay["workstationRetired"])

    def test_request_with_an_intent_is_not_launched_again_without_evidence(self):
        _, original, base = self.initial_pending()
        dispatch = original["dispatch"]
        base.with_suffix(".workstation-intent").write_text(json.dumps({
            "dispatch": dispatch, "request": original["workstationRequest"],
            "attempt": original["attempt"], "scope": original["scope"],
        }))
        result = self.dispatch(code=1)
        self.assertTrue(result["duplicate"])
        self.assertEqual((result["dispatch"], result["result"]), (dispatch, "uncertain"))
        self.assertEqual(result["worker"]["state"], "unknown")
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
        replay = self.dispatch(code=1)
        self.assertEqual(replay["create"], row["create"])
        self.assertTrue(replay["workstationRetired"])
        self.assertTrue(self.cli("close", row["dispatch"])["workstationReleased"])
        self.assertEqual(held["create"], row["create"])

    @LOCAL_ISOLATION
    def test_frozen_candidate_rejects_changed_contents(self):
        self.freeze()
        (self.cwd / "new").write_text("changed after freezing")
        row = self.refused("workstation_path_unwritable")
        self.assertIn("controller-frozen snapshot", row["create"]["diagnostic"])

    def linked_worktree(self):
        repo = self.root / "source-repo"
        env = {"PATH": "/usr/bin:/bin", "HOME": str(self.root), "GIT_CONFIG_NOSYSTEM": "1"}

        def git(*args):
            return subprocess.check_output(["/usr/bin/git", *args], env=env, text=True, timeout=8, umask=0o077).strip()

        git("init", "-q", str(repo))
        (repo / "tracked").write_text("tracked from a real linked worktree\n")
        git("-C", repo, "add", "tracked")
        git("-C", repo, "-c", "user.name=Fixture", "-c", "user.email=fixture@invalid",
            "commit", "-qm", "workstation fixture")
        git("-C", repo, "worktree", "add", "--quiet", "--detach", self.cwd, "HEAD")
        self.seat["gitRead"] = str(repo / ".git")
        self.write_policy()
        return repo / ".git", git("-C", repo, "rev-parse", "HEAD")

    def mounted_stage(self, row, overlay=None, nested=None, nofile=None):
        # Exercise the trusted stage's mount checks only. The scoped program
        # is never executed, and its host network namespace is unnecessary.
        args = ["/usr/bin/bwrap", "--unshare-user", "--unshare-pid", "--unshare-ipc",
                "--cap-drop", "ALL", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]
        for path in ("/usr", "/bin", "/sbin", "/lib", "/lib64"):
            args.extend(("--ro-bind-try", path, path))
        for path in (self.reports, self.runtime):
            args.extend(("--bind", path, path))
        readonly = self.seat["access"] == "review"
        args.extend(("--ro-bind" if readonly else "--bind", self.cwd, self.cwd))
        if not readonly:
            args.extend(("--ro-bind", overlay or self.cwd / ".git", self.cwd / ".git"))
        if nested:
            args.extend(("--ro-bind", nested, self.cwd / "tracked"))
        git = Path(self.seat["gitRead"])
        args.extend(("--ro-bind", self.tasks, self.tasks, "--ro-bind", git, git,
                     "--ro-bind", BINARY, "/run/wfc/wfc", "--ro-bind", self.codex, "/run/wfc/codex",
                     "--chdir", self.cwd, "/run/wfc/wfc", "--workstation-stage",
                     json.dumps(row["workstation"]), json.dumps(row["workstationTask"])))
        def limit_descriptors():
            soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
            limit = nofile if soft == resource.RLIM_INFINITY else min(soft, nofile)
            resource.setrlimit(resource.RLIMIT_NOFILE, (limit, hard))

        result = subprocess.run(args, capture_output=True, text=True, timeout=12,
                                preexec_fn=limit_descriptors if nofile is not None else None)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    @LOCAL_MOUNTS
    def test_linked_worktree_stage_allows_only_the_original_readonly_git_overlay(self):
        self.linked_worktree()
        reply = self.dispatch(code=1)
        self.assertIn(reply["create"]["category"], ("workstation_unsupported", "bundled_delegation_unavailable"))
        self.assertEqual(self.mounted_stage(reply), {"ok": True})
        replacement = self.sibling / "git-pointer"
        replacement.write_bytes((self.cwd / ".git").read_bytes())
        self.assertIn("does not match", self.mounted_stage(reply, overlay=replacement)["error"])
        self.assertIn("cross-device", self.mounted_stage(reply, nested=replacement)["error"].lower())
        os.mkfifo(self.cwd / "ipc")
        self.assertIn("unsupported workstation file type", self.mounted_stage(reply)["error"])

    @LOCAL_MOUNTS
    def test_mount_stage_scans_wide_tree_with_service_descriptor_limit(self):
        self.linked_worktree()
        for index in range(1400):
            child = self.cwd / f"directory-{index}"
            child.mkdir()
            (child / "leaf").mkdir()
        reply = self.dispatch(code=1)
        self.assertIn(reply["create"]["category"], ("workstation_unsupported", "bundled_delegation_unavailable"))
        self.assertEqual(self.mounted_stage(reply, nofile=1024), {"ok": True})

    @LOCAL_MOUNTS
    def test_review_linked_worktree_hash_uses_its_readonly_candidate_mount(self):
        self.linked_worktree()
        self.freeze()
        reply = self.refused("bundled_delegation_unavailable" if ISOLATION else "workstation_unsupported")
        self.assertEqual(self.mounted_stage(reply), {"ok": True})
        self.assertEqual(sorted(path.name for path in self.cwd.iterdir()), [".git", "tracked"])

    @LOCAL_MOUNTS
    def test_linked_review_tree_depth_limit_rejects_before_launch(self):
        self.linked_worktree()
        self.freeze()
        path = self.tasks
        for _ in range(65):
            path /= "nested"
            path.mkdir()
        row = self.refused("workstation_scan_limit" if ISOLATION else "workstation_unsupported")
        self.assertEqual(row["create"]["startup"], "preflight")
        if ISOLATION:
            self.assertIn("nested too deeply", row["create"]["diagnostic"])
        answer = self.mounted_stage(row)
        self.assertEqual(answer.get("category"), "workstation_scan_limit", answer)
        self.assertIn("nested too deeply", answer["error"])
        self.assertFalse(self.report.exists())
        self.assertEqual(list(self.runtime.iterdir()), [])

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
    def test_live_removed_checkout_of_closed_seat_allows_disjoint_dispatch(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        self.codex.write_text("#!/bin/sh\nexec /usr/bin/sleep 30\n")
        first = self.successful_dispatch()
        self.until(lambda: self.cli("close", first["dispatch"])["result"] == "completed")
        shutil.rmtree(self.cwd)

        second = {**self.seat, "id": "seat-2"}
        new_root = self.allocation / second["id"]
        new_root.mkdir(mode=0o700)
        for key in ("cwd", "tasks", "reports", "runtime"):
            path = new_root / key
            path.mkdir(mode=0o700)
            second[key] = str(path)
        new_task = Path(second["tasks"]) / "task.md"
        new_task.write_text("a disjoint workstation\n")
        new_task.chmod(0o600)
        new_report = Path(second["reports"]) / "report.md"
        self.write_policy([second])
        row = self.cli(
            "dispatch", "--host", "codex", "--task", new_task, "--cwd", second["cwd"],
            "--report", new_report, "--scope", "scope", "--role", "worker",
        )
        self.assertEqual(row["create"]["startup"], "codex-entered", row["create"])
        self.assertNotEqual(row["dispatch"], first["dispatch"])

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_managed_wrapped_reply_and_revoked_resize(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        composer = self.tasks / "composer.py"
        shutil.copyfile(Path(__file__).with_name("bundled_composer.py"), composer)
        composer.chmod(0o600)
        self.codex.write_text(f"#!/bin/sh\nexec /usr/bin/python3 {shlex.quote(str(composer))} --worker reply\n")
        row = self.successful_dispatch()
        dispatch = row["dispatch"]
        entered = self.cwd / "entered.json"
        size = self.cwd / "size.json"
        ticket = row["create"]["ticket"]

        def terminal(op, **fields):
            request = json.dumps({"op": op, "ticket": ticket, **fields})
            return self.cli("--bundled", self.state, request=request)

        self.assertEqual(terminal("resize", cols=64, rows=22)["result"], "accepted")
        self.until(lambda: size.is_file() and json.loads(size.read_text()) == [64, 22])
        (self.cwd / "start").touch()
        callback_file = self.cwd / "callback.json"
        self.until(callback_file.is_file)
        question = json.loads(callback_file.read_text())["message"]
        lines = ["请检查 café 和 naïve résumé，再回报。"] * 7
        reply = self.cli("reply", str(question), "\n".join(lines))
        self.assertEqual(reply["replied"], question)
        self.assertEqual(json.loads(entered.read_text()),
                         [f"[router] Answer to question {question}: " + " ".join(lines)])
        before = terminal("read")
        self.assertEqual(before["last_input"], 2)
        self.assertEqual((before["data"]["cols"], before["data"]["rows"]), (64, 22))
        self.until(lambda: json.loads(size.read_text()) == [64, 22])

        self.write_policy([])
        rejected = terminal("resize", cols=85, rows=24)
        self.assertNotEqual(rejected["result"], "accepted", rejected)
        self.until(lambda: self.cli("close", dispatch)["result"] == "completed")
        self.assertEqual(json.loads(size.read_text()), [64, 22])
        self.assertEqual(len(json.loads(entered.read_text())), 1)

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_implementation_network_git_and_revocation(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        git, head = self.linked_worktree()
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
test "$(GIT_OPTIONAL_LOCKS=0 /usr/bin/git rev-parse --verify HEAD)" = {shlex.quote(head)}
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

    def live_writer(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        self.codex.write_text("""#!/bin/sh
set -eu
for tick in $(/usr/bin/seq 1 300); do
    printf tick >> "$TMPDIR/ticks"
    /usr/bin/sleep 0.1
done
""")
        row = self.successful_dispatch()
        self.until(lambda: (self.runtime / "tmp" / "ticks").exists())
        return row

    def verify_writer_revoked(self, row):
        service = row["create"]["identity"]["userService"]["unit"]
        self.until(lambda: subprocess.run(
            ["/usr/bin/systemctl", "--user", "is-active", "--quiet", service], timeout=5,
        ).returncode != 0)
        ticks = self.runtime / "tmp" / "ticks"
        size = ticks.stat().st_size
        time.sleep(0.2)
        self.assertEqual(ticks.stat().st_size, size)
        observed, = self.cli("status", "--dispatch", row["dispatch"])["dispatches"]
        self.assertEqual(observed["backendObservation"]["category"], "workstation_revoked")
        self.assertFalse(any(message["type"] == "nudge" for message in observed["messages"]))

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_owner_takeover_revokes_writer_and_rejects_old_owner_nudge(self):
        row = self.live_writer()
        owner = self.cli("owner", "takeover", "--scope", "scope", "--owner", "successor")
        error = self.cli("nudge", row["dispatch"], "--text", "stale controller cannot send", code=1)
        self.assertIn("stale_controller_owner", str(error))
        self.env["WFC_OWNER_TOKEN"] = owner["token"]
        self.verify_writer_revoked(row)
        self.assertEqual(self.cli("close", row["dispatch"])["result"], "completed")

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_owner_expiry_revokes_writer_while_policy_remains_present(self):
        row = self.live_writer()
        self.cli("owner", "renew", "--scope", "scope", "--lease", "0.25")
        self.verify_writer_revoked(row)
        self.assertTrue(self.policy.exists())
        error = self.cli("nudge", row["dispatch"], "--text", "expired controller cannot send", code=1)
        self.assertIn("stale_controller_owner", str(error))
        owner = self.cli("owner", "takeover", "--scope", "scope", "--owner", "successor")
        self.env["WFC_OWNER_TOKEN"] = owner["token"]
        self.assertEqual(self.cli("close", row["dispatch"])["result"], "completed")

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_exec_failure_retains_original_audit(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        self.codex.write_text("#!/run/wfc/nonexistent-interpreter\n")
        self.live_attempted = True
        diagnostic = self.dispatch(code=1)
        self.assertIn("codex_exec_failed", diagnostic["diagnostic"])
        row, = self.cli("status")["dispatches"]
        self.assertEqual(row["create"]["startup"], "unstarted")
        self.assertEqual(row["worker"]["state"], "not_started")
        replay = self.dispatch(code=1)
        self.assertEqual((replay["dispatch"], replay["result"], replay["duplicate"]),
                         (row["dispatch"], "definitely-not-sent", True))

    @unittest.skipUnless(LIVE, "requires the authorized Linux user systemd manager")
    def test_live_review_receipt_once_and_cleanup(self):
        self.env.pop("WFC_BUNDLED_CGROUP_ROOT")
        self.linked_worktree()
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
"$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT" >"$TMPDIR/receipt"
"$WFC_BIN" done --report="$WFC_REPORT" --attempt="$WFC_ATTEMPT" >"$TMPDIR/replay"
exec /usr/bin/sleep 30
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
        self.assertEqual(sorted(path.name for path in self.cwd.iterdir()), [".git", "tracked"])
        self.assertEqual(list(self.sibling.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
