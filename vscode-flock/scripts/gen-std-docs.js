#!/usr/bin/env node
// Generates std-docs.json and snippets/flock.json from the standard library
// sources (std/*.flk) and the built-in list below.
//
//   node vscode-flock/scripts/gen-std-docs.js     (from the repo root)
//
// A `cargo test` check (editor_std_docs_are_up_to_date in src/modules.rs)
// fails when std-docs.json no longer matches std/*.flk.

"use strict";

const fs = require("fs");
const path = require("path");
const { paramNames } = require("../lib/docs");

const EXT_DIR = path.join(__dirname, "..");
const REPO_ROOT = path.join(EXT_DIR, "..");

// The built-in functions (src/check.rs BUILTINS), with the signatures and
// descriptions from docs/LANGUAGE.md ("Built-in functions", "Maps and sets")
// and docs/STDLIB.md. "iterable" means an array, range or string.
const BUILTINS = [
  ["show", "show(values...) -> ()", "Prints the values separated by spaces, then a newline. Strings print without quotes (but are quoted inside arrays)."],
  ["len", "len(xs: iterable) -> int", "Number of elements, characters, or numbers in a range; for a map or set, the number of entries."],
  ["map", "map[A, B](xs: iterable of A, f: fn(A) -> B) -> [B]", "New array of `f(x)` for each element."],
  ["filter", "filter[A](xs: iterable of A, f: fn(A) -> bool) -> [A]", "New array of the elements where `f(x)` is true."],
  ["reduce", "reduce[A](xs: iterable of A, f: fn(A, A) -> A) -> A", "Combines elements left to right, starting from the first: `reduce([1,2,3], f)` is `f(f(1, 2), 3)`. Runtime error on an empty array."],
  ["fold", "fold[A, B](xs: iterable of A, start: B, f: fn(B, A) -> B) -> B", "Like `reduce` but starts from `start`. Works on empty arrays. The result can be a different type from the elements."],
  ["push", "push[A](xs: [A], v: A) -> [A]", "New array with `v` added at the end. The original is unchanged. `xs = push(xs, v)` grows in place, so building an array in a loop is linear."],
  ["str", "str(x: any) -> str", "Text form of any value (same as `show` prints it)."],
  ["int", "int(x: int | float | bool | str) -> int", "Float: drops the fraction (`int(-3.9)` is `-3`). Bool: `1`/`0`. String: parses it (runtime error if it isn't a number)."],
  ["float", "float(x: int | float | str) -> float", "Converts to a float."],
  ["abs", "abs(x: number) -> number", "The absolute value, of the same type."],
  ["sqrt", "sqrt(x: number) -> float", "Square root; `NaN` for a negative number."],
  ["exp", "exp(x: number) -> float", "e to the power `x`; `inf` for a large number."],
  ["pow", "pow(a: number, b: number) -> number", "`a` to the power `b`: an int if both are ints, else a float. An int power must not be negative."],
  ["min", "min(a: number, b: number) -> number", "The smaller: an int if both are ints, else a float. For a whole array: `reduce(xs, min)`."],
  ["max", "max(a: number, b: number) -> number", "The larger: an int if both are ints, else a float. For a whole array: `reduce(xs, max)`."],
  ["type_of", "type_of(x: any) -> str", "The exact type, e.g. `\"[int]\"`, `\"fn(str) -> bool\"`, `\"Point\"`."],
  ["thread_id", "thread_id() -> int", "`0` in the main program; the pod's number inside a pod."],
  ["clock", "clock() -> float", "Seconds since the program started."],
  ["pod_id", "pod_id() -> int", "The operating-system process id (differs inside `pod[isolated]`)."],
  ["exit", "exit(code: int) -> ()", "Ends the current process immediately with that exit code (0 to 255): the whole program, or just the pod inside `pod[isolated]`."],
  ["f32", "f32(x: number | str) -> f32", "Converts to a 32-bit float."],
  ["zip_with", "zip_with[A, B, C](xs: iterable of A, ys: iterable of B, f: fn(A, B) -> C) -> [C]", "New array of `f(x, y)` for each pair of elements. The two must have the same length."],
  ["set", "set[T](xs: iterable of T) -> {T}", "A set of the values in an array, range or string, without duplicates."],
  ["get", "get[K, V](m: {K: V}, k: K) -> Option[V]", "`Some(value)` or `None`."],
  ["insert", "insert[K, V](m: {K: V}, k: K, v: V) -> {K: V}", "A new map with that entry added (or replaced). On a set: `insert(s, x)`."],
  ["remove", "remove[K, V](m: {K: V}, k: K) -> {K: V}", "A new map without the key. On a set: `remove(s, x)`."],
  ["contains", "contains[K, V](m: {K: V}, k: K) -> bool", "Is the key there? Also works on sets (`contains(s, x)`), arrays and strings."],
  ["keys", "keys[K, V](m: {K: V}) -> [K]", "The keys, in key order."],
  ["values", "values[K, V](m: {K: V}) -> [V]", "The values, in key order."],
  ["union", "union[T](a: {T}, b: {T}) -> {T}", "The values in either set."],
  ["intersect", "intersect[T](a: {T}, b: {T}) -> {T}", "The values in both sets."],
  ["difference", "difference[T](a: {T}, b: {T}) -> {T}", "The values in `a` but not in `b`."],
  ["assert", "assert(cond: bool) -> ()", "Stops the program with \"assertion failed\" when `cond` is false."],
  ["assert_eq", "assert_eq[A](a: A, b: A) -> ()", "Stops the program when `a != b`, showing both values."],
];

// The signature of a declaration (the text after `fn `): up to the body's
// `{`, which is at depth 0 and doesn't follow `->` (a map return type,
// `-> {K: V}`, does). Same rule as `std_fns` in src/modules.rs.
function signatureOf(rest) {
  let sig = "";
  let depth = 0;
  for (const c of rest) {
    if (c === "{" && depth === 0 && !sig.trimEnd().endsWith("->")) break;
    if ("([{".includes(c)) depth++;
    if (")]}".includes(c)) depth--;
    sig += c;
  }
  return sig.trim();
}

// The `//` lines directly above line `i`, joined by spaces.
function commentAbove(lines, i) {
  const doc = [];
  for (let j = i - 1; j >= 0; j--) {
    const t = lines[j].trim();
    if (!t.startsWith("//")) break;
    let c = t.slice(2);
    if (c.startsWith(" ")) c = c.slice(1);
    doc.push(c.trimEnd());
  }
  return doc.reverse().join(" ");
}

// The public functions and constants of one std module's source.
function parseModule(module, text) {
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  const out = [];
  lines.forEach((line, i) => {
    const fn = /^pub (?:extern )?fn (.*)$/.exec(line);
    if (fn) {
      const name = /^\w+/.exec(fn[1])[0];
      out.push({ module, name, kind: "function", signature: signatureOf(fn[1]), doc: commentAbove(lines, i) });
      return;
    }
    const constant = /^pub let (\w+)\s*=\s*(.*)$/.exec(line);
    if (constant) {
      out.push({ module, name: constant[1], kind: "constant", signature: `${constant[1]} = ${constant[2].trim()}`, doc: commentAbove(lines, i) });
    }
  });
  return out;
}

function generate(stdDir = path.join(REPO_ROOT, "std")) {
  const files = fs.readdirSync(stdDir).filter((f) => f.endsWith(".flk")).sort();
  const std = [];
  for (const f of files) {
    std.push(...parseModule(path.basename(f, ".flk"), fs.readFileSync(path.join(stdDir, f), "utf8")));
  }
  const builtins = BUILTINS.map(([name, signature, doc]) => ({ name, kind: "builtin", signature, doc }));

  // One entry per line, so diffs stay readable (and the Rust check can find them).
  const list = (xs) => xs.map((x) => "    " + JSON.stringify(x)).join(",\n");
  const json =
    "{\n" +
    '  "note": "Generated by scripts/gen-std-docs.js from std/*.flk. Do not edit by hand.",\n' +
    '  "std": [\n' + list(std) + "\n  ],\n" +
    '  "builtins": [\n' + list(builtins) + "\n  ]\n" +
    "}\n";

  const snippets = {};
  for (const e of std) {
    if (e.kind !== "function") continue;
    const args = paramNames(e.signature).map((p, i) => `\${${i + 1}:${p}}`).join(", ");
    snippets[`${e.module}.${e.name}`] = {
      prefix: e.name,
      body: `${e.module}.${e.name}(${args})`,
      description: `${e.signature}\n\n${e.doc} (needs import std.${e.module})`,
    };
  }
  return { std, builtins, json, snippets: JSON.stringify(snippets, null, 2) + "\n" };
}

if (require.main === module) {
  const out = generate();
  fs.writeFileSync(path.join(EXT_DIR, "std-docs.json"), out.json);
  fs.mkdirSync(path.join(EXT_DIR, "snippets"), { recursive: true });
  fs.writeFileSync(path.join(EXT_DIR, "snippets", "flock.json"), out.snippets);
  const fns = out.std.filter((e) => e.kind === "function").length;
  console.log(`wrote std-docs.json (${fns} std functions, ${out.builtins.length} built-ins) and snippets/flock.json`);
}

module.exports = { generate, parseModule, signatureOf, commentAbove, BUILTINS };
