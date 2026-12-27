// Batch writes: what is refused before sending, and an older server.
const test = require("node:test");
const assert = require("node:assert/strict");
const net = require("node:net");
process.env.YOUDAHEDB_NO_WELCOME = "1";
const { Client, ProtocolError } = require("../dist/index.js");

// speaks protocol v3: answers Hello and PING, and records every kind
async function oldServer(t) {
  const kinds = [];
  const server = net.createServer((socket) => {
    let buf = Buffer.alloc(0);
    socket.on("error", () => {});
    socket.on("data", (d) => {
      buf = Buffer.concat([buf, d]);
      while (buf.length >= 4 && buf.length >= 4 + buf.readUInt32LE()) {
        const frame = buf.subarray(0, 4 + buf.readUInt32LE());
        buf = buf.subarray(frame.length);
        const kind = frame[4];
        kinds.push(kind);
        const body = Buffer.from(kind === 1 ? [3, 0, 0, 0, 0, 0] : []);
        const head = Buffer.alloc(10);
        head.writeUInt32LE(body.length + 6);
        head[4] = { 1: 129, 2: 130 }[kind] ?? 132;
        frame.copy(head, 6, 6, 10);
        socket.write(Buffer.concat([head, body]));
      }
    });
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const db = new Client({ port: server.address().port, poolSize: 1 });
  t.after(() => {
    db.close();
    server.close();
  });
  return { db, kinds };
}

test("an older server still works but gets no batch", async (t) => {
  const { db, kinds } = await oldServer(t);
  await db.ping();
  await assert.rejects(
    db.batch([["put", "k", "v"]]),
    (e) => e instanceof ProtocolError && /update it/.test(e.message),
  );
  await db.ping();
  assert.ok(!kinds.includes(8));
});

test("bad batches are refused before anything is sent", async (t) => {
  const { db, kinds } = await oldServer(t);
  const good = ["put", "k", "v"];
  for (const bad of [["put", "k"], ["insert", "c", "x", {}], ["toString"]])
    await assert.rejects(db.batch([good, bad]), /batch op 1/);
  await assert.rejects(db.batch(Array(10001).fill(good)), /10000/);
  await db.batch([]);
  assert.deepEqual(kinds, []);
});
