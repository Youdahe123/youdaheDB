"""Client.desktop(): the login and port the desktop app saves."""

import json
import os
import socket
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import youdahedb
from youdahedb import AsyncClient, Client


def closed_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class DesktopTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.path = Path(self.dir.name) / "credential.json"
        patcher = mock.patch.object(youdahedb, "_desktop_path", lambda: self.path)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(self.dir.cleanup)

    def write(self, data, mode=0o600):
        self.path.write_text(json.dumps(data), encoding="utf8")
        os.chmod(self.path, mode)

    def test_port_comes_from_the_file(self):
        self.write({"user": "admin", "password": "pw", "port": 41234, "pid": 7, "version": "0.1.5"})
        with Client.desktop() as db:
            self.assertEqual(db._address, ("127.0.0.1", 41234))
            self.assertEqual(db._login, ("admin", "pw"))
        self.assertEqual(AsyncClient.desktop()._client._address, ("127.0.0.1", 41234))

    def test_explicit_port_overrides_the_file(self):
        self.write({"user": "admin", "password": "pw", "port": 41234})
        with Client.desktop(5555) as db:
            self.assertEqual(db._address, ("127.0.0.1", 5555))
        with Client.desktop(port=6666) as db:
            self.assertEqual(db._address, ("127.0.0.1", 6666))

    def test_file_without_a_port_from_an_older_app(self):
        self.write({"user": "admin", "password": "pw"})
        with self.assertRaisesRegex(ValueError, "Update the youdaheDB app or pass the port from Status"):
            Client.desktop()
        with self.assertRaisesRegex(ValueError, "Update the youdaheDB app"):
            AsyncClient.desktop()
        # an older app still works with the port from Status
        with Client.desktop(5555) as db:
            self.assertEqual(db._address, ("127.0.0.1", 5555))

    def test_refused_says_open_the_app(self):
        self.write({"user": "admin", "password": "pw", "port": closed_port()})
        with Client.desktop() as db:
            with self.assertRaisesRegex(ConnectionRefusedError, "youdaheDB isn't running — open the app"):
                db.ping()

    def test_refused_async(self):
        import asyncio

        self.write({"user": "admin", "password": "pw", "port": closed_port()})

        async def go():
            async with AsyncClient.desktop() as db:
                await db.ping()

        with self.assertRaisesRegex(ConnectionRefusedError, "open the app"):
            asyncio.run(go())

    def listener(self):
        """A port that accepts and hangs up; returns (port, hits list)."""
        import threading

        srv = socket.socket()
        srv.bind(("127.0.0.1", 0))
        srv.listen()
        hits = []

        def serve():
            while True:
                try:
                    conn, _ = srv.accept()
                except OSError:
                    return
                hits.append(1)
                conn.close()

        threading.Thread(target=serve, daemon=True).start()
        self.addCleanup(srv.close)
        return srv.getsockname()[1], hits

    def test_a_restart_on_a_new_port_is_followed(self):
        new_port, hits = self.listener()
        self.write({"user": "admin", "password": "pw", "port": closed_port()})
        with Client.desktop() as db:
            # the app restarts: same file, new port
            self.write({"user": "admin", "password": "pw2", "port": new_port})
            with self.assertRaises(Exception) as caught:
                db.ping()  # the stand-in server hangs up, but it was reached
            self.assertNotIn("open the app", str(caught.exception))
            self.assertEqual(db._address, ("127.0.0.1", new_port))
            self.assertEqual(db._login, ("admin", "pw2"))
        self.assertTrue(hits)

    def test_a_restart_is_followed_by_the_async_client(self):
        import asyncio

        new_port, hits = self.listener()
        self.write({"user": "admin", "password": "pw", "port": closed_port()})
        db = AsyncClient.desktop()
        self.write({"user": "admin", "password": "pw", "port": new_port})

        async def go():
            try:
                await db.ping()
            except Exception:
                pass
            await db.close()

        asyncio.run(go())
        self.assertEqual(db._client._address, ("127.0.0.1", new_port))
        self.assertTrue(hits)

    def test_an_explicit_port_is_never_swapped(self):
        new_port, hits = self.listener()
        explicit = closed_port()
        self.write({"user": "admin", "password": "pw", "port": new_port})
        with Client.desktop(explicit) as db:
            with self.assertRaisesRegex(ConnectionRefusedError, "open the app"):
                db.ping()
            self.assertEqual(db._address, ("127.0.0.1", explicit))
        self.assertFalse(hits)

    def test_no_file_says_install_or_open_the_app(self):
        with self.assertRaisesRegex(FileNotFoundError, "Install or open the youdaheDB app"):
            Client.desktop()

    def test_login_must_be_private(self):
        self.write({"user": "admin", "password": "pw", "port": 41234}, mode=0o644)
        with self.assertRaises(PermissionError):
            Client.desktop()

    def test_bad_port_argument(self):
        self.write({"user": "admin", "password": "pw", "port": 41234})
        for bad in (0, 70000, "41234", True):
            with self.assertRaises(ValueError):
                Client.desktop(bad)


if __name__ == "__main__":
    unittest.main()
