---
name: flock-qa
description: QA review of a Flock pull request or branch - correctness, regressions, performance, robustness, error messages and docs - by building the base and head side by side and running probe programs on both. Use when asked to review, re-review or QA a Flock PR, check a PR's fixes, test the language's performance, or decide whether a PR is ready to merge.
---

# Flock QA

The goal is a verdict on one PR ("ready to merge", or "changes needed" with
reproduced bugs), backed by programs that were actually run. Almost every
real bug in past reviews came from one of three places:

- the PR changed the output of a program it didn't mean to change,
- a new feature met an existing one that nobody tried it with,
- two forms that should behave the same didn't.

So the method is: build the old and new versions, then **compare** them,
**cross** the new feature with existing ones, and check that equivalent forms
**agree**.

The scripts are in `scripts/` next to this file. They never touch the
checkout: they export commits with `git archive` into
`$FLOCK_QA_DIR` (default `$TMPDIR/flock-qa`). Set `FLOCK_QA_DIR` to the
session scratchpad when there is one.

## 1. Pick base and head

- `git fetch origin`, then read the PR (`gh pr view N`, its description,
  earlier reviews and replies: a re-review checks each reply against the code).
- **Head** is the PR's head commit.
- **Base** is what the PR adds to. PRs here are often stacked
  (`#18` built on `#17` ...): base is the head of the PR below it, not
  `main`, and only what the PR adds is reviewed. For a re-review, base is
  the commit that was reviewed last time (after merging in anything from
  below), so the fix commit is what's checked.
- Note whether the PR is mergeable (`gh pr view N --json mergeable`). A
  conflict with `main` blocks CI: find it with a test merge in a scratch
  worktree and report it.

## 2. Build and run the gates

```
S=.claude/skills/flock-qa/scripts
$S/build.sh BASE HEAD          # prints the work folder: WORK
$S/gates.sh WORK               # fmt, clippy, test on head
$S/fail_before.sh BASE HEAD    # each new/changed golden test on base and head
```

- Every fix needs a test that **fails on base and passes on head**
  (`CLAUDE.md`). `base:PASS head:PASS` is only fine for a guard or a
  coverage test of an existing path; say which.
- New unit tests in `src/`: append the test module to the base tree's file
  and run `cargo test --locked --lib MODULE::tests::NAME` there. Restore the
  file afterwards.
- A missing test for a fix, or a new error path with no test, is a finding.

## 3. Read the change, then probe it

Read the diff (`git diff BASE HEAD -- src docs`). For each change, write
small probe programs in a scratch folder and run them with:

```
$S/compare.sh WORK probe1.flk probe2.flk ...
```

Every `DIFFERENT` needs a reason. If the PR didn't mean to change that
behaviour, it's a regression: report it with both outputs.

Write the probes from these lists.

### Cross the change with what already exists

Try each new value type, syntax or rule against each of these:

- **Types:** int, float, f32, str, bool, array, tuple, map, set, struct,
  enum (unit, positional, named fields, recursive), generic `T`,
  `Option`/`Result`, future, function or lambda, `()`.
- **Where it appears:** top-level `let` / `var` (globals), function body,
  lambda (and its captures), `match` arm and guard, `if` branch, loop body,
  REPL (`printf '...' | flock repl`), inside a module (and across modules,
  private vs `pub`).
- **Execution:** inline, `pod[thread]`, `pod[isolated]` (values cross the
  wire), `pod[gpu]` (should give a clear error if unsupported). The result
  must be the same under every kind that accepts it.
- **Operations on the value:** `==` (also int vs float inside it), `show` /
  `str` / string interpolation, `type_of`, assignment into it
  (`x.0 = ...`, `m[k] = ...`, `xs[i].f = ...`), copying (the old copy
  must stay unchanged), freeing, sending to a pod and back.
- **Syntax:** newlines inside brackets and after commas, nesting, the
  feature at the start or end of a block, keywords as names, comments.

### Check that equivalent forms agree

- `if`/`else` vs `match` (int/float/f32 widening, returns in every arm).
- Array literal vs map literal vs tuple (widening, empty, trailing comma).
- A built-in called directly vs passed as a function (`map(xs, len)`).
- A generic function vs the same function written for one type.
- The same call inline vs in each pod kind.
- A function defined before vs after its use.
- The same check at check time vs at run time.
- What `docs/LANGUAGE.md` / `docs/STDLIB.md` say vs what happens.

### Robustness

A Rust panic or a native stack overflow must never reach the user: it is
always a bug, even on nonsense input. Try:

- **Depth:** recursive values 1M to 5M links deep (`enum L { Nil, Cons(int, L) }`, also linked through arrays, tuples, maps, structs and lambdas). Run them through
  `==`, `str`, freeing (reassign the variable) and `pod[isolated]`. Deep
  nesting in source code (`[[[[...`), deep recursion in programs.
- **Numbers:** `i64::MAX`/`MIN`, overflow in `+ * -`, ints above 2^53
  (compare and sort them), `1e999`, `-0.0`, NaN, division by zero, huge
  counts (`repeat`, ranges like `-9e18..9e18`).
- **Empty and odd inputs:** empty arrays, maps, strings and ranges, one
  element, non-ASCII strings (`"é"`, emoji, surrogate escapes in JSON).
- **Hangs:** anything that might wait forever (stdin in a pod, futures)
  runs under the time limit: exit 142 means it hung.

### Error messages

- The line and column point at the real place, also inside modules
  (watch for lines like `1048578`), nested interpolation and REPL entries.
- The message describes this situation; a hint is not misleading where it
  fires.
- Each new error path has a `.err` golden test.

### Docs

Run every code example the PR adds or changes in `docs/`, and compare with
the output the docs show. Check each claim the PR makes in its description.

## 4. Performance

Always compare **release** builds of base and head, never a fixed time, and
never debug builds.

```
$S/timeit.sh WORK prog.flk ...              # best of 3: base, head, ratio
$S/scale.sh  WORK template.flk 10000 20000 40000   # template uses __N__
PROFILE=release $S/compare.sh WORK prog.flk # programs printing clock() deltas
```

What to time:

- **Scaling:** for anything that loops over input, run n, 2n and 4n. Time
  that quadruples when n doubles is quadratic (`json.parse` was).
- **Early exit:** cases that should be instant: `==` on arrays of different
  length or differing in the first element, `contains` finding the first
  item, `get` on a missing key.
- **Shared data:** values that another variable still holds. Copy a big
  array or map into a struct, `Some(...)`, a tuple or a `fold` accumulator,
  update it in a loop, and replace it. Freeing or comparing must not walk
  shared data (a map drop that did took 282 s instead of 0.002 s).
- **In-place paths:** `xs = push(xs, x)`, `m[k] = v` in a loop must stay
  linear, and stop being in place only when something else holds the value.
- **Pods:** many small `pod[thread]` / `pod[isolated]` round trips, and
  large values sent to isolated pods.
- **Anything the PR touched** in `value.rs` (equality, text, drop), `wire.rs`
  or the interpreter's hot loop: time a few existing `tests/perf` and
  `examples/` programs on both sides.

A slowdown is a finding when the ratio is clearly above 1 on work the PR
shouldn't have slowed. A performance fix needs a `tests/perf/` program
that would clearly exceed its limit on the old code: check that with
`fail_before.sh`.

## 5. Verdict and report

Rate each finding:

- **Fix before merge:** a bug or regression this PR adds, reproduced by a
  program. Only reproduced bugs get this rating.
- **Existing bug:** present before this PR (show it on base); can be a
  follow-up.
- **Minor:** misleading docs, stale comments, missing tests for small
  paths, unclear messages.

For each one, give the smallest program, what base and head print (or the
timings), why it happens (file and line), a suggested fix, and the test
that should be added.

The verdict: **ready to merge** (say what was checked), or **changes
needed** (the fix-before-merge list first). Mention merge order for
stacked PRs, conflicts, and that fixes must be merged up the stack.

### Record every bug in an issue

A bug that isn't fixed in the PR it was found in must be in a GitHub
issue, so nothing is left only in a review comment or a chat report. When
the review is done, open an issue (no need to ask first) for each:

- **Existing bug**, including performance bugs (quadratic loops, memory
  blowups, slowdowns) and limits that give a wrong or confusing error;
- **Fix before merge** that the PR was merged without fixing (check with
  `gh pr view N --json state` at the end of the review);
- docs that don't cover the change (gather them into one issue per PR or
  series, with a checklist), and **Minor** findings the author won't fix
  in this PR.

How:

- Search first (`gh issue list --state all --search "..."`); if an issue
  already covers it, add a comment with the new evidence instead.
- Title starts with the area (`perf:`, `pod[isolated]:`, `docs:` ...).
  Label `bug` for bugs and performance bugs, `documentation` for docs.
- Body: the smallest program, what base and head print (or the timings
  table), the cause (file and line), the suggested fix and the test that
  should prove it (the `CLAUDE.md` rule), and the PR and commit where it
  was found. Say plainly if something was read from the code but not run.
- Link the issue (`#N`) next to the finding in the report and in the
  posted review.

A QA agent started by another session and told not to post hands the
list of issues to open, and its review, back to that session, which opens
the issues and posts the review.

## 6. Posting on GitHub

Every finished review is posted, without asking first, and so are the
issues for its bugs (see "Record every bug in an issue"): open the issues
first so the review can link them. A re-review is posted as a new review.
Post one review per PR with `event: COMMENT`
(the author's own PRs can't be approved or blocked), using
`gh api repos/{owner}/{repo}/pulls/N/reviews` with a JSON body:

- `commit_id`: the head commit reviewed. Check it hasn't moved just before
  posting; if it has, re-review.
- `body`: the verdict and summary.
- `comments`: one inline comment per finding, on a line that is in the
  PR's diff (`gh pr diff N`, `+` or context lines). If the exact line
  isn't in the diff, use the nearest changed line and start the comment
  with "(About line N.)", or put it in the body.
- No `@name` mentions; write roles in backticks.
