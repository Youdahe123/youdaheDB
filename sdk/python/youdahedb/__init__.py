"""Native youdaheDB client (protocol v3 and v4). Each checked-out socket serves one request at a time."""

import asyncio
import base64
import functools
import hashlib
import hmac
import json
import os
import sys
from pathlib import Path
import queue
import re
import secrets
import socket
import ssl
import struct
import threading
import time


class DatabaseError(Exception):
    def __init__(self, code, message):
        self.code = code
        super().__init__(message)


class ProtocolError(Exception):
    pass


def _u(n):
    return struct.pack("<I", n)


def _s(text):
    data = text.encode("utf-8")
    return _u(len(data)) + data


def _opt(text):
    return b"\x00" if text is None else b"\x01" + _s(text)


def _json(value):
    return json.dumps(value, allow_nan=False, separators=(",", ":"), ensure_ascii=False)


def _strings(*args):
    return b"".join(map(_s, args))


def _page(after, limit):
    if not 1 <= limit <= 1000:
        raise ValueError("limit must be 1 to 1000")
    return _opt(after) + _u(limit)


_MAX_BATCH = 10_000
_BATCH_OPS = {"put": (1, 2), "delete": (2, 1), "upsert": (3, 3), "delete_doc": (4, 2)}


def _batch(ops):
    """The body of a WRITE_BATCH: a count, then each operation's tag and fields."""
    if len(ops) > _MAX_BATCH:
        raise ValueError(f"a batch takes at most {_MAX_BATCH} operations")
    parts = [_u(len(ops))]
    for i, (name, *args) in enumerate(ops):
        tag, arity = _BATCH_OPS.get(name, (0, 0))
        if not tag or len(args) != arity:
            raise ValueError(
                f"batch op {i}: use put(key, value), delete(key), "
                "upsert(collection, id, doc) or delete_doc(collection, id)"
            )
        if name == "upsert":
            args[2] = _json(args[2])
        parts += [bytes([tag]), _strings(*args)]
    return b"".join(parts)


class _Reader:
    def __init__(self, data):
        self.data = data
        self.pos = 0

    def take(self, n):
        start = self.pos
        self.pos += n
        if self.pos > len(self.data):
            raise ProtocolError("truncated response")
        return self.data[start : self.pos]

    def num(self, n=4):
        return int.from_bytes(self.take(n), "little")

    def string(self):
        return self.take(self.num()).decode("utf-8")

    def optional(self):
        flag = self.num(1)
        if flag > 1:
            raise ProtocolError("invalid presence flag")
        return self.string() if flag else None

    def done(self):
        if self.pos != len(self.data):
            raise ProtocolError("unexpected trailing bytes")

    def traversal(self):
        truncated, reason = self.num(1), self.num(1)
        has_depth, depth = self.num(1), self.num()
        stopped_at = depth if has_depth else None
        result = dict(
            truncated=bool(truncated),
            reason=reason,
            stopped_at=stopped_at,
            visits=self.num(8),
            max_visits=self.num(),
            max_results=self.num(),
            timeout_ms=self.num(),
            max_result_bytes=self.num(),
        )
        result["hops"] = [
            dict(
                rows=self.num(),
                bytes=self.num(8),
                new_nodes=self.num(),
                filtered=self.num(),
                elapsed_us=self.num(8),
            )
            for _ in range(self.num())
        ]
        result["paths"] = []
        for _ in range(self.num()):
            n = self.num()
            if not 1 <= n <= 17:
                raise ProtocolError("invalid path length")
            nodes = [self.string() for _ in range(n)]
            steps = [
                dict(label=self.string(), direction=self.num(1)) for _ in range(n - 1)
            ]
            result["paths"].append(dict(nodes=nodes, steps=steps))
        return result


def _send(sock, kind, request_id, body):
    if len(body) > 4259840 + 250:
        raise ValueError("request exceeds the server frame limit")
    sock.sendall(struct.pack("<IBBI", len(body) + 6, kind, 0, request_id) + body)


def _receive(sock, kind, request_id, handshake=False):
    def exact(n):
        buf = bytearray()
        while len(buf) < n:
            part = sock.recv(n - len(buf))
            if not part:
                raise ConnectionError("connection closed")
            buf.extend(part)
        return buf

    size, response, flags, rid = struct.unpack("<IBBI", exact(10))
    if not 6 <= size <= (4096 if handshake else 4326400) or flags:
        raise ProtocolError("invalid frame")
    r = _Reader(exact(size - 6))
    if response == 255:
        raise DatabaseError(r.num(2), r.string())
    if rid != request_id or response != kind:
        raise ProtocolError("unexpected response")
    return r


def _login(sock, user, password):
    """Says hello, logs in, and returns the protocol version agreed on."""
    hello = struct.pack("<4sHHI", b"YDB\0", 3, 4, 0)
    _send(sock, 1, 1, hello + _s("SCRAM-SHA-256" if user else "NONE"))
    if user:
        nonce = secrets.token_hex(24)
        first = f"n={user},r={nonce}"
        _send(sock, 7, 2, _s("n,," + first))
        r = _receive(sock, 135, 2, True)
        challenge = r.string()
        r.done()
        m = re.fullmatch(
            r"r=([!-+\x2d-~]{19,288}),s=([A-Za-z0-9+/=]+),i=([0-9]{1,8})", challenge
        )
        if (
            not m
            or not m[1].startswith(nonce)
            or len(m[1]) <= len(nonce)
            or not 4096 <= int(m[3]) <= 1000000
        ):
            raise ProtocolError("invalid SCRAM challenge")
        salt = base64.b64decode(m[2], validate=True)
        salted = hashlib.pbkdf2_hmac("sha256", password.encode(), salt, int(m[3]))
        final = "c=biws,r=" + m[1]
        auth = f"{first},{challenge},{final}".encode()
        key = hmac.digest(salted, b"Client Key", "sha256")
        sig = hmac.digest(hashlib.sha256(key).digest(), auth, "sha256")
        proof = bytes(a ^ b for a, b in zip(key, sig))
        _send(sock, 7, 3, _s(final + ",p=" + base64.b64encode(proof).decode()))
        server = hmac.digest(salted, b"Server Key", "sha256")
        expected = hmac.digest(server, auth, "sha256")
        r = _receive(sock, 135, 3, True)
        if not hmac.compare_digest(
            r.string().encode(), b"v=" + base64.b64encode(expected)
        ):
            raise ProtocolError("server signature mismatch")
        r.done()
    r = _receive(sock, 129, 1, True)
    version = r.num(2)
    if version not in (3, 4) or r.num() != 0:
        raise ProtocolError("expected protocol v3 or v4")
    r.done()
    return version


OLD_SERVER = "batch() needs a newer youdaheDB server: update it and try again"
NOT_RUNNING = "youdaheDB isn't running — open the app"
NOT_INSTALLED = "Install or open the youdaheDB app"
DAMAGED = "the desktop login file is damaged, reopen the app"
OLD_APP = "Update the youdaheDB app or pass the port from Status"
_MAX_FILE = 64 * 1024


def _desktop_path():
    """Where the app keeps its login: Tauri's app_data_dir for the app's
    identifier (%APPDATA% on Windows, Application Support on macOS, the XDG
    data folder elsewhere)."""
    if sys.platform == "win32":
        base = Path(os.environ.get("APPDATA") or Path.home() / "AppData/Roaming")
    elif sys.platform == "darwin":
        base = Path.home() / "Library/Application Support"
    else:
        base = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share")
    return base / "dev.youdahedb.desktop" / "credential.json"


def _valid_port(port):
    return isinstance(port, int) and not isinstance(port, bool) and 1 <= port <= 65535


def _read_desktop_file():
    """The login file as a dict with a valid user and password, or a clear
    error. Never follows more than 64 KiB of it."""
    try:
        f = _desktop_path().open("rb")
    except FileNotFoundError as exc:
        raise FileNotFoundError(NOT_INSTALLED) from exc
    with f:
        st = os.fstat(f.fileno())
        # Windows has no mode bits; the app-data folder is per user there
        if sys.platform != "win32" and st.st_mode & 0o077:
            raise PermissionError("desktop login must be private")
        raw = f.read(_MAX_FILE + 1)
    if len(raw) > _MAX_FILE:
        raise ValueError(DAMAGED)
    try:
        data = json.loads(raw.decode("utf8"))
    except ValueError:
        raise ValueError(DAMAGED) from None
    if not isinstance(data, dict):
        raise ValueError(DAMAGED)
    user, password = data.get("user"), data.get("password")
    if not (isinstance(user, str) and user and isinstance(password, str) and password):
        raise ValueError(DAMAGED)
    return data


def _saved_port(data):
    port = data.get("port")
    if port is None:
        raise ValueError(OLD_APP)
    if not _valid_port(port):
        raise ValueError(DAMAGED)
    return port


def desktop_options(port=None):
    """Use the current user's private desktop login on loopback only.

    The app writes the port its server picked to the login file on every
    start, so `port` is only needed to override it.
    """
    if port is not None and not _valid_port(port):
        raise ValueError("port must be 1-65535")
    data = _read_desktop_file()
    if port is None:
        port = _saved_port(data)
    return dict(
        host="127.0.0.1", port=port, user=data["user"], password=data["password"]
    )


_WELCOME = (
    "welcome to youdaheDB. go build some cool sh*t.\n"
    "  docs:     https://youdahedb.dev/sdk.html\n"
    "  feedback: https://youdahedb.dev/feedback.html\n"
    "  (shown once. YOUDAHEDB_NO_WELCOME=1 hides it)\n"
)


def _welcome_once():
    """Greets a person the first time this computer uses the SDK. Only in an
    interactive terminal, never in CI, and on stderr so program output is
    untouched. A marker file remembers it; any error just skips it."""
    try:
        env = os.environ
        if env.get("YOUDAHEDB_NO_WELCOME") or env.get("CI") or not sys.stderr.isatty():
            return
        if os.name == "nt":
            base = Path(env.get("APPDATA") or Path.home() / "AppData/Roaming")
        else:
            base = Path(env.get("XDG_CONFIG_HOME") or Path.home() / ".config")
        folder = base / "youdahedb"
        folder.mkdir(parents=True, exist_ok=True)
        # O_EXCL: whichever process creates the marker is the one that prints
        os.close(os.open(folder / "welcomed", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600))
        sys.stderr.write(_WELCOME)
    except Exception:
        pass


class Client:
    def __init__(
        self,
        host="127.0.0.1",
        port=7878,
        *,
        user=None,
        password=None,
        tls=False,
        pool_size=4,
        timeout=10,
        attempts=3,
    ):
        if pool_size < 1 or timeout <= 0 or not 1 <= attempts <= 10:
            raise ValueError("invalid pool size, timeout or attempts")
        if (user is None) != (password is None) or (
            user is not None
            and not re.fullmatch(r"[A-Za-z0-9_.][A-Za-z0-9_.-]{0,63}", user)
        ):
            raise ValueError("supply a valid user and password together")
        self._address = host, port
        self._login = user, password
        self._tls = ssl.create_default_context() if tls is True else tls
        self._timeout, self._attempts = timeout, attempts
        self._pool = queue.LifoQueue(pool_size)
        self._lock = threading.Lock()
        self._closed = False
        self._desktop = False
        for _ in range(pool_size):
            self._pool.put(None)
        _welcome_once()

    @classmethod
    def desktop(cls, port=None):
        """The desktop app's local server, with its saved login and port."""
        client = cls(**desktop_options(port))
        # "file": the port came from the app, so a restart's new one is found
        client._desktop = "file" if port is None else "port"
        return client

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()

    def close(self):
        with self._lock:
            self._closed = True
            while True:
                try:
                    entry = self._pool.get_nowait()
                except queue.Empty:
                    break
                if entry:
                    entry[0].close()

    def _connect(self):
        try:
            return socket.create_connection(self._address, self._timeout)
        except ConnectionRefusedError as exc:
            if not self._desktop:
                raise
            # the app may have restarted on a new port: read it once more
            if self._desktop == "file" and self._reread():
                try:
                    return socket.create_connection(self._address, self._timeout)
                except ConnectionRefusedError:
                    pass
            raise ConnectionRefusedError(NOT_RUNNING) from exc

    def _reread(self):
        """Takes the app's current port and login; True if the port moved."""
        try:
            data = _read_desktop_file()
            port = _saved_port(data)
        except (OSError, ValueError):
            return False
        with self._lock:
            if port == self._address[1]:
                return False
            self._address = "127.0.0.1", port
            self._login = data["user"], data["password"]
        return True

    def _open(self):
        """A logged-in socket and the protocol version it speaks."""
        sock = self._connect()
        try:
            if self._tls:
                sock = self._tls.wrap_socket(sock, server_hostname=self._address[0])
            return sock, _login(sock, *self._login)
        except BaseException:
            sock.close()
            raise

    def _call(self, kind, data=b"", want=132):
        if self._closed:
            raise RuntimeError("client closed")
        try:
            sock, version = self._pool.get(timeout=self._timeout) or (None, 0)
        except queue.Empty:
            raise TimeoutError("pool checkout timed out") from None
        try:
            for attempt in range(self._attempts):
                sent = False
                try:
                    if self._closed:
                        raise RuntimeError("client closed")
                    if not sock:
                        sock, version = self._open()
                    if kind == 8 and version < 4:
                        raise ProtocolError(OLD_SERVER)
                    sent = True
                    _send(sock, kind, 4, data)
                    r = _receive(sock, want, 4)
                    value = None
                    if want == 131:
                        value = r.optional()
                        if value is not None and kind != 3:
                            value = json.loads(value)
                    elif want == 134:
                        items = []
                        for _ in range(r.num()):
                            key, raw = r.string(), r.string()
                            items.append(
                                (
                                    key,
                                    (
                                        raw
                                        if kind == 6
                                        else json.loads(raw) if raw else None
                                    ),
                                )
                            )
                        value = dict(rows=items, next=r.optional())
                    elif want == 136:
                        value = r.traversal()
                    r.done()
                    return value
                except (DatabaseError, OSError, ProtocolError, ValueError) as exc:
                    if sock:
                        sock.close()
                        sock = None
                    retry = isinstance(exc, OSError) and not isinstance(
                        exc, ssl.SSLError
                    )
                    if isinstance(exc, DatabaseError):
                        retry = exc.code in (8, 9)
                    if (
                        not retry
                        or attempt + 1 == self._attempts
                        or (sent and kind in (16, 24, 25, 48))
                    ):
                        raise
                    time.sleep(min(0.05 * 2**attempt, 1))
        finally:
            with self._lock:
                if self._closed:
                    if sock:
                        sock.close()
                else:
                    self._pool.put_nowait(sock and (sock, version))

    def ping(self):
        self._call(2, want=130)
        return True

    def sql(self, statement, params=()):
        return self._call(48, _strings(statement, _json(params)), 131)

    def get(self, key):
        return self._call(3, _s(key), 131)

    def put(self, key, value):
        self._call(4, _strings(key, value))

    def delete(self, key):
        self._call(5, _s(key))

    def scan(self, start=None, end=None, limit=100):
        if not 1 <= limit <= 1000:
            raise ValueError("limit must be 1 to 1000")
        return self._call(6, _opt(start) + _opt(end) + _u(limit), 134)

    def batch(self, ops):
        """Writes many keys and documents at once: all of them or none.

        Each operation is a sequence: ("put", key, value), ("delete", key),
        ("upsert", collection, id, doc) or ("delete_doc", collection, id).
        They apply in order, with one disk sync for the whole batch, so this
        is far faster than one call each. At most 10,000 operations and about
        4 MiB. An error like "batch op 17 ..." counts from 0 and means nothing
        was written. After a lost connection the batch is sent again, like a
        put, which can overwrite a newer value from another client.
        """
        ops = list(ops)
        if ops:
            self._call(8, _batch(ops))

    def insert(self, collection, id, doc):
        self._call(16, _strings(collection, id, _json(doc)))

    def get_doc(self, collection, id):
        return self._call(17, _strings(collection, id), 131)

    def replace(self, collection, id, doc):
        self._call(18, _strings(collection, id, _json(doc)))

    def upsert(self, collection, id, doc):
        self._call(19, _strings(collection, id, _json(doc)))

    def patch(self, collection, id, doc):
        return self._call(20, _strings(collection, id, _json(doc)), 131)

    def delete_doc(self, collection, id):
        self._call(21, _strings(collection, id))

    def docs(self, collection, after=None, limit=100):
        return self._call(22, _s(collection) + _page(after, limit), 134)

    def collections(self, after=None, limit=100):
        return self._call(23, _page(after, limit), 134)

    def create_index(self, collection, path):
        self._call(24, _strings(collection, path))

    def drop_index(self, collection, path):
        self._call(25, _strings(collection, path))

    def indexes(self, collection):
        return self._call(26, _s(collection), 134)

    def find(self, collection, path, value, after=None, limit=100):
        return self._call(
            27,
            _strings(collection, path) + b"\0" + _s(_json(value)) + _page(after, limit),
            134,
        )

    def find_range(
        self,
        collection,
        path,
        *,
        lower=None,
        upper=None,
        lower_inclusive=True,
        upper_inclusive=False,
        after=None,
        limit=100,
    ):
        body = _strings(collection, path) + b"\1"
        for v, flag in [(lower, lower_inclusive), (upper, upper_inclusive)]:
            body += _opt(None if v is None else _json(v)) + bytes([int(flag)])
        return self._call(27, body + _page(after, limit), 134)

    def add_node(self, graph, id, props=None):
        self._call(32, _strings(graph, id, _json({} if props is None else props)))

    def node(self, graph, id):
        return self._call(33, _strings(graph, id), 131)

    def remove_node(self, graph, id):
        self._call(34, _strings(graph, id))

    def add_edge(self, graph, src, label, dst, props=None):
        self._call(
            35, _strings(graph, src, label, dst, _json({} if props is None else props))
        )

    def edge(self, graph, src, label, dst):
        return self._call(36, _strings(graph, src, label, dst), 131)

    def remove_edge(self, graph, src, label, dst):
        self._call(37, _strings(graph, src, label, dst))

    def neighbours(self, graph, id, direction="out", label=None, after=None, limit=100):
        body = (
            _strings(graph, id) + bytes([("out", "in").index(direction)]) + _opt(label)
        )
        return self._call(38, body + _page(after, limit), 134)

    def graphs(self, after=None, limit=100):
        return self._call(39, _page(after, limit), 134)

    def nodes(self, graph, after=None, limit=100):
        return self._call(40, _s(graph) + _page(after, limit), 134)

    def traverse(
        self,
        graph,
        start,
        depth=1,
        *,
        direction="out",
        label=None,
        mode="bfs",
        limit=100,
    ):
        if not 1 <= depth <= 16 or not 1 <= limit <= 1000:
            raise ValueError("invalid depth or limit")
        hop = bytes([("out", "in", "both").index(direction)]) + _opt(label)
        body = _strings(graph, start) + bytes([depth]) + hop * depth
        body += (
            bytes([("khop", "bfs").index(mode), 0]) + _u(0) + _u(limit) + _u(0) + _u(0)
        )
        return self._call(41, body, 136)


class AsyncClient:
    """Same API as Client, with bounded socket work off the event loop."""

    def __init__(self, *args, **kwargs):
        self._client = Client(*args, **kwargs)

    @classmethod
    def desktop(cls, port=None):
        client = cls(**desktop_options(port))
        client._client._desktop = "file" if port is None else "port"
        return client

    async def __aenter__(self):
        return self

    async def __aexit__(self, *args):
        await self.close()


def _async(method):
    @functools.wraps(method)
    async def wrapped(self, *args, **kwargs):
        return await asyncio.to_thread(method, self._client, *args, **kwargs)

    return wrapped


for _name, _method in vars(Client).items():
    if not _name.startswith("_") and _name != "desktop":
        setattr(AsyncClient, _name, _async(_method))
