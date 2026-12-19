// Run with `node --test` in vscode-flock (or `npm test`).
"use strict";

const test = require("node:test");
const assert = require("node:assert");
const docs = require("../lib/docs");
const data = require("../std-docs.json");

const index = docs.createIndex(data);
const names = (es) => es.map(docs.qualifiedName).sort();

// The [start, end) of `word` in `line` (its first occurrence after `from`).
function at(line, word, from = 0) {
  const start = line.indexOf(word, from);
  return [start, start + word.length];
}

test("hover on list.slice shows that function", () => {
  const line = "let ys = list.slice(xs, 0, 2)";
  const found = docs.hoverEntries(index, line, ...at(line, "slice"), new Set(["list"]));
  assert.deepStrictEqual(names(found), ["list.slice"]);
  assert.match(docs.hoverMarkdown(found[0]), /list\.slice\[T\]\(xs: \[T\], start: int, end: int\) -> \[T\]/);
});

test("hover on a method call matches by name in the imported modules", () => {
  const line = "let ys = xs.slice(0, 2)";
  const both = docs.hoverEntries(index, line, ...at(line, "slice"), new Set(["list", "string"]));
  assert.deepStrictEqual(names(both), ["list.slice", "string.slice"]);
  const one = docs.hoverEntries(index, line, ...at(line, "slice"), new Set(["list"]));
  assert.deepStrictEqual(names(one), ["list.slice"]);
});

test("hover on a built-in", () => {
  const line = "show(len(xs))";
  assert.deepStrictEqual(names(docs.hoverEntries(index, line, ...at(line, "len"), new Set())), ["len"]);
});

test("hover on an unknown word shows nothing", () => {
  const line = "let total = 3";
  assert.deepStrictEqual(docs.hoverEntries(index, line, ...at(line, "total"), new Set(["list"])), []);
});

test("completion after `list.` lists that module's functions", () => {
  const found = docs.completionEntries(index, "let ys = list.", new Set(["list"]));
  assert.ok(found.length > 10);
  assert.ok(found.every((e) => e.module === "list"));
  assert.ok(found.some((e) => e.name === "slice"));
});

test("built-ins are offered without a dot", () => {
  const found = docs.completionEntries(index, "let n = le", new Set());
  assert.ok(found.some((e) => e.name === "len" && e.kind === "builtin"));
});

test("importedModules reads both import forms", () => {
  const text = "import std.list\nimport std.string.{join, split}\nimport \"geometry\"\n";
  assert.deepStrictEqual([...docs.importedModules(text)].sort(), ["list", "string"]);
});

test("callSnippet and paramNames", () => {
  const sortBy = data.std.find((e) => e.module === "list" && e.name === "sort_by");
  assert.deepStrictEqual(docs.paramNames(sortBy.signature), ["xs", "key"]);
  assert.strictEqual(docs.callSnippet(sortBy), "sort_by(${1:xs}, ${2:key})");
  assert.strictEqual(docs.callSnippet(index.builtins.get("show")), "show(${1:values})");
});
