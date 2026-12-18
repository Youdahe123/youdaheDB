"""The one-time welcome a person sees the first time they use the SDK."""

import io
import os
import tempfile
import unittest
from unittest import mock

from youdahedb import Client


class Tty(io.StringIO):
    def isatty(self):
        return True


class WelcomeTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.env = {"XDG_CONFIG_HOME": self.dir.name, "APPDATA": self.dir.name}

    def run_client(self, env, err):
        clean = {k: v for k, v in os.environ.items() if k not in ("CI", "YOUDAHEDB_NO_WELCOME")}
        with mock.patch.dict(os.environ, {**clean, **env}, clear=True), mock.patch("sys.stderr", err):
            Client(pool_size=1)
        return err.getvalue()

    def test_shown_once_in_a_terminal(self):
        first = self.run_client(self.env, Tty())
        self.assertIn("go build some cool sh*t", first)
        self.assertEqual(self.run_client(self.env, Tty()), "")

    def test_never_in_ci_off_switch_or_pipe(self):
        self.assertEqual(self.run_client({**self.env, "CI": "true"}, Tty()), "")
        self.assertEqual(self.run_client({**self.env, "YOUDAHEDB_NO_WELCOME": "1"}, Tty()), "")
        self.assertEqual(self.run_client(self.env, io.StringIO()), "")
        # none of those used up the greeting
        self.assertIn("youdaheDB", self.run_client(self.env, Tty()))

    def test_unwritable_config_is_silent(self):
        blocker = os.path.join(self.dir.name, "file")
        open(blocker, "w").close()
        env = {"XDG_CONFIG_HOME": blocker, "APPDATA": blocker}
        self.assertEqual(self.run_client(env, Tty()), "")


if __name__ == "__main__":
    unittest.main()
