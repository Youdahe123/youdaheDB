// Client.desktop(): the login and port the desktop app saves.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const net = require("node:net");

const home = fs.mkdtempSync(path.join(os.tmpdir(), "ydb-desktop-"));
process.env.HOME = home;
process.env.XDG_DATA_HOME = path.join(home, "xdg");
const { Client, desktopPath } = require("../dist/index.js");

function write(data, mode = 0o600) {
  const file = desktopPath();
  assert.ok(file.startsWith(home));
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify(data));
  fs.chmodSync(file, mode);
}

async function closedPort() {
  const s = net.createServer();
  await new Promise((r) => s.listen(0, "127.0.0.1", r));
  const { port } = s.address();
  await new Promise((r) => s.close(r));
  return port;
}

// a listener that counts connections and hangs up on them
async function listener() {
  let hits = 0;
  const s = net.createServer((sock) => {
    hits++;
    sock.destroy();
  });
  await new Promise((r) => s.listen(0, "127.0.0.1", r));
  return { port: s.address().port, hits: () => hits, close: () => new Promise((r) => s.close(r)) };
}

test.after(() => fs.rmSync(home, { recursive: true, force: true }));

test("the port comes from the file", async () => {
  const l = await listener();
  write({ user: "admin", password: "pw", port: l.port, pid: 1, version: "0.1.5" });
  const db = Client.desktop();
  await assert.rejects(db.ping());
  db.close();
  assert.ok(l.hits() >= 1);
  await l.close();
});

test("an explicit port overrides the file", async () => {
  const l = await listener();
  write({ user: "admin", password: "pw", port: await closedPort() });
  const db = Client.desktop(l.port);
  await assert.rejects(db.ping(), (e) => !/open the app/.test(e.message));
  db.close();
  assert.ok(l.hits() >= 1);
  await l.close();
});

test("a file without a port asks to update the app", () => {
  write({ user: "admin", password: "pw" });
  assert.throws(() => Client.desktop(), /Update the youdaheDB app or pass the port from Status/);
  Client.desktop(5555).close(); // the port from Status still works
});

test("a refused connection says to open the app", async () => {
  write({ user: "admin", password: "pw", port: await closedPort() });
  const db = Client.desktop();
  await assert.rejects(db.ping(), (e) => {
    assert.match(e.message, /youdaheDB isn't running — open the app/);
    assert.equal(e.code, "ECONNREFUSED");
    return true;
  });
  db.close();
});

test("the login must be private", () => {
  write({ user: "admin", password: "pw", port: 4000 }, 0o644);
  assert.throws(() => Client.desktop(), /must be private/);
});

test("a bad port argument is refused", () => {
  write({ user: "admin", password: "pw", port: 4000 });
  for (const bad of [0, 70000, 1.5]) assert.throws(() => Client.desktop(bad), RangeError);
});

test("a restart on a new port is followed", async () => {
  const l = await listener();
  write({ user: "admin", password: "pw", port: await closedPort() });
  const db = Client.desktop();
  // the app restarts: same file, new port
  write({ user: "admin", password: "pw2", port: l.port });
  await assert.rejects(db.ping(), (e) => !/open the app/.test(e.message));
  db.close();
  assert.ok(l.hits() >= 1);
  await l.close();
});

test("an explicit port is never swapped for the file's", async () => {
  const l = await listener();
  write({ user: "admin", password: "pw", port: l.port });
  const db = Client.desktop(await closedPort());
  await assert.rejects(db.ping(), /open the app/);
  db.close();
  assert.equal(l.hits(), 0);
  await l.close();
});

test("no file says install or open the app", () => {
  fs.rmSync(desktopPath(), { force: true });
  assert.throws(() => Client.desktop(), (e) => /Install or open the youdaheDB app/.test(e.message) && e.code === "ENOENT");
});
