"""A local WebSocket test peer for the Linux and Windows relay CLI suites."""
import base64
from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import secrets
import socket
import sys
import threading

if sys.platform == "win32":
    from . import windows_unix

GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
ACTIVE = "9f539f67-15dc-4ded-8186-ef54f13c66dd"
NEW = "58042037-35e4-45fc-91d4-408f59811d73"
PREFIX = "[router] Messages for the controller: "


def frame(data, masked=False, opcode=1):
    if len(data) < 126:
        size = bytes([len(data)])
    elif len(data) < 65536:
        size = b'\x7e' + len(data).to_bytes(2, "big")
    else:
        size = b'\x7f' + len(data).to_bytes(8, "big")
    if not masked:
        return bytes([128 + opcode]) + size + data
    key = secrets.token_bytes(4)
    size = bytes([size[0] | 128]) + size[1:]
    return bytes([128 + opcode]) + size + key + bytes(byte ^ key[i % 4] for i, byte in enumerate(data))


def read_frame(stream, *, masked):
    lead = stream.read(2)
    if not lead:
        return None, None
    assert len(lead) == 2 and lead[0] & 128, lead
    assert bool(lead[1] & 128) == masked, lead
    length = lead[1] & 127
    if length in (126, 127):
        length = int.from_bytes(stream.read(2 if length == 126 else 8), "big")
    assert length <= 8 * (1 << 20)
    key = stream.read(4) if masked else b""
    payload = stream.read(length)
    assert len(payload) == length
    if masked:
        payload = bytes(byte ^ key[i % 4] for i, byte in enumerate(payload))
    return lead[0] & 15, payload


def upgrade(connection, stream):
    line = stream.readline(8192)
    if not line:
        return False
    assert line == b"GET / HTTP/1.1\r\n", line
    headers = {}
    while True:
        line = stream.readline(8192)
        if line == b"\r\n":
            break
        key, value = line.split(b":", 1)
        headers[key.lower()] = value.strip()
    assert headers[b"upgrade"].lower() == b"websocket", headers
    accept = base64.b64encode(hashlib.sha1(headers[b"sec-websocket-key"] + GUID).digest())
    connection.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                       b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
    return True


class Codex:
    def __init__(self, path, home, thread, mode):
        self.path = Path(path)
        self.home = Path(home)
        self.thread = thread
        self.mode = mode
        self.turns = []
        if mode in ("busy", "race", "race-twice") or mode.startswith("query-race"):
            self.turns = [{"id": ACTIVE, "status": "inProgress", "items": []}]
        self.connections = 0
        self.attempts = []
        self.reads = []
        self.before_read = None
        self.submitted = []
        self.readback = []
        self.queued = []
        self.rollout, = self.home.glob(f"sessions/**/rollout-*-{self.thread}.jsonl")
        self.late = None
        self.error = None
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.stop = threading.Event()
        if sys.platform == "win32":
            self.listener = windows_unix.Listener(self.path)
        else:
            self.listener = socket.socket(socket.AF_UNIX)
        try:
            if sys.platform != "win32":
                self.listener.bind(str(self.path))
                self.listener.listen()
                self.listener.settimeout(.1)
            self.worker = threading.Thread(target=self.serve, daemon=True)
            self.worker.start()
        except BaseException:
            self.listener.close()
            raise

    def close(self):
        self.stop.set()
        self.worker.join(timeout=6)
        assert not self.worker.is_alive()
        self.listener.close()
        self.path.unlink(missing_ok=True)
        if self.error:
            raise self.error

    def serve(self):
        try:
            while not self.stop.is_set():
                try:
                    connection, _ = self.listener.accept()
                except TimeoutError:
                    continue
                self.connections += 1
                with connection, connection.makefile("rb") as stream:
                    connection.settimeout(5)
                    try:
                        if upgrade(connection, stream):
                            self.process(connection, stream)
                    except (BrokenPipeError, ConnectionResetError):
                        pass
        except BaseException as error:
            self.error = error

    def process(self, connection, stream):
        rollout, = self.home.glob(f"sessions/**/rollout-*-{self.thread}.jsonl")
        while True:
            opcode, data = read_frame(stream, masked=True)
            if opcode in (None, 8):
                return
            assert opcode == 1, opcode
            request = json.loads(data)
            method = request["method"]
            params = request.get("params", {})
            error = None
            if method == "initialized":
                continue
            if method == "initialize":
                result = {"codexHome": str(self.home), "userAgent": "wfc/0.172.0 (fixture)"}
            else:
                assert params["threadId"] == self.thread, request
                if method == "thread/read":
                    if self.before_read:
                        self.before_read()
                    status = "notLoaded" if self.mode == "unloaded" else "idle"
                    if any(turn["status"] == "inProgress" for turn in self.turns):
                        status = "active"
                    self.reads.append((method, status))
                    wrong_rollout = self.mode == "wrong-rollout" or (
                        self.mode == "query-race-wrong-rollout" and status == "idle")
                    path = self.rollout.with_suffix(".wrong") if wrong_rollout else self.rollout
                    result = {"thread": {"id": self.thread, "path": str(path),
                                         "status": {"type": status}, "turns": self.turns}}
                elif method == "thread/turns/list":
                    if self.mode.startswith("query-race") and self.turns[0]["id"] == ACTIVE:
                        self.turns[0]["status"] = "completed"
                        if self.mode == "query-race-rpc-error":
                            error = {"code": -32603, "message": "history unavailable"}
                    self.reads.append((method, self.turns[0]["status"] if self.turns else None))
                    result = {"data": self.turns}
                    if self.mode == "query-race-malformed":
                        result["data"] = [{"id": ACTIVE, "status": "completed"}]
                elif method == "thread/queue/list":
                    result = {"data": self.queued}
                else:
                    self.attempts.append(method)
                    result, error = self.submit(method, params)
                    if self.mode == "disconnect":
                        return
                    if self.mode == "lost-response":
                        continue
            reply = {"id": request["id"]}
            if error:
                reply["error"] = error
            else:
                reply["result"] = result
            connection.sendall(frame(json.dumps(reply).encode()))

    def submit(self, method, params):
        assert method in ("turn/steer", "turn/start"), method
        turn_id = ACTIVE if method == "turn/steer" else NEW
        if method == "turn/steer":
            assert params["expectedTurnId"] == ACTIVE, params
        if self.mode in ("race", "race-twice"):
            if self.mode == "race":
                self.mode = "idle"
                self.turns.clear()
            return None, {"code": -32600, "message": "no active turn to steer"}
        if self.mode == "reject":
            return None, {"code": -32001, "message": "Server overloaded; retry later."}
        text = params["input"][0]["text"]
        assert text.startswith(PREFIX)
        ids = [m["messageId"] for m in json.loads(text[len(PREFIX):])["messages"]]
        self.submitted.append([method, self.thread, turn_id, ids])
        item = {"type": "userMessage", "clientId": params["clientUserMessageId"], "content": params["input"]}
        if self.mode == "wrong-content":
            item["content"][0]["text"] = "Another message"
        snapshot = {"id": turn_id, "status": "inProgress", "items": [item]}
        if self.mode == "late":
            self.late = snapshot
        elif self.mode not in ("unknown", "foreign-error"):
            self.turns[:] = [snapshot]
            self.readback.extend(ids)
        if self.mode == "foreign-error":
            return None, {"code": -32600, "message": "unrecognized failure after receive"}
        if self.mode == "malformed-error":
            return None, {"code": -32600}
        return ({"turnId": turn_id} if method == "turn/steer" else {"turn": {"id": turn_id}}), None


@contextmanager
def session(path, home, thread, mode):
    fixture = Codex(path, home, thread, mode)
    try:
        yield fixture
    finally:
        fixture.close()
