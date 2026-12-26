"""Run with python3 -I peer_ssh_recovery.py /absolute/path/to/wfc-built-from-8fe5d67.

Linux only. Requires an ordinary account, OpenSSH and a working delegated bundled
workstation. The SSH client, server, keys and worker belong to this one test.
"""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess as sp
import sys
import tempfile
import time


REQUESTER, HOST = "a", "b"
REPORT = b"offline worker report\n"
WORKER = """#!/bin/sh
set -eu
printf x >> launches
test -z "${WFC_OWNER_TOKEN:-}${WFC_CONTROLLER_TOKEN:-}${WFC_STATE:-}${OPENAI_API_KEY:-}"
i=0
while [ ! -e release ]; do
    i=$((i+1))
    test "$i" -lt 600
    /usr/bin/sleep .1
done
printf 'offline worker report\\n' > "$WFC_REPORT"
"$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT"
exec /usr/bin/sleep 120
"""


class Failure(Exception):
    """Only constant labels and explicitly allowed status values may be printed."""


def check(ok, label):
    if not ok:
        raise Failure(label)


def until(predicate, label, timeout=15):
    deadline = time.monotonic() + timeout
    while True:
        value = predicate()
        if value:
            return value
        check(time.monotonic() < deadline, label)
        time.sleep(.15)


def only(rows, label):
    check(len(rows) == 1, label)
    return rows[0]


def unsent_report(messages):
    row = only(messages, "unclaimed_count")
    check(row.get("type") == "done" and row.get("state") == "unsent"
          and row.get("messageId"), "unclaimed_report_invalid")
    return row["messageId"]


def allowed(value, choices):
    return value if value in choices.split() else "unknown"


def diagnosis(row):
    create = row.get("create") or {}
    result = allowed(create.get("result"), "accepted uncertain definitely-not-sent")
    category = allowed(create.get("category"), "workstation_denied workstation_stale "
                       "workstation_path_unwritable workstation_scan_limit workstation_unsupported "
                       "workstation_task_changed workstation_unsubmitted workstation_startup_rejected "
                       "bundled_delegation_unavailable")
    worker = allowed((row.get("worker") or {}).get("state"), "running exited cancelled not_started")
    phase = allowed((create.get("unstarted") or {}).get("phase") or create.get("diagnostic"),
                    "preflight mount_not_ready mount_rejected authorization_rejected codex_exec_failed "
                    "callback_unavailable startup_aborted_before_authorization "
                    "runtime_failed_before_authorization")
    known = {"missing workstation isolation launcher /usr/bin/bwrap": "missing_bwrap",
             "mount contains a nested host mount": "nested_mount",
             "runtime did not start": "runtime_not_started"}
    if phase == "unknown":
        phase = known.get(str(create.get("diagnostic")),
                          allowed(create.get("startup"), "preflight unstarted codex-entered"))
    return f"create.result={result} create.category={category} worker.state={worker} phase={phase}"


def stop(child):
    if child and child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=4)
        except sp.TimeoutExpired:
            child.kill()
            child.wait(timeout=4)


class Fixture:
    def __init__(self, binary, root):
        self.binary, self.root = binary, root
        self.sshd = self.link = None
        self.attempted = self.closed = False
        self.env = dict(HOME=str(root), PATH="/usr/bin:/bin", LANG="C.UTF-8")
        self.host = dict(self.env, WFC_STATE=str(root / "state"),
                         WFC_WORKSTATION_CONFIG=str(root / "alloc/.wfc-policy.json"))
        for name in ("XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "WFC_BUNDLED_CGROUP_ROOT"):
            if name in os.environ:
                self.host[name] = os.environ[name]

    def run(self, *args, env=None, reject=False, timeout=12):
        result = sp.run(args, env=env or self.env, cwd=self.root, stdin=sp.DEVNULL,
                        capture_output=True, timeout=timeout)
        if reject:
            check(result.returncode > 0, "expected_rejection")
        elif result.returncode:
            if b"host_refused_or_uncertain" in result.stderr:
                raise Failure("host_refused_or_uncertain")
            raise Failure("command_failed")
        elif result.stdout:
            return json.loads(result.stdout)

    def peer(self, side, command, *args, **options):
        local = side == HOST and command in ("collect", "process")
        env = dict(self.host if local else self.env, WFC_PEER_HOME=str(self.root / side))
        return self.run(self.binary, "peer", command, *args, env=env,
                        timeout=55 if local else 12, **options)

    def local(self, *args):
        return self.run(self.binary, *args, env=self.host, timeout=35)

    def start(self, *args, **extra):
        return sp.Popen(args, env=dict(self.env, **extra), cwd=self.root,
                        stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=sp.DEVNULL)

    def setup(self, user):
        root = self.root
        for side in (REQUESTER, HOST):
            self.peer(side, "init")
        for side, remote in ((REQUESTER, HOST), (HOST, REQUESTER)):
            offer = self.peer(remote, "offer")
            path = root / "offer"
            path.write_text(offer["offer"])
            self.peer(side, "add", "other", path, "wrong", reject=True)
            self.peer(side, "add", "other", path, offer["fingerprint"])

        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        for key in ("server", "client"):
            self.run("/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", root / key)
        self.address = f"[127.0.0.1]:{port} "
        self.known = root / "known"
        self.known.write_text(self.address + (root / "server.pub").read_text())
        forced = f"WFC_PEER_HOME={root}/{HOST} WFC_PEER_ALIAS=other {self.binary} peer serve --stdio"
        (root / "keys").write_text(f'restrict,command="{forced}" ' + (root / "client.pub").read_text())
        config = root / "sshd"
        config.write_text(f"""ListenAddress 127.0.0.1
Port {port}
HostKey {root}/server
PidFile {root}/pid
AuthorizedKeysFile {root}/keys
AllowUsers {user}
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitTTY no
PermitUserRC no
PermitUserEnvironment no
DisableForwarding yes
AuthenticationMethods publickey
""")
        self.sshd = self.start("/usr/sbin/sshd", "-D", "-e", "-f", config)
        def listening():
            check(self.sshd.poll() is None, "sshd_start")
            return (root / "pid").exists()
        until(listening, "sshd_start", 5)
        (root / REQUESTER / "other.json").write_text(json.dumps(dict(
            mode="Ssh", target=f"{user}@127.0.0.1", port=port,
            known=str(self.known), identity=str(root / "client"))))

        scope = dict(project="demo", scope="demo", seat="review", role="review", generation=1)
        (root / "scope").write_text(json.dumps(scope))
        (root / "task").write_text("Run the offline recovery fixture.")
        base = root / "alloc/review"
        (root / "state").mkdir()
        paths = {key: str(base / key) for key in ("cwd", "tasks", "reports", "runtime")}
        for path in paths.values():
            Path(path).mkdir(parents=True)
        self.cwd = base / "cwd"
        program = root / "codex"
        program.write_text(WORKER)
        program.chmod(0o700)
        seat = dict(id="review", scope="demo", role="review", access="implement",
                    expiresAt=int(time.time()) + 900, codex=str(program), **paths)
        policy = dict(allocationRoot=str(base.parent), controllerState=self.host["WFC_STATE"], seats=[seat])
        Path(self.host["WFC_WORKSTATION_CONFIG"]).write_text(json.dumps(policy))
        grant = dict(scope=scope, expires=int(time.time()) + 600, reply=False, close=True,
                     ack=True, status=True)
        (root / "grant").write_text(json.dumps(grant))
        self.peer(HOST, "grant", "other", root / "grant")
        owner = self.local("acquire", "--scope", "demo", "--owner", "fixture", "--lease", "600")
        self.host["WFC_CONTROLLER_TOKEN"] = owner["token"]

    def info(self, side):
        return only(self.peer(side, "list"), "peer_count")

    def connect(self):
        self.link = self.start(self.binary, "peer", "connect", "other",
                               WFC_PEER_HOME=str(self.root / REQUESTER))

    def disconnect(self):
        check(self.link.poll() is None, "link_already_down")
        self.peer(REQUESTER, "disconnect", "other")
        self.peer(HOST, "disconnect", "other")
        self.link.wait(timeout=8)
        self.link = None
        check(not any(self.info(side)["leased"] for side in (REQUESTER, HOST)), "link_still_leased")

    def events(self, side, kind, outbound=False):
        return [r for r in self.peer(side, "wait", "other")
                if r["type"] == kind and r["out"] == outbound]

    def event(self, side, kind, outbound=False):
        def find():
            if self.link:
                error = self.info(REQUESTER)["error"]
                if self.link.poll() is not None or error == "unreachable":
                    error = allowed(error, "host_key ssh_auth session_rejected unreachable")
                    raise Failure(f"transport={error}")
            return self.events(side, kind, outbound)
        return only(until(find, f"missing_{kind}"), f"duplicate_{kind}")

    def status(self, job):
        row = only(self.local("status", "--dispatch", job["dispatch"])["dispatches"], "local_count")
        check(all(row[k] == job[k] for k in ("dispatch", "round", "attempt")), "job_changed")
        return row

    def process_once(self, side, event):
        self.peer(side, "process", "other", event)
        self.peer(side, "process", "other", event, reject=True)

    def check_busy_inbox(self, accepted, original):
        check(not self.events(HOST, "done", True), "premature_queue")
        # collect uses local wait --timeout 0. Read both ledgers once before unlocking.
        with (self.root / "state/messages.lock").open("rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            result = self.peer(HOST, "collect", "other", accepted["event"])
            queued = self.events(HOST, "done", True)
            current = unsent_report(self.status(accepted["job"])["messages"])
            check(current == original, "unclaimed_report_changed")
        if queued:
            pending = only(queued, "busy_queue_count")
            event = pending.get("event")
            check(pending.get("state") == "queued" and pending.get("job") == accepted["job"]
                  and isinstance(event, str) and event and result == [event], "busy_queue_mismatch")
            raise Failure("unclaimed_report_queued")
        check(result == [], "busy_collect_mismatch")

    def exercise(self, busy_inbox):
        args = ("dispatch", "other", "request1", self.root / "scope", self.root / "task")
        dispatch = self.peer(REQUESTER, *args)
        check(dispatch == self.peer(REQUESTER, *args), "dispatch_not_idempotent")
        self.connect()
        incoming = self.event(HOST, "dispatch")
        check(incoming["event"] == dispatch and incoming["state"] == "ready", "dispatch_not_ready")
        self.attempted = True
        self.process_once(HOST, dispatch)
        accepted = self.event(REQUESTER, "accepted")
        job = accepted["job"]
        check(accepted["event"] == self.event(HOST, "accepted", True)["event"], "accepted_changed")
        marker = self.cwd / "launches"
        until(marker.exists, "worker_not_started")
        check(not self.status(job)["messages"], "premature_completion")
        self.disconnect()
        (self.cwd / "release").touch()
        # Exercise recovery after completion. The historical collect can race
        # a new done between its nonblocking wait and its subsequent status.
        messages = until(lambda: self.status(job)["messages"], "wait_local_report")
        original = unsent_report(messages)
        if busy_inbox:
            self.check_busy_inbox(accepted, original)
        collected = until(lambda: self.peer(HOST, "collect", "other", accepted["event"]), "no_report")
        pending = self.event(HOST, "done", True)
        check(collected == [pending["event"]] and pending["state"] == "queued", "offline_done")
        check(not self.events(REQUESTER, "done"), "report_while_offline")
        message = only(self.status(job)["messages"], "message_count")
        check(message["type"] == "done" and message["state"] == "received"
              and message["messageId"] == original, "local_done")
        check(self.peer(HOST, "collect", "other", accepted["event"]) == collected,
              "collect_not_idempotent")
        snap = message["reportSnapshot"]
        digest = hashlib.sha256(REPORT).hexdigest()
        snapshot = Path(snap["path"]).resolve(strict=True)
        check(snapshot.parent == self.root / "state/workstation-reports"
              and snap["sha256"] == digest and snap["bytes"] == len(REPORT)
              and snapshot.read_bytes() == REPORT, "snapshot")

        # A changed host key must block delivery of the still-pending report.
        trusted = self.known.read_text()
        self.known.write_text(self.address + (self.root / "client.pub").read_text())
        self.peer(REQUESTER, "connect", "other", reject=True)
        check(self.info(REQUESTER)["error"] == "host_key" and not self.events(REQUESTER, "done")
              and self.event(HOST, "done", True)["state"] == "queued", "host_key_not_enforced")
        self.known.write_text(trusted)
        self.connect()
        done = self.event(REQUESTER, "done")
        action = done["action"]
        check(done["event"] == pending["event"] and done["job"] == job and action["message"] == original
              and action["report"].encode() == REPORT and action["digest"] == digest
              and action["size"] == len(REPORT), "returned_report")
        self.process_once(REQUESTER, done["event"])
        saved = only(list((self.root / REQUESTER).glob("*.md")), "saved_report_count")
        check(saved.read_bytes() == REPORT, "saved_report")
        self.disconnect()
        check(not self.events(HOST, "ack"), "premature_ack")
        ack = self.peer(REQUESTER, "ack", "other", done["event"])
        check(ack == self.peer(REQUESTER, "ack", "other", done["event"]), "ack_not_idempotent")
        check(not self.events(HOST, "ack"), "ack_while_offline")
        self.connect()
        receipt = self.event(HOST, "ack")
        check(receipt["event"] == ack and receipt["job"] == job
              and receipt["action"]["message"] == original, "wrong_ack")
        self.process_once(HOST, ack)
        processed = self.event(REQUESTER, "processed")
        check(processed["job"] == job and processed["action"]["message"] == original, "wrong_processed")
        final = only(self.status(job)["messages"], "processed_count")
        check(final["messageId"] == original and final["state"] == "processed", "local_processed")
        close = self.peer(REQUESTER, "close", "other", accepted["event"])
        check(self.event(HOST, "close")["event"] == close, "wrong_close")
        self.peer(HOST, "process", "other", close)
        check(self.event(REQUESTER, "closed")["job"] == job
              and self.event(HOST, "dispatch")["state"] == "closed", "job_not_closed")
        row = self.status(job)
        check(row["backendObservation"]["cleanup"] == "confirmed" and row["backendAlive"] is False,
              "cleanup_unconfirmed")
        self.closed = True
        check(len(self.local("status")["dispatches"]) == 1 and marker.read_bytes() == b"x", "worker_count")
        until(lambda: all(self.info(side)["pending"] == 0 for side in (REQUESTER, HOST)), "undelivered")
        self.disconnect()

    def cleanup(self):
        try:
            if self.link and self.link.poll() is None:
                self.disconnect()
        except (Failure, OSError, sp.TimeoutExpired):
            # Still close the local workstation if the transport has failed.
            pass
        finally:
            try:
                stop(self.link)
            finally:
                stop(self.sshd)
        for key in ("keys", "server", "client"):
            (self.root / key).unlink(missing_ok=True)
        if self.attempted and not self.closed:
            for row in self.local("status")["dispatches"]:
                if row["worker"]["state"] != "not_started" or (row.get("create") or {}).get("ticket"):
                    until(lambda: self.local("close", row["dispatch"])["result"] == "completed",
                          "cleanup_unconfirmed", 10)
        shutil.rmtree(self.root)


def main():
    check(sys.platform == "linux" and os.getuid() == os.geteuid() != 0, "ordinary_linux_user_required")
    check(len(sys.argv) in (2, 3) and sys.argv[2:] in ([], ["--busy-inbox"]),
          "usage: python3 -I peer_ssh_recovery.py /absolute/path/to/wfc [--busy-inbox]")
    import pwd
    account = pwd.getpwuid(os.getuid())
    home = Path(account.pw_dir).resolve(strict=True)
    check(Path(sys.argv[1]).is_absolute(), "absolute_binary_required")
    binary = Path(sys.argv[1]).resolve(strict=True)
    check(home.stat().st_uid == os.getuid() and binary.is_file() and os.access(binary, os.X_OK),
          "invalid_home_or_binary")
    check(re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]*", account.pw_name)
          and all(re.fullmatch(r"/[A-Za-z0-9_./-]+", str(p)) for p in (home, binary)), "unsafe_ssh_path")
    os.umask(0o077)
    fixture = Fixture(binary, Path(tempfile.mkdtemp(prefix="wfc-peer-", dir=home)))
    try:
        fixture.setup(account.pw_name)
        fixture.exercise(bool(sys.argv[2:]))
    except Exception:
        if fixture.attempted:
            try:
                rows = fixture.local("status")["dispatches"]
                delivery = only(fixture.events(HOST, "dispatch"), "dispatch_count")
                state = allowed(delivery["state"], "ready uncertain running closed")
                print(f"peer.dispatch={state}", diagnosis(only(rows, "local_count")), file=sys.stderr)
            except Exception:
                print("local_status_unavailable", file=sys.stderr)
        raise
    finally:
        try:
            fixture.cleanup()
        except Exception:
            print("cleanup_unconfirmed private_fixture_retained", file=sys.stderr)
            raise
    print("PASS loopback_ssh" + (" busy_inbox=verified" if sys.argv[2:] else ""),
          "disconnects=2 host_key=rejected dispatches=1 workers=1 "
          "snapshot=verified original_message=processed closed cleanup=confirmed")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        main()
    except Failure as error:
        sys.exit(f"FAIL {error}")
    except sp.TimeoutExpired:
        sys.exit("FAIL timeout")
    except Exception:
        sys.exit("FAIL fixture_environment_or_schema")
