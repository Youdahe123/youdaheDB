# Local SDK development

Build from the repository root with Rust, Python 3.9+ and Node 18+.

```sh
cargo build --release --locked --bin youdahedb-server
npm ci --prefix sdk/node
npm run build --prefix sdk/node
PYTHONPATH=sdk/python python3 sdk/conformance.py
python3 -m pip wheel --no-deps ./sdk/python
npm pack ./sdk/node
```

The shared fixture runs Python and Node against fresh local databases with
and without SCRAM. Tests cover SQL and document interoperability, constraints,
cursor paging, graph data, traversal, errors, pooling and asyncio.
See [Python](python/README.md), [Node](node/README.md) and [SQL](../docs/sql.md).
The example programs in examples/python and examples/node write a sample
record named ada in a people collection. Use a fresh project.
