// Loads extension.js against a small stand-in for the `vscode` module and
// calls its providers. Run with `node --test` in vscode-flock.
"use strict";

const test = require("node:test");
const assert = require("node:assert");
const Module = require("module");

const registered = {};
const fakeVscode = {
  languages: {
    registerHoverProvider: (lang, p) => ((registered.hover = { lang, p }), { dispose() {} }),
    registerCompletionItemProvider: (lang, p, ...triggers) => ((registered.completion = { lang, p, triggers }), { dispose() {} }),
  },
  MarkdownString: class {
    constructor(value) {
      this.value = value;
    }
  },
  Hover: class {
    constructor(contents, range) {
      this.contents = contents;
      this.range = range;
    }
  },
  SnippetString: class {
    constructor(value) {
      this.value = value;
    }
  },
  CompletionItem: class {
    constructor(label, kind) {
      this.label = label;
      this.kind = kind;
    }
  },
  CompletionItemKind: { Function: 2, Constant: 20 },
};

const load = Module._load;
Module._load = function (request, ...rest) {
  return request === "vscode" ? fakeVscode : load.call(this, request, ...rest);
};
const ext = require("../extension");
Module._load = load;

// A one-line document, enough for the providers.
function doc(text) {
  return {
    getText: () => text,
    lineAt: () => ({ text: text.split("\n").pop() }),
    getWordRangeAtPosition(pos) {
      const line = text.split("\n").pop();
      let s = pos.character;
      let e = pos.character;
      while (s > 0 && /\w/.test(line[s - 1])) s--;
      while (e < line.length && /\w/.test(line[e])) e++;
      return s === e ? undefined : { start: { character: s }, end: { character: e } };
    },
  };
}

ext.activate({ subscriptions: [] });

test("the providers are registered for flock, completion on `.`", () => {
  assert.strictEqual(registered.hover.lang, "flock");
  assert.strictEqual(registered.completion.lang, "flock");
  assert.deepStrictEqual(registered.completion.triggers, ["."]);
});

test("hover on list.slice", () => {
  const text = "import std.list\nlet ys = list.slice(xs, 0, 2)";
  const h = registered.hover.p.provideHover(doc(text), { line: 1, character: 16 });
  assert.match(h.contents.value, /list\.slice\[T\]\(xs: \[T\], start: int, end: int\) -> \[T\]/);
});

test("completion after list.", () => {
  const text = "import std.list\nlet s = list.";
  const items = registered.completion.p.provideCompletionItems(doc(text), { line: 1, character: 13 });
  const sum = items.find((i) => i.label === "sum");
  assert.ok(sum);
  assert.strictEqual(sum.insertText.value, "sum(${1:xs})");
  assert.strictEqual(sum.detail, "list.sum[T: num](xs: [T]) -> T");
});

// QA on #59: after a value, completion offered the full call, so accepting
// `slice` after `words.` wrote `words.slice(${1:xs}, ...)`, a check error.
test("completion after a value leaves out the value's parameter", () => {
  const text = "import std.list\nlet s = words.";
  const items = registered.completion.p.provideCompletionItems(doc(text), { line: 1, character: 14 });
  const insert = (name) => items.find((i) => i.label === name).insertText.value;
  assert.strictEqual(insert("sum"), "sum()");
  assert.strictEqual(insert("slice"), "slice(${1:start}, ${2:end})");
  assert.strictEqual(insert("push"), "push(${1:v})");
  // Nothing that can't take the value: `clock()` has no parameters.
  assert.ok(!items.some((i) => i.label === "clock"));
});

test("completion after a module alias lists that module", () => {
  const text = "import std.list as l\nlet s = l.";
  const items = registered.completion.p.provideCompletionItems(doc(text), { line: 1, character: 10 });
  assert.ok(items.length > 10);
  assert.ok(items.every((i) => i.detail.startsWith("list.")));
  assert.strictEqual(items.find((i) => i.label === "sum").insertText.value, "sum(${1:xs})");
});

test("no completion after a project module, a number, or in strings and comments", () => {
  const offer = (text) => registered.completion.p.provideCompletionItems(doc(text), { line: 0, character: text.split("\n").pop().length });
  assert.strictEqual(offer('import "game/util"\nutil.').length, 0);
  assert.strictEqual(offer("let x = 3.").length, 0);
  assert.strictEqual(offer("// see list."), undefined);
  assert.strictEqual(offer('let u = "list.'), undefined);
  // `//` inside a string isn't a comment, and a string's `{...}` is code.
  assert.ok(offer('let u = "http://x"; list.').length > 10);
  assert.ok(offer('import std.list\nlet u = "{list.').length > 10);
});

test("no hover inside a string or a comment", () => {
  const hover = (text, character) => registered.hover.p.provideHover(doc(text), { line: 0, character });
  assert.strictEqual(hover('show("fold")', 7), undefined);
  assert.strictEqual(hover("// fold the list", 4), undefined);
  assert.ok(hover('show("{fold(xs, 0, f)}")', 8));
});
