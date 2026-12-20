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

// A file's imports:
// - `modules`: the name each std module is used by (`list`, or `l` after
//   `import std.list as l`) -> the module;
// - `names`: names imported alone with `.{sum, reverse}` -> their module;
// - `project`: the names project modules are used by (`util` for
//   `import "game/util"`), whose functions aren't known here.
function parseImports(text) {
  const modules = new Map();
  const names = new Map();
  const project = new Set();
  const re = /^\s*import\s+(?:std\.(\w+)|"([^"]*)")(?:\s*\.\s*\{([^}]*)\})?(?:\s+as\s+(\w+))?/gm;
  let m;
  while ((m = re.exec(text)) !== null) {
    const [, std, path, items, alias] = m;
    if (std) {
      modules.set(alias || std, std);
      for (const n of (items || "").split(",")) {
        if (n.trim()) names.set(n.trim(), std);
      }
    } else {
      project.add(alias || path.split("/").pop());
    }
  }
  return { modules, names, project };
}

// The std modules a file imports, by module name.
function importedModules(text) {
  return new Set(parseImports(text).modules.values());
}

// Where position `pos` of `line` is: in "code" (also inside a string's
// `{...}`), in a "string", or in a "comment".
function contextAt(line, pos) {
  const stack = ["code"];
  let i = 0;
  while (i < pos && i < line.length) {
    const c = line[i];
    const top = stack[stack.length - 1];
    if (top === "string") {
      if (c === "\\") i += 2;
      else if (c === "{" && line[i + 1] === "{") i += 2;
      else if (c === "{") (stack.push("code"), i++);
      else if (c === '"') (stack.pop(), i++);
      else i++;
      continue;
    }
    if (c === "/" && line[i + 1] === "/") return "comment";
    if (c === '"') stack.push("string");
    else if (c === "{") stack.push("code");
    else if (c === "}" && stack.length > 1) stack.pop();
    i++;
  }
  return stack[stack.length - 1] === "string" ? "string" : "code";
}

// The std module `name.` refers to, `null` if it's a project module, and
// `undefined` if it's neither (a value: method syntax).
function moduleBefore(index, name, imports) {
  if (imports.modules.has(name)) return imports.modules.get(name);
  if (imports.project.has(name)) return null;
  // Not imported (yet): still offer `list.` before `import std.list`.
  if (index.modules.has(name)) return name;
  return undefined;
}

// What the word from `start` to `end` in `line` may refer to.
function hoverEntries(index, line, start, end, imports) {
  const word = line.slice(start, end);
  const before = line.slice(0, start);
  const dotted = /(\w+)\s*\.\s*$/.exec(before);
  const builtin = index.builtins.has(word) ? [index.builtins.get(word)] : [];
  if (dotted) {
    const module = moduleBefore(index, dotted[1], imports);
    // `list.slice`, or `l.slice` after `import std.list as l`.
    if (module) return (index.modules.get(module) || []).filter((e) => e.name === word);
    if (module === null) return [];
    // Method syntax, `xs.slice(...)`: any imported std function of that name.
    const mods = new Set(imports.modules.values());
    return (index.std.get(word) || []).filter((e) => mods.has(e.module)).concat(builtin);
  }
  if (builtin.length > 0) return builtin;
  // `sum(...)` only after `import std.list.{sum}`.
  const module = imports.names.get(word);
  return module ? (index.std.get(word) || []).filter((e) => e.module === module) : [];
}

// What to offer, given the text of the line up to the cursor. `method` is
// true after a value (`xs.`): the value is the call's first argument, so
// its snippet leaves that parameter out.
function completionEntries(index, before, imports) {
  const dotted = /(\w+)\s*\.\s*(\w*)$/.exec(before);
  if (!dotted) {
    const alone = [...imports.names].flatMap(([n, m]) => (index.std.get(n) || []).filter((e) => e.module === m));
    return { entries: [...index.builtins.values()].concat(alone), method: false };
  }
  // `3.` starts a float.
  if (/^\d+$/.test(dotted[1])) return { entries: [], method: false };
  const module = moduleBefore(index, dotted[1], imports);
  if (module) return { entries: index.modules.get(module) || [], method: false };
  if (module === null) return { entries: [], method: false };
  // Method syntax: functions from the imported std modules, and built-ins,
  // that take the value as their first argument.
  const out = [];
  for (const m of new Set(imports.modules.values())) {
    out.push(...(index.modules.get(m) || []).filter((e) => e.kind === "function"));
  }
  const entries = out.concat([...index.builtins.values()]).filter((e) => paramNames(e.signature).length > 0);
  return { entries, method: true };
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

// Snippet text for a call: `slice(${1:xs}, ${2:start}, ${3:end})`, or
// after a value (`method`), without the first parameter:
// `slice(${1:start}, ${2:end})`.
function callSnippet(entry, method = false) {
  if (entry.kind === "constant") return entry.name;
  const params = paramNames(entry.signature).slice(method ? 1 : 0);
  const args = params.map((p, i) => `\${${i + 1}:${p}}`).join(", ");
  return `${entry.name}(${args})`;
}

module.exports = {
  paramNames,
  createIndex,
  parseImports,
  importedModules,
  contextAt,
  hoverEntries,
  completionEntries,
  qualifiedName,
  displaySignature,
  hoverMarkdown,
  callSnippet,
};
