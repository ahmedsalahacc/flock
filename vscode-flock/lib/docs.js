// Lookups for hover and completion, kept free of the `vscode` module so
// they can be tested with plain Node (see test/).
//
// There is no checker here: `xs.slice(...)` (method syntax) is matched by
// name only, so it can show both `list.slice` and `string.slice`.

"use strict";

// The parameter names in a signature such as
// `slice[T](xs: [T], start: int, end: int) -> [T]` -> ["xs", "start", "end"].
function paramNames(signature) {
  const open = signature.indexOf("(");
  if (open < 0) return [];
  let depth = 0;
  let cur = "";
  const parts = [];
  for (const c of signature.slice(open + 1)) {
    if (depth === 0 && c === ")") break;
    if ("([{".includes(c)) depth++;
    if (")]}".includes(c)) depth--;
    if (depth === 0 && c === ",") {
      parts.push(cur);
      cur = "";
    } else {
      cur += c;
    }
  }
  parts.push(cur);
  return parts
    .map((p) => p.split(":")[0].replace("...", "").trim())
    .filter((p) => p.length > 0);
}

function createIndex(data) {
  const modules = new Map();
  const std = new Map();
  for (const e of data.std) {
    if (!modules.has(e.module)) modules.set(e.module, []);
    modules.get(e.module).push(e);
    if (!std.has(e.name)) std.set(e.name, []);
    std.get(e.name).push(e);
  }
  const builtins = new Map(data.builtins.map((b) => [b.name, b]));
  return { modules, std, builtins };
}

// The std modules a file imports (`import std.list`, `import std.list.{sum}`).
function importedModules(text) {
  const out = new Set();
  const re = /^\s*import\s+std\.(\w+)/gm;
  let m;
  while ((m = re.exec(text)) !== null) out.add(m[1]);
  return out;
}

function inImported(entries, imported) {
  return entries.filter((e) => imported.has(e.module));
}

// What the word from `start` to `end` in `line` may refer to.
function hoverEntries(index, line, start, end, imported) {
  const word = line.slice(start, end);
  const before = line.slice(0, start);
  const dotted = /(\w+)\s*\.\s*$/.exec(before);
  if (dotted && index.modules.has(dotted[1])) {
    // `list.slice`
    return index.modules.get(dotted[1]).filter((e) => e.name === word);
  }
  const builtin = index.builtins.has(word) ? [index.builtins.get(word)] : [];
  if (dotted) {
    // Method syntax, `xs.slice(...)`: any imported std function of that name.
    return inImported(index.std.get(word) || [], imported).concat(builtin);
  }
  if (builtin.length > 0) return builtin;
  // `sum(...)` after `import std.list.{sum}`.
  return inImported(index.std.get(word) || [], imported);
}

// What to offer, given the text of the line up to the cursor.
function completionEntries(index, before, imported) {
  const dotted = /(\w+)\s*\.\s*(\w*)$/.exec(before);
  if (dotted && index.modules.has(dotted[1])) return index.modules.get(dotted[1]);
  if (dotted) {
    // Method syntax: functions from the imported std modules, and built-ins.
    const out = [];
    for (const m of imported) out.push(...(index.modules.get(m) || []).filter((e) => e.kind === "function"));
    return out.concat([...index.builtins.values()]);
  }
  return [...index.builtins.values()];
}

function qualifiedName(entry) {
  return entry.module ? `${entry.module}.${entry.name}` : entry.name;
}

// The signature as shown in hovers: `list.slice[T](xs: [T], ...) -> [T]`.
function displaySignature(entry) {
  return entry.module ? `${entry.module}.${entry.signature}` : entry.signature;
}

function hoverMarkdown(entry) {
  const where = entry.module ? `std.${entry.module}` : "built-in";
  return "```flock\n" + displaySignature(entry) + "\n```\n" + (entry.doc ? entry.doc + "\n\n" : "") + `*${where}*`;
}

// Snippet text for a call: `slice(${1:xs}, ${2:start}, ${3:end})`.
function callSnippet(entry) {
  if (entry.kind === "constant") return entry.name;
  const args = paramNames(entry.signature).map((p, i) => `\${${i + 1}:${p}}`).join(", ");
  return `${entry.name}(${args})`;
}

module.exports = {
  paramNames,
  createIndex,
  importedModules,
  hoverEntries,
  completionEntries,
  qualifiedName,
  displaySignature,
  hoverMarkdown,
  callSnippet,
};
