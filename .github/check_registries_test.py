"""Runs check_registries.py against a local server standing in for npm and PyPI.

python3 .github/check_registries_test.py
"""
import base64
import hashlib
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check_registries.py")
V = "1.2.3"
FILES = {
    f"youdahedb-{V}.tgz": b"node",
    f"youdahedb-{V}-py3-none-any.whl": b"wheel",
    f"youdahedb-{V}.tar.gz": b"sdist",
}


def npm(*versions, latest=None, content=b"node"):
    integrity = "sha512-" + base64.b64encode(hashlib.sha512(content).digest()).decode()
    return {
        "dist-tags": {"latest": latest or versions[-1]},
        "versions": {v: {"dist": {"integrity": integrity}} for v in versions},
    }


def pypi(**changed):
    files = {**FILES, **changed}
    return {
        "files": [
            {"filename": n, "hashes": {"sha256": hashlib.sha256(c).hexdigest()}}
            for n, c in files.items()
            if c is not None and not n.endswith(".tgz")
        ]
    }


class CheckRegistries(unittest.TestCase):
    def run_check(self, npm_replies=(), pypi_replies=(), version=V, **env):
        """Replies are served in order, the last one repeating. An int is an HTTP status."""
        replies = {"/youdahedb": list(npm_replies), "/simple/youdahedb/": list(pypi_replies)}
        self.hits = hits = {path: 0 for path in replies}

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                hits[self.path] += 1
                queue = replies[self.path]
                reply = queue.pop(0) if len(queue) > 1 else queue[0]
                body = reply if isinstance(reply, bytes) else json.dumps(reply).encode()
                self.send_response(reply if isinstance(reply, int) else 200)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{server.server_port}"
        with tempfile.TemporaryDirectory() as files:
            for name, content in FILES.items():
                with open(os.path.join(files, name), "wb") as f:
                    f.write(content)
            settings = {
                "NPM": "token" if npm_replies else "",
                "PYPI": "yes" if pypi_replies else "",
                "NPM_URL": url, "PYPI_URL": url, "ATTEMPTS": "3", "DELAY": "0",
            }
            try:
                run = subprocess.run(
                    [sys.executable, SCRIPT, version, files],
                    env={**os.environ, **settings, **env}, capture_output=True, text=True, timeout=30,
                )
            finally:
                server.shutdown()
                server.server_close()
        self.assertEqual(run.stderr, "")
        return run.returncode, run.stdout

    def test_both_serve_it(self):
        code, out = self.run_check([npm("1.2.2", V)], [pypi()])
        self.assertEqual(code, 0, out)
        self.assertIn("npm: serves 1.2.3", out)
        self.assertIn("PyPI: serves 1.2.3", out)

    def test_waits_for_a_slow_registry(self):
        code, out = self.run_check([404, npm("1.2.2"), npm("1.2.2", V)], [503, b"<html>", pypi()])
        self.assertEqual(code, 0, out)
        self.assertEqual(self.hits["/youdahedb"], 3)

    def test_gives_up_and_names_the_registry(self):
        code, out = self.run_check([npm("1.2.2")], [pypi()])
        self.assertEqual(code, 1)
        self.assertIn("::error::npm doesn't serve 1.2.3: 1.2.3 isn't there, latest is 1.2.2", out)
        self.assertIn("PyPI: serves 1.2.3", out)
        self.assertEqual(self.hits, {"/youdahedb": 3, "/simple/youdahedb/": 1})

    def test_failed_publish_job_is_looked_at_once(self):
        code, out = self.run_check([npm("1.2.2")], NPM_RESULT="failure")
        self.assertEqual(code, 1)
        self.assertIn("its publish job: failure", out)
        self.assertEqual(self.hits["/youdahedb"], 1)

    def test_failed_job_but_published_by_hand(self):
        self.assertEqual(self.run_check([npm(V)], NPM_RESULT="failure")[0], 0)

    def test_latest_tag(self):
        code, out = self.run_check([npm("1.2.2", V, latest="1.2.2")])
        self.assertEqual(code, 1)
        self.assertIn("`npm install` still gets 1.2.2", out)
        self.assertEqual(self.run_check([npm(V, "1.10.0")])[0], 0)

    def test_different_files_fail_at_once(self):
        code, out = self.run_check(
            [npm(V, content=b"other")], [pypi(**{f"youdahedb-{V}.tar.gz": b"other"})]
        )
        self.assertEqual(code, 1)
        self.assertIn("isn't the released youdahedb-1.2.3.tgz", out)
        self.assertIn("youdahedb-1.2.3.tar.gz isn't the released file", out)
        self.assertEqual(self.hits, {"/youdahedb": 1, "/simple/youdahedb/": 1})

    def test_missing_sdist(self):
        code, out = self.run_check(pypi_replies=[pypi(**{f"youdahedb-{V}.tar.gz": None})])
        self.assertEqual(code, 1)
        self.assertIn("youdahedb-1.2.3.tar.gz isn't there", out)

    def test_switched_off_is_skipped(self):
        code, out = self.run_check([], [pypi()])
        self.assertEqual(code, 0, out)
        self.assertIn("npm is switched off", out)
        self.assertEqual(self.hits["/youdahedb"], 0)
        self.assertEqual(self.run_check()[0], 0)

    def test_prerelease_is_skipped(self):
        code, out = self.run_check([404], [404], version="1.3.0-rc.1")
        self.assertEqual(code, 0, out)
        self.assertEqual(self.hits, {"/youdahedb": 0, "/simple/youdahedb/": 0})


if __name__ == "__main__":
    unittest.main()
