# Flock

A small, clean, functional language where code runs sequentially by default and
**where a call runs is chosen at the call site** (`pod[thread]`, `pod[isolated]`, `pod[gpu]`).
See [ROADMAP.md](ROADMAP.md) for the full plan.

**Current status: Phase 0** — arithmetic, `show`, `flock run`, `flock repl`, golden tests.

## Build and try it

```powershell
cargo build
cargo run -- run examples/phase0/calc.flk     # 7, 9, 2.5, "1 -8", 3.0
cargo run -- run examples/phase0/bad.flk      # error pointing at line 3
cargo run -- repl                             # > 10 / 4   ->  2.5
cargo test                                    # unit + golden tests
```

Install `flock` on your PATH so you can drop the `cargo run --`:

```powershell
cargo install --path .
flock run examples/phase0/calc.flk
```

## Phase 0 language rules

- Numbers: `42`, `3.14`, `1_000_000`. `int` is 64-bit; `float` is 64-bit.
- Operators: `+ - * / %`, unary `-`, parentheses. Usual precedence.
- `/` always returns a float (`10 / 4 == 2.5`). Mixing int and float gives a float.
- Integer overflow and division by zero are errors (no silent wrap-around).
- Statements end at a newline or `;`. An operator at the end of a line continues the expression.
- `// comments`.
- `show(a, b, ...)` prints its arguments separated by spaces.

## Layout

```
src/
  main.rs      CLI: run, repl, --version
  lib.rs       run_source(): lex -> parse -> interpret
  lexer.rs     source -> tokens
  parser.rs    tokens -> AST (recursive descent + Pratt precedence)
  ast.rs       syntax tree types
  interp.rs    tree-walking interpreter (= standalone, same-thread execution)
  error.rs     errors with file:line:col and a caret snippet
tests/
  golden.rs    runs every tests/programs/*.flk and compares output
  programs/    NAME.flk + NAME.out (expected stdout) [+ NAME.err (expected error)]
examples/phase0/
```

### Adding a golden test

Create `tests/programs/my_test.flk` and `tests/programs/my_test.out` with the exact
expected output. For a program that should fail, also add `my_test.err` with the exact
error text. Then `cargo test`.
