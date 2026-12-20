// Run with `node --test` in vscode-flock (or `npm test`).
"use strict";

const test = require("node:test");
const assert = require("node:assert");
const docs = require("../lib/docs");
const data = require("../std-docs.json");

const index = docs.createIndex(data);
const names = (es) => es.map(docs.qualifiedName).sort();
const imports = (text) => docs.parseImports(text);

// The [start, end) of `word` in `line` (its first occurrence after `from`).
function at(line, word, from = 0) {
  const start = line.indexOf(word, from);
  return [start, start + word.length];
}

test("hover on list.slice shows that function", () => {
  const line = "let ys = list.slice(xs, 0, 2)";
  const found = docs.hoverEntries(index, line, ...at(line, "slice"), imports("import std.list"));
  assert.deepStrictEqual(names(found), ["list.slice"]);
  assert.match(docs.hoverMarkdown(found[0]), /list\.slice\[T\]\(xs: \[T\], start: int, end: int\) -> \[T\]/);
});

test("hover on a method call matches by name in the imported modules", () => {
  const line = "let ys = xs.slice(0, 2)";
  const both = docs.hoverEntries(index, line, ...at(line, "slice"), imports("import std.list\nimport std.string"));
  assert.deepStrictEqual(names(both), ["list.slice", "string.slice"]);
  const one = docs.hoverEntries(index, line, ...at(line, "slice"), imports("import std.list"));
  assert.deepStrictEqual(names(one), ["list.slice"]);
});

test("hover on a built-in", () => {
  const line = "show(len(xs))";
  assert.deepStrictEqual(names(docs.hoverEntries(index, line, ...at(line, "len"), imports(""))), ["len"]);
});

test("hover on an unknown word shows nothing", () => {
  const line = "let total = 3";
  assert.deepStrictEqual(docs.hoverEntries(index, line, ...at(line, "total"), imports("import std.list")), []);
});

test("completion after `list.` lists that module's functions", () => {
  const { entries: found, method } = docs.completionEntries(index, "let ys = list.", imports("import std.list"));
  assert.strictEqual(method, false);
  assert.ok(found.length > 10);
  assert.ok(found.every((e) => e.module === "list"));
  assert.ok(found.some((e) => e.name === "slice"));
});

test("built-ins are offered without a dot", () => {
  const found = docs.completionEntries(index, "let n = le", imports("")).entries;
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

// QA on #59: hover and completion read imports as module names only.
test("parseImports reads aliases, `.{...}` names and project modules", () => {
  const im = docs.parseImports('import std.list as l\nimport std.string.{join, split}\nimport "game/util"\nimport "ui/util" as ui\n');
  assert.deepStrictEqual([...im.modules], [["l", "list"], ["string", "string"]]);
  assert.deepStrictEqual([...im.names], [["join", "string"], ["split", "string"]]);
  assert.deepStrictEqual([...im.project].sort(), ["ui", "util"]);
});

test("hover on a bare std name needs it in `.{...}`", () => {
  const line = "show(sum(xs))";
  assert.deepStrictEqual(docs.hoverEntries(index, line, ...at(line, "sum"), imports("import std.list")), []);
  assert.deepStrictEqual(names(docs.hoverEntries(index, line, ...at(line, "sum"), imports("import std.list.{sum}"))), ["list.sum"]);
});

test("hover after a module alias", () => {
  const line = "let ys = l.sort(xs)";
  assert.deepStrictEqual(names(docs.hoverEntries(index, line, ...at(line, "sort"), imports("import std.list as l"))), ["list.sort"]);
});

test("contextAt tells code, strings and comments apart", () => {
  const line = 'let u = "a//b {x} {{y}}" // note';
  assert.strictEqual(docs.contextAt(line, 4), "code");
  assert.strictEqual(docs.contextAt(line, 11), "string");
  assert.strictEqual(docs.contextAt(line, 16), "code"); // inside {x}
  assert.strictEqual(docs.contextAt(line, 21), "string"); // {{y}} is text
  assert.strictEqual(docs.contextAt(line, 30), "comment");
  assert.strictEqual(docs.contextAt('"a\\"" x', 7), "code");
});

test("callSnippet after a value leaves out the first parameter", () => {
  const slice = data.std.find((e) => e.module === "list" && e.name === "slice");
  assert.strictEqual(docs.callSnippet(slice, true), "slice(${1:start}, ${2:end})");
  assert.strictEqual(docs.callSnippet(slice), "slice(${1:xs}, ${2:start}, ${3:end})");
});
