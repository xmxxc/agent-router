"""Local ordinary-user integration, real OpenSSH and mutual TLS, no worker credentials."""
import getpass
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess as sp
import sys
import tempfile
import time
import unittest

BIN = str(Path(sys.argv.pop(1)).resolve())


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Peer(unittest.TestCase):
    def cli(self, side, *args, fail=False, background=False):
        cmd = [BIN, "peer", *args]
        env = dict(os.environ, WFC_PEER_HOME=str(self.root / side))
        if background:
            return self.start(cmd, env)
        ret = sp.run(cmd, env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(ret.returncode != 0, fail, (args[0], ret.stderr))
        if not fail and ret.stdout:
            return json.loads(ret.stdout)

    def start(self, cmd, env=None):
        p = sp.Popen(cmd, env=env, stdin=sp.DEVNULL)
        def stop():
            if p.poll() is None:
                p.terminate()
            p.wait(timeout=5)
        self.addCleanup(stop)
        time.sleep(.2)
        self.assertIsNone(p.poll(), cmd[0])
        return p

    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir=Path.home())
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for side in "ab":
            self.cli(side, "init")
        for side, remote in ("ab", "ba"):
            offer = self.cli(remote, "offer")
            f = self.root / "offer"
            f.write_text(offer["offer"])
            self.cli(side, "add", "other", f, "wrong", fail=True)
            self.cli(side, "add", "other", f, offer["fingerprint"])
            self.cli(side, "add", "other", f, offer["fingerprint"], fail=True)

    def route(self, side, **config):
        (self.root / side / "other.json").write_text(json.dumps(config))

    def until(self, side, state, count=1):
        for _ in range(100):
            rows = self.cli(side, "status", "other")
            if sum(r["state"] == state for r in rows) >= count:
                return rows
            time.sleep(.1)
        self.fail((side, state, rows, self.cli(side, "list")))

    def exchange(self):
        for side in "ab":
            self.cli(side, "probe", "other")
        for side in "ab":
            self.until(side, "peerReceived")
            self.until(side, "probe")
        self.cli("a", "disconnect", "other")

    def dispatch(self):
        scope = dict(project="demo", scope="demo", seat="review", role="review", generation=1)
        (self.root/"scope").write_text(json.dumps(scope))
        (self.root/"task").write_text("Untrusted task 测试")
        args = ("dispatch", "other", "request1", self.root/"scope", self.root/"task")
        event = self.cli("a", *args)
        self.assertEqual(event, self.cli("a", *args))
        (self.root/"task").write_text("conflict")
        self.cli("a", *args, fail=True)
        return event, scope

    def test_grant(self):
        event, scope = self.dispatch()
        cfg = self.tls()
        self.route("a", mode="Wss", tls=cfg("a","b"))
        self.route("b", mode="Wss", tls=cfg("b","a"))
        self.cli("b","listen","other",background=True)
        self.cli("a","connect","other",fail=True)
        self.assertEqual(self.cli("b","status","other"), [])
        grant = dict(scope=scope, expires=int(time.time())+300, reply=False,
                     close=False, ack=True, status=True)
        path = self.root/"grant"
        path.write_text(json.dumps(grant))
        self.cli("b","grant","other",path)
        self.cli("a","connect","other",background=True)
        self.until("b","ready")
        self.until("a","peerReceived")
        self.cli("b","revoke","other")
        self.cli("b","process","other",event,fail=True)
        self.until("b","retired")

    def test_rotation(self):
        r = self.cli("a", "rotate")
        path = self.root/"rotation"
        path.write_text(r["rotation"])
        self.cli("b","update","other",path,r["fingerprint"])
        self.cli("b","update","other",path,r["fingerprint"],fail=True)
        event = self.cli("a","probe","other")
        self.cli("a","cancel","other", event)
        self.until("a","cancelled")

    def test_chat_fixture(self):
        # Seed a decoded, post-network event only for the local relay contract.
        import sqlite3
        from fixtures import codex_direct
        from unittest.mock import patch
        event, _ = self.dispatch()
        home = self.root/"codex"
        (home/"sessions").mkdir(parents=True)
        thread = "aaaaaaaa-0000-4000-a000-000000000080"
        rollout = home/"sessions"/f"rollout-x-{thread}.jsonl"
        rollout.write_text(json.dumps(dict(type="session_meta",payload=dict(id=thread,source="cli")))+"\n")
        with patch.dict(os.environ, CODEX_HOME=str(home), CODEX_THREAD_ID=thread,
                        WFC_STATE=str(self.root/"state")):
            owner = json.loads(sp.check_output([BIN, "owner", "acquire", "--scope", "demo",
                                                "--owner", "fixture"]))
            os.environ["WFC_CONTROLLER_TOKEN"] = owner["token"]
            sock = home/"app-server-control/app-server-control.sock"
            self.cli("a","bind","other",event,thread)
            with sqlite3.connect(self.root/"a"/"peer.sqlite3") as db:
                e = json.loads(db.execute("select body from events").fetchone()[0])
                e["from"],e["to"] = e["to"],e["from"]
                e.update(event="ev",request="q",job=dict(dispatch="d-job",round=1,attempt="a-1"),
                         action=dict(type="done",message="m-original",report="abc",
                                     digest=hashlib.sha256(b"abc").hexdigest(),size=3,exit=23,signal=None))
                db.execute("insert into events(peer,outbound,event,body,state,binding) values('other',0,'ev',?,'ready',?)",
                           (json.dumps(e,separators=(",",":")),e["binding"]))
            with codex_direct.session(sock, home, thread, "idle") as server:
                self.cli("a","wake","other","ev")
                self.cli("a","wake","other","ev")
                self.assertEqual(server.readback, ["m-original"])
                self.assertEqual(len(server.submitted),1)
            self.cli("a","process","other","ev")
            self.assertEqual(next((self.root/"a").glob("*.md")).read_text(),"abc")
            self.cli("a","process","other","ev",fail=True)
            with sqlite3.connect(self.root/"a"/"peer.sqlite3") as db:
                self.assertEqual([r[0] for r in db.execute("select stage from audit where event='ev'")][:3],
                                 ["intent","submitted","observed"])

    @unittest.skipUnless(os.getenv("WFC_TEST_PEER_LIVE"), "needs delegated Linux cgroup and namespaces")
    def test_live_workstation(self):
        # Real bundled worker, synthetic offline Codex executable. No model credentials.
        from unittest.mock import patch
        cfg = self.tls()
        self.route("b", mode="Wss", tls=cfg("b","a"))
        self.route("a", mode="Wss", tls=cfg("a","b"))
        event, scope = self.dispatch()
        allocation = self.root/"alloc"
        base = allocation/"review"
        state = self.root/"state"
        state.mkdir()
        base.mkdir(parents=True)
        paths = {name:str(base/name) for name in ("tasks","reports","cwd","runtime")}
        for path in paths.values():
            Path(path).mkdir()
        codex = self.root/"codex"
        codex.write_text("""#!/bin/sh
set -eu
test -z "${WFC_OWNER_TOKEN:-}"
test -z "${WFC_CONTROLLER_TOKEN:-}"
printf 'from worker' >"$WFC_REPORT"
"$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT"
exec /usr/bin/sleep 120
""")
        qa=os.environ["WFC_TEST_PEER_LIVE"]=="qa"
        if qa:
            import shutil
            composer=base/"tasks"/"composer.py"
            shutil.copyfile(Path(__file__).with_name("bundled_composer.py"),composer)
            codex.write_text(f'#!/bin/sh\nexec /usr/bin/python3 "{composer}" --worker reply\n')
        codex.chmod(0o700)
        policy = allocation/".wfc-policy.json"
        seat = dict(id="review",scope="demo",role="review",access="implement",
                    expiresAt=int(time.time())+1200,codex=str(codex),**paths)
        policy.write_text(json.dumps(dict(allocationRoot=str(allocation), controllerState=str(state),
                                          seats=[seat])))
        policy.chmod(0o600)
        grant = self.root/"grant"
        grant.write_text(json.dumps(dict(scope=scope,expires=int(time.time())+900,
                                        ack=True,close=True,status=True,reply=qa)))
        self.cli("b","grant","other",grant)
        transport = os.environ["WFC_TEST_PEER_LIVE"]
        if transport in ("ssh","switch"):
            self.ssh_route()
            self.cli("a","connect","other",background=True)
        elif transport=="relay":
            (self.root/"r").mkdir(mode=0o700)
            self.route("r", mode="Hub", tls=cfg("r","a"), second=cfg("r","b")["pin"])
            self.cli("r","relay","other",background=True)
            for side in "ab":
                self.route(side, mode="Mailbox", tls=cfg(side,"r"))
                self.cli(side, "connect", "other", background=True)
        elif transport=="reverse":
            self.cli("a","listen","other",background=True)
            self.cli("b","connect","other",background=True)
        else:
            self.cli("b","listen","other",background=True)
            self.cli("a","connect","other",background=True)
        self.until("b","ready")
        def find(side, kind, out=False):
            for _ in range(25):
                rows = self.cli(side,"status","other")
                for r in rows:
                    if r["type"]==kind and r["out"]==out:
                        return r["event"]
                time.sleep(.3)
            self.fail((side,kind,rows))
        with patch.dict(os.environ,WFC_STATE=str(state),WFC_WORKSTATION_CONFIG=str(policy)):
            owner=json.loads(sp.check_output([BIN,"acquire","--scope","demo","--owner","test","--lease","600"]))
            os.environ["WFC_CONTROLLER_TOKEN"]=owner["token"]
            self.cli("b","process","other",event)
            self.cli("b","process","other",event,fail=True)
            accepted=find("a","accepted")
            self.assertEqual(accepted,find("b","accepted",True))
            if transport=="switch":
                # Leave the controller offline across completion, then exchange
                # the same dispatch via direct TLS and return ACK via the hub.
                self.disconnect_pair()
            if qa:
                (base/"cwd"/"start").touch()
            for _ in range(15):
                if self.cli("b","collect","other",accepted):
                    break
                time.sleep(.3)
            if qa:
                ask=find("a","ask")
                answer=self.root/"answer"
                answer.write_text("ready")
                reply=self.cli("a","reply","other",ask,answer)
                self.assertEqual(reply,find("b","reply"))
                self.cli("b","process","other",reply)
                self.cli("b","process","other",reply,fail=True)
                entered=json.loads((base/"cwd"/"entered.json").read_text())
                self.assertEqual(len(entered),1)
                self.assertTrue(entered[0].endswith(": ready"))
            else:
                if transport=="switch":
                    self.route("a",mode="Wss",tls=cfg("a","b"))
                    self.cli("b","listen","other",background=True)
                    self.cli("a","connect","other",background=True)
                done=find("a","done")
                self.cli("a","process","other",done)
                self.assertEqual(next((self.root/"a").glob("*.md")).read_text(),"from worker")
                if transport=="switch":
                    self.disconnect_pair()
                    hub=self.tls()
                    (self.root/"r").mkdir(mode=0o700)
                    self.route("r",mode="Hub",tls=hub("r","a"),second=hub("r","b")["pin"])
                    self.cli("r","relay","other",background=True)
                    for side in "ab":
                        self.route(side,mode="Mailbox",tls=hub(side,"r"))
                        self.cli(side,"connect","other",background=True)
                ack=self.cli("a","ack","other",done)
                self.assertEqual(ack,self.cli("a","ack","other",done))
                self.assertEqual(ack,find("b","ack"))
                self.cli("b","process","other",ack)
                find("a","processed")
            self.cli("a","close","other",accepted)
            self.cli("b","process","other",find("b","close"))
            find("a","closed")
            self.until("b","closed")

    @unittest.skipUnless(os.getenv("WFC_TEST_PEER_LIVE")=="both","explicit double workstation test")
    def test_live_concurrent(self):
        # One dialer, one listener, independent owner tokens, overlapping request and scope.
        cfg=self.tls()
        scope=dict(project="same",scope="same",seat="same",role="review",generation=1)
        f=self.root/"scope"
        f.write_text(json.dumps(scope))
        for side,remote in ("ab","ba"):
            self.route(side,mode="Wss",tls=cfg(side,remote))
            allocation=self.root/("alloc-"+side)
            base=allocation/"same"
            state=self.root/("state-"+side)
            state.mkdir()
            base.mkdir(parents=True)
            paths={k:str(base/k) for k in ("tasks","reports","cwd","runtime")}
            for path in paths.values():
                Path(path).mkdir()
            program=self.root/("codex-"+side)
            program.write_text(f'''#!/bin/sh
set -eu
test ! -e ran
touch ran
printf '{side}' >"$WFC_REPORT"
"$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT"
exec /usr/bin/sleep 120
''')
            program.chmod(0o700)
            policy=allocation/".wfc-policy.json"
            seat=dict(id="same",scope="same",role="review",access="implement",
                      expiresAt=int(time.time())+900,codex=str(program),**paths)
            policy.write_text(json.dumps(dict(allocationRoot=str(allocation),controllerState=str(state),seats=[seat])))
            policy.chmod(0o600)
            grant=self.root/("grant-"+side)
            grant.write_text(json.dumps(dict(scope=scope,expires=int(time.time())+600,
                                            ack=True,close=True,status=True,reply=False)))
            self.cli(side,"grant","other",grant)
            env=dict(os.environ,WFC_STATE=str(state),WFC_WORKSTATION_CONFIG=str(policy),
                     WFC_PEER_HOME=str(self.root/side))
            owner=json.loads(sp.check_output([BIN,"acquire","--scope","same","--owner",side,"--lease","600"],env=env))
            env["WFC_CONTROLLER_TOKEN"]=owner["token"]
            self.start([BIN,"peer","worker","other"],env)
            self.cli(side,"dispatch","other","same",f,f)
        self.cli("b","listen","other",background=True)
        self.cli("a","connect","other",background=True)
        def inbound(side,kind):
            for _ in range(80):
                rows=self.cli(side,"status","other")
                found=[r for r in rows if not r["out"] and r["type"]==kind]
                if found:
                    self.assertEqual(len(found),1)
                    return found[0]
                time.sleep(.5)
            self.fail((side,kind,rows))
        for side,remote in ("ab","ba"):
            done=inbound(side,"done")
            self.cli(side,"process","other",done["event"])
            self.assertEqual(next((self.root/side).glob("*.md")).read_text(),remote)
            self.cli(side,"ack","other",done["event"])
        jobs=[]
        for side in "ab":
            inbound(side,"processed")
            accepted=inbound(side,"accepted")
            jobs.append(accepted["job"]["dispatch"])
            self.cli(side,"close","other",accepted["event"])
            self.assertEqual(inbound(side,"closed")["job"],accepted["job"])
        self.assertNotEqual(*jobs)

    def disconnect_pair(self):
        self.cli("a","disconnect","other")
        self.cli("b","disconnect","other")
        time.sleep(.6)

    def ssh_route(self):
        port = free_port()
        for f in ["server", "测试 client"]:
            sp.check_call(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", self.root / f])
        known = self.root / "known hosts"
        known.write_text(f"[127.0.0.1]:{port} " + (self.root / "server.pub").read_text())
        auth = self.root / "keys"
        auth.write_text('restrict,command="WFC_PEER_HOME=' + str(self.root / "b") +
                        " WFC_PEER_ALIAS=other " + BIN + ' peer serve --stdio" ' +
                        (self.root / "测试 client.pub").read_text())
        config = self.root / "sshd"
        config.write_text(f"""ListenAddress 127.0.0.1
Port {port}
HostKey {self.root}/server
PidFile {self.root}/pid
AuthorizedKeysFile {auth}
AllowUsers {getpass.getuser()}
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitTTY no
PermitUserRC no
DisableForwarding yes
AuthenticationMethods publickey
""")
        self.start(["/usr/sbin/sshd", "-D", "-e", "-f", config])
        self.route("a", mode="Ssh", target=getpass.getuser()+"@127.0.0.1", port=port,
                   known=str(known), identity=str(self.root / "测试 client"))
        return port, known

    def test_ssh(self):
        port, known = self.ssh_route()
        child = self.cli("a", "connect", "other", background=True)
        self.exchange()
        child.wait(timeout=6)
        known.write_text(f"[127.0.0.1]:{port} " + (self.root / "测试 client.pub").read_text())
        self.cli("a", "connect", "other", fail=True)
        self.assertEqual(self.cli("a", "list")[0]["error"], "host_key")

    def tls(self):
        def ssl(*args):
            return sp.check_output(["openssl", *args], cwd=self.root, stderr=sp.PIPE)
        ssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-keyout", "ca.key", "-out", "ca", "-subj", "/CN=Test")
        (self.root / "ext").write_text("subjectAltName=DNS:localhost\nextendedKeyUsage=clientAuth,serverAuth\n")
        pins = {}
        for x in "abr":
            ssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-nodes", "-keyout", x+".key", "-out", "csr", "-subj", "/CN="+x)
            ssl("x509", "-req", "-in", "csr", "-CA", "ca", "-CAkey", "ca.key",
                "-extfile", "ext", "-out", x+".pem")
            pins[x] = hashlib.sha256(ssl("x509", "-in", x+".pem", "-outform", "DER")).hexdigest()
        addr = "127.0.0.1:"+str(free_port())
        def config(side, remote):
            return dict(addr=addr, server="localhost", ca=str(self.root/"ca"),
                        cert=str(self.root/(side+".pem")), key=str(self.root/(side+".key")),
                        pin=pins[remote])
        return config

    def test_detach(self):
        cfg = self.tls()
        self.route("b", mode="Wss", tls=cfg("b", "a"))
        self.route("a", mode="Wss", tls=cfg("a", "b"))
        self.cli("b", "listen", "other", background=True)
        pid = self.cli("a", "connect", "other", "--detach")["pid"]
        try:
            self.cli("a", "connect", "other", "--detach", fail=True)
            self.exchange()
        finally:
            self.cli("a", "disconnect", "other")
        for _ in range(100):
            stat = Path(f"/proc/{pid}/stat")
            if not stat.exists() or stat.read_text().split()[2] == "Z":
                break
            time.sleep(.05)
        else:
            self.fail("detached peer still active")

    def test_wss(self):
        cfg = self.tls()
        self.route("b", mode="Wss", tls=cfg("b","a"))
        self.cli("b", "listen", "other", background=True)
        self.route("a", mode="Wss", tls=cfg("a","r"))
        self.cli("a", "connect", "other", fail=True)
        self.route("a", mode="Wss", tls=cfg("a","b"))
        self.cli("a", "connect", "other", background=True)
        self.exchange()

    def test_route(self):
        cfg=self.tls()
        self.route("b",mode="Wss",tls=cfg("b","a"))
        self.cli("b","listen","other",background=True)
        dead=cfg("a","b")
        dead["addr"]="127.0.0.1:"+str(free_port())
        good=dict(mode="Wss",tls=cfg("a","b"))
        path=self.root/"a"/"other.json"
        path.write_text(json.dumps([dict(mode="Wss",tls=cfg("a","r")),good]))
        self.cli("a","connect","other",fail=True)
        self.assertEqual(self.cli("a","list")[0]["routeIndex"],0)
        path.write_text(json.dumps([dict(mode="Wss",tls=dead),good]))
        self.cli("a","connect","other",background=True)
        self.exchange()
        self.assertEqual(self.cli("a","list")[0]["routeIndex"],1)

    def test_mailbox(self):
        cfg = self.tls()
        (self.root/"r").mkdir(mode=0o700)
        self.route("r", mode="Hub", tls=cfg("r","a"), second=cfg("r","b")["pin"])
        for side in "ab":
            self.route(side, mode="Mailbox", tls=cfg(side,"r"))
        hub = self.cli("r", "relay", "other", background=True)
        self.cli("a", "connect", "other", background=True)
        event = self.cli("a", "probe", "other")
        self.until("a", "sent")
        time.sleep(.6)
        hub.terminate()
        hub.wait(timeout=5)
        self.assertNotIn(event.encode(), (self.root/"r"/"peer.sqlite3").read_bytes())
        self.cli("r", "relay", "other", background=True)
        self.cli("b", "connect", "other", background=True)
        rows = self.until("b", "probe")
        self.assertEqual(rows[0]["event"], event)
        if not self.cli("a","list")[0]["leased"]:
            self.cli("a", "connect", "other", background=True)
        self.exchange()
        self.until("a","peerReceived",2)


if __name__ == "__main__":
    unittest.main()
