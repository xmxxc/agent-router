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
        ret = sp.run(cmd, env=env, capture_output=True, text=True, timeout=10)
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

    def test_ssh(self):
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

    def test_wss(self):
        cfg = self.tls()
        self.route("b", mode="Wss", tls=cfg("b","a"))
        self.cli("b", "listen", "other", background=True)
        self.route("a", mode="Wss", tls=cfg("a","r"))
        self.cli("a", "connect", "other", fail=True)
        self.route("a", mode="Wss", tls=cfg("a","b"))
        self.cli("a", "connect", "other", background=True)
        self.exchange()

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
