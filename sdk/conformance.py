"""Run from the repository root after building the server and both SDKs."""

import asyncio
import json
import os
import pathlib
import secrets
import subprocess
import tempfile
import time
from youdahedb import Client, AsyncClient, DatabaseError

cases = json.loads(pathlib.Path("sdk/conformance.json").read_text())
server = os.getenv("YDB_SERVER", "target/release/youdahedb-server")


def python(options):
    with Client(**options) as db:
        for method, args, *expect in cases:
            if method == "remove_edge":
                assert db.traverse("friends", "a", 2)["paths"][1]["nodes"] == [
                    "a",
                    "b",
                    "c",
                ]
            for i in range(101):
                try:
                    v = getattr(db, method)(*args)
                    assert len(expect) < 2, method
                    if expect:
                        assert json.loads(json.dumps(v)) == expect[0], (method, v)
                    break
                except DatabaseError as e:
                    if e.code == 13 and i < 100:
                        time.sleep(0.03)
                        continue
                    if len(expect) != 2 or expect[1] != e.code:
                        raise
                    break
        first = db.nodes("friends", limit=1)
        assert db.nodes("friends", after=first["next"])["rows"][0][0] == "b"

    async def check():
        async with AsyncClient(**options, pool_size=2) as client:
            assert all(await asyncio.gather(*(client.ping() for _ in range(15))))
            assert (await client.sql("SELECT age FROM people"))["rows"] == [{"age": 23}]

    asyncio.run(check())
    print("Python sync + asyncio passed", flush=True)


for auth in [False, True]:
    for lang in ["python", "node"]:
        with tempfile.TemporaryDirectory() as root:
            cmd = [server, "--dir", root + "/db", "--listen", "127.0.0.1:0"]
            options = {}
            env = os.environ.copy()
            env.pop("YDB_PASSWORD", None)
            if auth:
                cmd += ["--users-file", root + "/users"]
                pwd = secrets.token_hex(16)
                subprocess.run(
                    cmd + ["--add-user", "tester"],
                    input=pwd + "\n",
                    text=True,
                    check=True,
                )
                env["YDB_PASSWORD"] = pwd
                options.update(user="tester", password=pwd)
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True)
            try:
                port = int(proc.stdout.readline().strip().split(":")[-1])
                options["port"] = port
                env["YDB_PORT"] = str(port)
                if lang == "python":
                    python(options)
                else:
                    subprocess.run(
                        ["node", "sdk/conformance.cjs"], env=env, check=True, timeout=60
                    )
            finally:
                proc.terminate()
                proc.wait(timeout=10)
