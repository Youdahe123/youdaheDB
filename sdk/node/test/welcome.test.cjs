// The one-time welcome a person sees the first time they use the SDK.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");

const dist = path.join(__dirname, "..", "dist", "index.js");
// stderr is a TTY only when the child inherits one, so the child fakes it
const script = `process.stderr.isTTY = process.env.FAKE_TTY === "1";
const { Client } = require(${JSON.stringify(dist)}); new Client().close();`;

function run(env) {
  const base = { ...process.env };
  delete base.CI;
  delete base.YOUDAHEDB_NO_WELCOME;
  return spawnSync(process.execPath, ["-e", script], {
    env: { ...base, ...env },
    encoding: "utf8",
  }).stderr;
}

test("shown once, only in a terminal, never in CI or when switched off", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ydb-welcome-"));
  const env = { XDG_CONFIG_HOME: dir, APPDATA: dir, FAKE_TTY: "1" };
  assert.strictEqual(run({ ...env, CI: "true" }), "");
  assert.strictEqual(run({ ...env, YOUDAHEDB_NO_WELCOME: "1" }), "");
  assert.strictEqual(run({ ...env, FAKE_TTY: "0" }), "");
  assert.match(run(env), /go build some cool sh\*t/);
  assert.strictEqual(run(env), "");
});

test("an unwritable config dir stays quiet", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ydb-welcome-"));
  const blocker = path.join(dir, "file");
  fs.writeFileSync(blocker, "");
  assert.strictEqual(run({ XDG_CONFIG_HOME: blocker, APPDATA: blocker, FAKE_TTY: "1" }), "");
});
