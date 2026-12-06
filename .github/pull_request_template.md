## What & why
<!-- What does this PR change, and why? Link the ROADMAP phase/item or issue. -->

Roadmap phase: <!-- e.g. Phase 1 — functions & let/var -->

## Area touched
- [ ] Lexer
- [ ] Parser / AST
- [ ] Type & placement checker
- [ ] Interpreter
- [ ] Runtime (futures / threads / isolated pods)
- [ ] GPU (IR / WGSL / device)
- [ ] CLI
- [ ] Docs / ROADMAP / examples

## Example
<!-- A small .flk snippet showing the new behaviour (or the bug fixed), with its output. -->
```flk

```

## Tests
- [ ] Golden tests added/updated in `tests/programs/` (`.flk` + `.out`, plus `.err` for failure cases)
- [ ] Error cases covered, not just the happy path
- [ ] `cargo test` passes

## Design rules check
<!-- Only tick what applies; explain anything that bends a rule. -->
- [ ] Placement stays at the call site only — no placement keywords on definitions
- [ ] Values stay values: no shared mutation, `var` doesn't leak out of its function
- [ ] Same result under any kind: `f(x)`, `pod[thread]`, `pod[isolated]`, `pod[gpu]` give the same answer
- [ ] Placement errors (e.g. I/O inside `pod[gpu]`) are caught at compile time, not at runtime
- [ ] GPU code stays vendor-neutral (WGSL via `wgpu` only)

## Quality
- [ ] `cargo fmt` and `cargo clippy -- -D warnings` are clean
- [ ] New error messages point at the source span and say how to fix it
- [ ] No new dependency, or it's one of the planned crates in ROADMAP.md (otherwise justify it below)
- [ ] ROADMAP.md / README updated if behaviour or plans changed

## Notes for the reviewer
<!-- Tricky parts, trade-offs, follow-ups, things you're unsure about. -->
