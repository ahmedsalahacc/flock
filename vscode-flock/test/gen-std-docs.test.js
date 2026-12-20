// Run with `node --test` in vscode-flock (or `npm test`).
"use strict";

const test = require("node:test");
const assert = require("node:assert");
const fs = require("fs");
const path = require("path");
const { generate, parseModule } = require("../scripts/gen-std-docs");

const EXT_DIR = path.join(__dirname, "..");
const STD_DIR = path.join(EXT_DIR, "..", "std");

test("list.slice has its signature and comment", () => {
  const { std } = generate();
  const slice = std.find((e) => e.module === "list" && e.name === "slice");
  assert.ok(slice, "list.slice is listed");
  assert.strictEqual(slice.signature, "slice[T](xs: [T], start: int, end: int) -> [T]");
  assert.match(slice.doc, /up to \(not including\) `end`/);
});

test("every pub fn in std/*.flk is listed, with a description", () => {
  const { std } = generate();
  for (const f of fs.readdirSync(STD_DIR).filter((f) => f.endsWith(".flk"))) {
    const module = path.basename(f, ".flk");
    const text = fs.readFileSync(path.join(STD_DIR, f), "utf8");
    const names = [...text.matchAll(/^pub (?:extern )?fn (\w+)/gm)].map((m) => m[1]);
    for (const name of names) {
      const e = std.find((x) => x.module === module && x.name === name && x.kind === "function");
      assert.ok(e, `std.${module}.${name} is listed`);
      assert.ok(e.doc.length > 0, `std.${module}.${name} has a description`);
    }
  }
});

test("signatures stop at the body, also after a map return type", () => {
  const out = parseModule("m", "// Doc\n// more.\npub fn f(m: {str: int}) -> {str: int} { return m }\nfn hidden() {}\npub let k = 2\n");
  assert.deepStrictEqual(out, [
    { module: "m", name: "f", kind: "function", signature: "f(m: {str: int}) -> {str: int}", doc: "Doc more." },
    { module: "m", name: "k", kind: "constant", signature: "k = 2", doc: "" },
  ]);
});

test("built-ins are listed", () => {
  const { builtins } = generate();
  for (const name of ["len", "push", "map", "show", "get", "assert_eq"]) {
    assert.ok(builtins.some((b) => b.name === name), name);
  }
});

test("snippets come from the same data", () => {
  const snippets = JSON.parse(generate().snippets);
  assert.deepStrictEqual(snippets["list.sum"].body, "list.sum(${1:xs})");
  assert.strictEqual(snippets["list.sum"].prefix, "sum");
});

test("the committed std-docs.json and snippets are up to date", () => {
  const out = generate();
  const read = (p) => fs.readFileSync(path.join(EXT_DIR, p), "utf8").replace(/\r\n/g, "\n");
  assert.strictEqual(read("std-docs.json"), out.json, "run `node scripts/gen-std-docs.js`");
  assert.strictEqual(read("snippets/flock.json"), out.snippets, "run `node scripts/gen-std-docs.js`");
});
