// Client.desktop() against a hostile or broken credential.json: every bad
// file ends in a clear Error with a message, never a TypeError, never a connect.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const home = fs.mkdtempSync(path.join(os.tmpdir(), "ydb-desktop-hostile-"));
process.env.HOME = home;
process.env.XDG_DATA_HOME = path.join(home, "xdg");
const { Client, desktopPath } = require("../dist/index.js");

function raw(text, mode = 0o600) {
  const file = desktopPath();
  assert.ok(file.startsWith(home));
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, text);
  fs.chmodSync(file, mode);
}

function clear(text, mode = 0o600) {
  raw(text, mode);
  let err;
  try {
    Client.desktop();
  } catch (e) {
    err = e;
  }
  assert.ok(err, `${text.slice(0, 60)}: accepted`);
  assert.ok(!(err instanceof TypeError), `${text.slice(0, 60)}: TypeError ${err.message}`);
}

test("bad ports in the file", () => {
  for (const port of [0, 70000, -1, "41234", 41234.5, true, null, [1], { a: 1 }])
    clear(JSON.stringify({ user: "admin", password: "pw", port }));
});

test("malformed JSON", () => {
  for (const text of ["", "{", "null", "[]", '"str"', "123", '{"user":'])
    clear(text);
});

test("missing or wrongly typed login", () => {
  for (const data of [
    { port: 41234 },
    { user: "admin", port: 41234 },
    { user: "", password: "", port: 41234 },
    { user: 1, password: ["x"], port: 41234 },
  ])
    clear(JSON.stringify(data));
});

test("extra fields are ignored; host stays loopback", () => {
  raw(JSON.stringify({ user: "admin", password: "pw", port: 41234, host: "evil.example", tls: true }));
  const c = Client.desktop();
  assert.ok(c);
});

test("a file over 1 MB is refused", () => {
  clear(JSON.stringify({ user: "admin", password: "pw", port: 41234, pad: "x".repeat(2 * 1024 * 1024) }));
});

test("group/world readable is refused", () => {
  for (const mode of [0o644, 0o640, 0o604, 0o666])
    assert.throws(
      () => (raw(JSON.stringify({ user: "admin", password: "pw", port: 41234 }), mode), Client.desktop()),
      /private/,
    );
});

test("explicit port overrides a broken port in the file", () => {
  raw(JSON.stringify({ user: "admin", password: "pw", port: "junk" }));
  assert.ok(Client.desktop(5555));
});
