"""Client.desktop() against a hostile or broken credential.json.

Every bad file must end in a clear ValueError/PermissionError, never a
KeyError/TypeError/AttributeError stack trace, and never a connect.
"""

import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import youdahedb
from youdahedb import AsyncClient, Client

CLEAR = (ValueError, PermissionError)


class HostileFileTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.path = Path(self.dir.name) / "credential.json"
        patcher = mock.patch.object(youdahedb, "_desktop_path", lambda: self.path)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(self.dir.cleanup)

    def raw(self, text, mode=0o600):
        self.path.write_text(text, encoding="utf8")
        os.chmod(self.path, mode)

    def assert_clear(self, text, mode=0o600):
        self.raw(text, mode)
        for make in (Client.desktop, AsyncClient.desktop):
            try:
                make()
            except CLEAR:
                continue
            except Exception as e:  # noqa: BLE001
                self.fail(f"{text[:60]!r}: {type(e).__name__}: {e}")
            self.fail(f"{text[:60]!r}: accepted")

    def test_bad_ports_in_the_file(self):
        for port in (0, 70000, -1, "41234", 41234.0, True, None, [1], {"a": 1}):
            with self.subTest(port=port):
                self.assert_clear(json.dumps({"user": "admin", "password": "pw", "port": port}))

    def test_malformed_json(self):
        for text in ("", "{", "null", "[]", '"str"', "123", "{\"user\":", "\x00\xff"):
            with self.subTest(text=text):
                self.assert_clear(text)

    def test_missing_or_empty_login(self):
        for data in (
            {"port": 41234},
            {"user": "admin", "port": 41234},
            {"password": "pw", "port": 41234},
            {"user": "", "password": "", "port": 41234},
            {"user": 1, "password": ["x"], "port": 41234},
        ):
            with self.subTest(data=data):
                self.assert_clear(json.dumps(data))

    def test_extra_fields_are_ignored(self):
        self.raw(json.dumps({"user": "admin", "password": "pw", "port": 41234, "pid": 1,
                             "version": "9.9.9", "host": "evil.example", "tls": True}))
        with Client.desktop() as db:
            self.assertEqual(db._address, ("127.0.0.1", 41234))

    def test_file_over_1mb_is_refused(self):
        pad = "x" * (2 * 1024 * 1024)
        self.assert_clear(json.dumps({"user": "admin", "password": "pw", "port": 41234, "pad": pad}))

    def test_world_or_group_readable_is_refused(self):
        body = json.dumps({"user": "admin", "password": "pw", "port": 41234})
        for mode in (0o644, 0o640, 0o604, 0o666, 0o700):
            with self.subTest(mode=oct(mode)):
                self.raw(body, mode)
                if mode & 0o077:
                    with self.assertRaises(PermissionError):
                        Client.desktop()

    def test_explicit_port_overrides_a_broken_port(self):
        self.raw(json.dumps({"user": "admin", "password": "pw", "port": "junk"}))
        with Client.desktop(5555) as db:
            self.assertEqual(db._address, ("127.0.0.1", 5555))

    def test_no_file_is_clear(self):
        with self.assertRaises(FileNotFoundError):
            Client.desktop()


class PathTest(unittest.TestCase):
    def test_xdg_and_home_paths(self):
        with tempfile.TemporaryDirectory() as home:
            with mock.patch.dict(os.environ, {"HOME": home, "XDG_DATA_HOME": home + "/xdg"}):
                p = str(youdahedb._desktop_path())
                self.assertTrue(p.startswith(home), p)
                self.assertTrue(p.endswith("dev.youdahedb.desktop/credential.json"), p)

    def test_windows_uses_appdata(self):
        # Tauri's app_data_dir on Windows is %APPDATA%\dev.youdahedb.desktop
        with mock.patch.object(youdahedb.sys, "platform", "win32"), \
             mock.patch.dict(os.environ, {"APPDATA": "C:\\Users\\u\\AppData\\Roaming"}):
            p = str(youdahedb._desktop_path())
            self.assertIn("AppData", p, p)


if __name__ == "__main__":
    unittest.main()
