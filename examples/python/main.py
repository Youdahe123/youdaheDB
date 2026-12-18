"""Run with a standalone server, or set YDB_DESKTOP=1 to use the desktop app."""

import os
from youdahedb import Client

db = (
    Client.desktop()
    if os.getenv("YDB_DESKTOP")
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
