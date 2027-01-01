# SQL in youdaheDB

SQL runs on the same local server as documents. In the desktop Query tab run
one statement per line. In the standalone CLI use
`youdahedb-cli sql 'SELECT * FROM people WHERE age >= ?' '[18]'`.
Both [Python](../sdk/python/README.md) and [TypeScript](../sdk/node/README.md)
support positional parameters. Pass values separately. Bindings never become
identifiers or operators.

```sql
CREATE TABLE people (id TEXT PRIMARY KEY, name TEXT, age INTEGER)
INSERT INTO people (id, name, age) VALUES ('a', 'Ada', 32)
SELECT id, name FROM people WHERE age >= 18 AND age < 50 ORDER BY age DESC LIMIT 10
UPDATE people SET age = 33 WHERE id = 'a'
DELETE FROM people WHERE id = 'a'
```

Each statement returns a JSON object containing `rows`, `scanned` and
`affected`. Counts describe this statement. Writes are durable, independent
single-key operations. Never assume that a lost response means a write failed.

- Keywords ignore case. Identifiers preserve case and use ASCII letters,
  digits and underscores, starting with a letter or underscore. Up to 64
  characters. Double a single quote inside a string, for example `'O''Reilly'`.
- CREATE TABLE supports IF NOT EXISTS. Declare an id of type TEXT or INTEGER.
  Other columns support TEXT, INTEGER (INT), REAL, BOOLEAN and JSON. SQL
  checks supplied fields. Non-key fields may be absent or null. The document
  API remains schemaless. Use matching document IDs and column types when
  mixing APIs. Existing document collections are directly queryable using
  text IDs. The virtual id column always refers to the storage key.
- INSERT takes a column list and one VALUES tuple. UPDATE and DELETE require
  WHERE id = value. UPDATE assigns null as a value. The documents API's
  merge patch instead removes fields assigned null.
- SELECT accepts * or a column list, comparisons (=, !=, <>, <, <=, >, >=)
  joined by AND, one ORDER BY column (ASC or DESC), and LIMIT 0–1000
  (default 1000). Null comparisons never match. Results follow storage key
  order unless sorted. Pages read during scans are not a snapshot.
- An error about one place in a statement starts with `line L, column C: `.
  Up to 0.1.9 only syntax errors do. Both count from 1, and a column is one Unicode character. Errors about the
  whole statement, such as a scan limit, have no position.
- Closing the connection stops a running SELECT at its next page. A stretch of
  recently deleted rows counts as one page, however long. Writes always finish.
  Servers up to 0.1.9 finish the SELECT too.
- SQL currently scans collections and keeps at most LIMIT matching rows.
  Use SDK find for indexed lookups. A scan is limited to one million rows,
  a 32 MiB retained-row budget and a 4 MiB result. A statement is at most
  64 KiB. Joins, aggregates, multi-statement transactions and the PostgreSQL
  protocol are outside this subset.
