"""Run with a standalone server, or set YDB_DESKTOP_PORT from desktop Status."""

import os
from youdahedb import Client

port = os.getenv("YDB_DESKTOP_PORT")
db = (
    Client.desktop(int(port))
    if port
    else Client(port=int(os.getenv("YDB_PORT", "7878")))
)
with db:
    db.sql(
        "CREATE TABLE IF NOT EXISTS people (id TEXT PRIMARY KEY, name TEXT, age INTEGER)"
    )
    db.upsert("people", "ada", {"name": "Ada", "age": 32})
    result = db.sql(
        "SELECT name, age FROM people WHERE age >= ? ORDER BY age DESC LIMIT 10", [18]
    )
    print(result["rows"])
