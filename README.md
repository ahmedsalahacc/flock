# Flock

A small, clean, functional language where code runs sequentially by default and
**where a call runs is chosen at the call site** (`pod[thread]`, `pod[isolated]`, `pod[gpu]`).
See [docs/LANGUAGE.md](docs/LANGUAGE.md) for the full language reference and [ROADMAP.md](ROADMAP.md) for the plan.

**Current status: Phase 1** — the core sequential language.

## Build and try it

```powershell
cargo test                                      # unit + golden tests
cargo run -- run examples/phase1/fib.flk        # fib(25) = 75025
cargo run -- run examples/phase1/arrays.flk     # map / filter / reduce / sorting
cargo run -- run examples/phase1/snapshots.flk  # values, not variables
cargo run -- run examples/phase1/bad.flk        # a clear scoping error
cargo run -- repl
```

Install `flock` on your PATH so you can drop `cargo run --`:

```powershell
cargo install --path .
flock run examples/phase1/fizzbuzz.flk
```

Syntax highlighting for `.flk` files: see [vscode-flock/README.md](vscode-flock/README.md).

## The language so far

```
// Values
42   3.14   1_000_000   true   "text\n"   [1, 2, 3]   0..10

// Bindings: `let` is immutable, `var` is mutable
let name = "Flock"
var count = 0
count = count + 1

// Functions (top level only). Annotations are optional for now; checked from Phase 2.
fn add(a: int, b: int) -> int {
  return a + b             // functions return values only with `return`
}
fn sign(x) {
  if x < 0 { return -1 }
  return 1
}

// Lambdas return their last expression automatically and capture a snapshot of the values around them
let double = (x) => x * 2
let shout = (s) => {
  let loud = s + "!"
  loud
}

// Control flow. `if` is an expression; conditions must be bool (no truthiness).
let size = if count > 5 { "big" } else { "small" }
while count < 10 { count = count + 1 }
for i in 0..5 { show(i) }          // ranges exclude the end
for x in [1, 2, 3] { show(x) }
for ch in "hey" { show(ch) }       // also: break, continue

// Operators
+ - * / %        // `/` always gives a float; int overflow is an error
== != < <= > >=  // comparisons don't chain
and or not       // short-circuit
"a" + "b"        // string join;  [1] + [2] joins arrays
xs[i]            // indexing; xs[i] = v on a `var` array

// main() is called automatically after the top-level code, if it exists
fn main() { show("hello") }
```

### Built-in functions

| Function | What it does |
|---|---|
| `show(a, b, ...)` | Print values separated by spaces |
| `len(x)` | Length of an array, string or range |
| `map(xs, f)` / `filter(xs, f)` | New array; `xs` can be an array, range or string |
| `reduce(xs, f)` | Combine elements: `reduce(xs, (a, b) => a + b)`, `reduce(xs, max)` |
| `fold(xs, start, f)` | Like `reduce` with a starting value (works on empty arrays) |
| `push(xs, v)` | New array with `v` added (the original is unchanged) |
| `str(x)` `int(x)` `float(x)` | Conversions (`int` truncates; strings are parsed) |
| `abs` `sqrt` `exp` `pow(a, b)` `min(a, b)` `max(a, b)` | Math |
| `type_of(x)` | `"int"`, `"float"`, `"bool"`, `"str"`, `"array"`, `"range"`, `"function"` |

### Scoping rules (why functions are pure from the outside)

1. Parameters and `let` bindings can't be reassigned. `var` can.
2. A `fn` sees its parameters and locals, other `fn`s, and top-level **`let`** constants.
   It can't see top-level `var`s — pass them as arguments.
3. A lambda captures a **snapshot** of the variables around it. Changing the variable later
   doesn't change the lambda, and the lambda can't assign to them.
4. Values behave as copies: `var b = a; b[0] = 9` leaves `a` unchanged
   (copy-on-write, so it's cheap until you mutate).

These are the same rules pods will use: a `pod[...]` call always gets a snapshot.

## Layout

```
src/
  main.rs      CLI: run, repl, --version
  lib.rs       run_source(): lex -> parse -> interpret
  lexer.rs     source -> tokens
  parser.rs    tokens -> AST (recursive descent + Pratt precedence)
  ast.rs       syntax tree types
  value.rs     runtime values (copy-on-write arrays and strings)
  interp.rs    tree-walking interpreter (= standalone, same-thread execution)
  error.rs     errors with file:line:col and a caret snippet
tests/
  golden.rs    runs every tests/programs/*.flk and compares output
  programs/    NAME.flk + NAME.out (expected stdout) [+ NAME.err (expected error)]
examples/phase0/  examples/phase1/
vscode-flock/  VS Code syntax highlighting
```

### Adding a golden test

Create `tests/programs/my_test.flk` and `tests/programs/my_test.out` with the exact
expected output. For a program that should fail, also add `my_test.err` with the exact
error text. Then `cargo test`.
