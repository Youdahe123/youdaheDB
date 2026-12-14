const assert = require("node:assert/strict");
const { Client } = require("./node");
const cases = require("./conformance.json");
const options = { port: +process.env.YDB_PORT, poolSize: 2 };
if (process.env.YDB_PASSWORD)
  Object.assign(options, {
    user: "tester",
    password: process.env.YDB_PASSWORD,
  });
const db = new Client(options);
(async () => {
  for (const [method, args, expected, code] of cases) {
    const name = method.replace(/_(.)/g, (_, c) => c.toUpperCase());
    if (method === "remove_edge") {
      const t = await db.traverse("friends", "a", 2);
      assert.deepEqual(t.paths[1].nodes, ["a", "b", "c"]);
    }
    for (let i = 0; ; i++) {
      try {
        const actual = await db[name](...args);
        assert.equal(code, undefined, method);
        if (expected !== undefined) assert.deepEqual(actual, expected, method);
        break;
      } catch (e) {
        if (e.code === 13 && i < 100) {
          await new Promise((r) => setTimeout(r, 30));
          continue;
        }
        if (!code || e.code !== code) throw e;
        break;
      }
    }
  }
  await Promise.all(Array.from({ length: 15 }, () => db.ping()));
  const first = await db.nodes("friends", { limit: 1 });
  assert.equal(
    (await db.nodes("friends", { after: first.next })).rows[0][0],
    "b",
  );
  console.log("Node conformance passed");
})()
  .catch((e) => {
    console.error(e);
    process.exitCode = 1;
  })
  .finally(() => db.close());
