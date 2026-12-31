import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { DOC, parts, render } from "../scripts/architecture-doc.mjs";

const root = new URL("../", import.meta.url);
const read = (p) => readFileSync(new URL(p, root), "utf8");
const { P, tours } = parts();
const page = read("web/docs.html"), map = read("web/docs-map.js");

test("docs: architecture.md matches the map's parts", () => {
  const doc = readFileSync(DOC, "utf8");
  assert.equal(doc, render(doc), "run: node scripts/architecture-doc.mjs");
});

test("docs: every part is whole, drawn and placed on the map", () => {
  for (const [id, p] of Object.entries(P)) {
    for (const k of ["name", "layer", "tag", "line", "cap", "why"]) assert.ok(p[k], `${id}.${k}`);
    assert.ok(["run", "built", "wip", "plan"].includes(p.status), id);
    assert.ok(p.steps.length && p.nums.length && p.links.length && p.h > 0, id);
    assert.doesNotMatch(p.draw(), /undefined|NaN/, id);
    assert.match(map, new RegExp(`^  ${id}: \\[`, "m"), `${id} has no place on the map`);
  }
});

test("docs: tours and links go to parts and sections that exist", () => {
  for (const t of tours) for (const [id] of t.steps) assert.ok(P[id], `${t.id}: ${id}`);
  for (const f of ["web/docs.html", "web/start.html", "web/docs-map.js"]) {
    for (const [, id] of read(f).matchAll(/href="#map-(\w+)"/g)) assert.ok(P[id], `${f}: #map-${id}`);
    for (const [, id] of read(f).matchAll(/href="docs\.html#([\w-]+)"/g)) assert.match(page, new RegExp(`id="${id}"`), `${f}: #${id}`);
  }
  for (const [, id] of page.matchAll(/href="#([\w-]+)"/g)) if (!id.startsWith("map-")) assert.match(page, new RegExp(`id="${id}"`), id);
});

test("docs: links into the repository point at files that exist", () => {
  const later = ["docs/raft.md"]; // arrives with #232
  const all = [page, map, ...Object.values(P).flatMap((p) => p.links.map(([, u]) => u))].join("\n");
  for (const [, f] of all.matchAll(/youdaheDB\/(?:blob|tree)\/main\/([\w./-]+)/g))
    if (!later.includes(f)) assert.ok(existsSync(new URL(f, root)), f);
});
