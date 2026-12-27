"""Batch writes: what is refused before sending, and an older server."""

import os
import socket
import struct
import threading
import unittest
from unittest import mock

from youdahedb import Client, ProtocolError


class OldServer:
    """Speaks protocol v3: answers Hello and PING, and records every kind."""

    def __init__(self):
        self.kinds = []
        self.sock = socket.create_server(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self.run, daemon=True).start()

    def run(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn, conn.makefile("rb") as f:
                while head := f.read(10):
                    size, kind, _, rid = struct.unpack("<IBBI", head)
                    f.read(size - 6)
                    self.kinds.append(kind)
                    body = struct.pack("<HI", 3, 0) if kind == 1 else b""
                    answer = {1: 129, 2: 130}.get(kind, 132)
                    conn.sendall(struct.pack("<IBBI", len(body) + 6, answer, 0, rid) + body)


class BatchTest(unittest.TestCase):
    def setUp(self):
        patch = mock.patch.dict(os.environ, {"YOUDAHEDB_NO_WELCOME": "1"})
        patch.start()
        self.addCleanup(patch.stop)
        self.server = OldServer()
        self.addCleanup(self.server.sock.close)
        self.db = Client(port=self.server.port, pool_size=1)
        self.addCleanup(self.db.close)

    def test_an_older_server_still_works_but_gets_no_batch(self):
        self.assertTrue(self.db.ping())
        with self.assertRaisesRegex(ProtocolError, "update it"):
            self.db.batch([("put", "k", "v")])
        self.assertTrue(self.db.ping())
        self.assertNotIn(8, self.server.kinds)

    def test_bad_batches_are_refused_before_anything_is_sent(self):
        good = ("put", "k", "v")
        for bad in [("put", "k"), ("insert", "c", "x", {}), ("delete_doc", "c")]:
            with self.assertRaisesRegex(ValueError, "batch op 1"):
                self.db.batch([good, bad])
        with self.assertRaisesRegex(ValueError, "10000"):
            self.db.batch([good] * 10_001)
        self.db.batch([])
        self.assertEqual(self.server.kinds, [])
