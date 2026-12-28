# Flock — rules for contributors and agents

## Every fix needs a test that proves it

Any fix of any kind (bug, crash, wrong error message, wrong output, performance problem, docs example that doesn't work) must come with a test that **fails before the fix and passes after it**. No exceptions.

- **Language behaviour** (lexer, parser, checker, interpreter, CLI output): add a golden test in `tests/programs/`.
  - `NAME.flk` with the program that showed the bug, and `NAME.out` with the expected stdout.
  - If the correct result is an error, also add `NAME.err` with the exact expected error text.
  - Name it after the bug, e.g. `fix_let_shadows_fn.flk`.
- **Internal logic** not visible from a program: add a `#[test]` in the module's `mod tests`.
- **Performance fixes**: add a test that would time out or clearly slow down without the fix (e.g. a size large enough that the old behaviour takes many seconds).
- Before committing, confirm the test fails without the fix (stash or revert the fix and run `cargo test`), then passes with it.
- Name the test in the PR description, under "Tests".

## Every bug found goes in an issue

A bug or performance problem found while reviewing or working on something
else, and not fixed in that same PR, gets a GitHub issue straight away:
with a program that shows it, the cause if known, and the test the fix
needs. Search for an existing issue first. Don't leave bugs only in review
comments, chat or TODOs. A finished PR review is posted on the PR, also without asking. The QA steps are in `.claude/skills/flock-qa/SKILL.md`.

## Before every PR

`main` is protected: changes go through a pull request, and CI must pass. Run the same checks locally first:

```
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```
