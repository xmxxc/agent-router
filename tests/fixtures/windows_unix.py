"""Winsock AF_UNIX test listener for Windows CPython builds without sockaddr_un."""
import csv
import ctypes as ct
from ctypes import wintypes as wt
import os
from pathlib import Path
import re
import select
import socket
import subprocess

AF_UNIX = 1  # Winsock's address family, even when Python does not export it.
INVALID_SOCKET = ct.c_size_t(-1).value
WSAEWOULDBLOCK = 10035


class SockaddrUn(ct.Structure):
    _fields_ = (("family", ct.c_ushort), ("path", ct.c_char * 108))


class SecurityAttributes(ct.Structure):
    _fields_ = (("length", wt.DWORD), ("descriptor", ct.c_void_p), ("inherit", wt.BOOL))


def private_directory(path):
    """Create the fixture directory with Codex's protected, inheritable user-only ACL."""
    whoami = Path(os.environ["SystemRoot"]) / "System32/whoami.exe"
    identity = subprocess.check_output([whoami, "/user", "/fo", "csv", "/nh"], timeout=5)
    # The SID field is ASCII regardless of the account name or console code page.
    row, = csv.reader(identity.decode("ascii", errors="replace").splitlines())
    _, sid = row
    if not re.fullmatch(r"S-\d+(?:-\d+)+", sid):
        raise RuntimeError("could not determine the Windows AF_UNIX fixture owner SID")
    advapi = ct.WinDLL("advapi32", use_last_error=True)
    kernel = ct.WinDLL("kernel32", use_last_error=True)
    convert = advapi.ConvertStringSecurityDescriptorToSecurityDescriptorW
    convert.argtypes = (wt.LPCWSTR, wt.DWORD, ct.POINTER(ct.c_void_p), wt.LPDWORD)
    convert.restype = wt.BOOL
    create = kernel.CreateDirectoryW
    create.argtypes = (wt.LPCWSTR, ct.POINTER(SecurityAttributes))
    create.restype = wt.BOOL
    kernel.LocalFree.argtypes = (ct.c_void_p,)
    kernel.LocalFree.restype = ct.c_void_p
    descriptor = ct.c_void_p()
    if not convert(f"O:{sid}D:P(A;OICI;FA;;;{sid})", 1, ct.byref(descriptor), None):
        raise ct.WinError(ct.get_last_error())
    try:
        security = SecurityAttributes(ct.sizeof(SecurityAttributes), descriptor, False)
        if not create(str(path), ct.byref(security)):
            raise ct.WinError(ct.get_last_error())
    finally:
        kernel.LocalFree(descriptor)


class Listener:
    def __init__(self, path):
        self.api = ct.WinDLL("ws2_32")
        self.api.bind.argtypes = (ct.c_size_t, ct.POINTER(SockaddrUn), ct.c_int)
        self.api.bind.restype = ct.c_int
        self.api.accept.argtypes = (ct.c_size_t, ct.c_void_p, ct.c_void_p)
        self.api.accept.restype = ct.c_size_t
        self.api.closesocket.argtypes = (ct.c_size_t,)
        self.api.closesocket.restype = ct.c_int
        self.api.WSAGetLastError.argtypes = ()
        self.api.WSAGetLastError.restype = ct.c_int
        encoded = str(path).encode("utf-8")
        if not (0 < len(encoded) < 108) or b"\0" in encoded:
            raise ValueError("Windows AF_UNIX fixture requires a path shorter than 108 UTF-8 bytes")
        try:
            self.socket = socket.socket(AF_UNIX, socket.SOCK_STREAM, 0)
        except OSError as error:
            raise RuntimeError(f"Windows AF_UNIX fixture socket unavailable: {error}") from error
        try:
            address = SockaddrUn(AF_UNIX, encoded)
            if self.api.bind(self.socket.fileno(), ct.byref(address), SockaddrUn.path.offset + len(encoded) + 1):
                raise RuntimeError(f"Windows AF_UNIX fixture bind failed: WSA {self.api.WSAGetLastError()}")
            self.socket.listen()
            self.socket.setblocking(False)
        except BaseException:
            self.socket.close()
            raise

    def accept(self):
        if not select.select([self.socket], [], [], .1)[0]:
            raise TimeoutError
        handle = self.api.accept(self.socket.fileno(), None, None)
        if handle == INVALID_SOCKET:
            error = self.api.WSAGetLastError()
            if error == WSAEWOULDBLOCK:
                raise TimeoutError
            raise RuntimeError(f"Windows AF_UNIX fixture accept failed: WSA {error}")
        try:
            client = socket.socket(AF_UNIX, socket.SOCK_STREAM, 0, fileno=handle)
        except BaseException:
            self.api.closesocket(handle)
            raise
        try:
            client.set_inheritable(False)
        except BaseException:
            client.close()
            raise
        return client, None

    def close(self):
        self.socket.close()
