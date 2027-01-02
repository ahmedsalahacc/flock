# Flock — Roadmap

**Flock** (`.flk`) is a small, clean, functional language where code runs **sequentially by default**, and **where a call runs is chosen at the call site**.
A **pod** is any parallel/async call that returns a future. Its kind says where it runs: `pod[thread]`, `pod[isolated]` (separate process), `pod[gpu]`.

```
let r = f(x)                    // standalone call: same thread (default)
let a = pod[thread] f(x)        // another thread            -> Future
let b = pod[isolated] f(x)      // isolated process          -> Future
let c = pod[gpu]    f(x)        // GPU kernel on any GPU     -> Future
show(await a, await b, await c)
```

Implementation language: **Rust**. CLI binary: `flock`. Source files: `.flk`.

---

## Core design rules (decided)

1. **Placement lives at the call site only.** Function definitions carry no placement keyword. `pod[<kind>] call` returns a `Future[T]`; `await` gets the value. A plain call `f(x)` is standalone (same thread).
2. **Values, not references.** All values behave as if copied (internally shared immutably via `Arc`). Nothing can be mutated by two places at once, so every function is safe to move to a thread, pod or GPU. Two opt-in types are shared on purpose: `Shared[T]` and `Mailbox[T]` (Phase 9 step A). Code that touches one isn't pure.
3. **`let` is immutable; `var` is local-only mutation.** A function may use `var` internally, but it can't leak mutation outside — every function is pure from the outside. The exception is the same as in rule 2: a function that updates a `Shared[T]` or sends to a `Mailbox[T]` changes state outside itself, and the checker marks it `io`.
4. **Pods talk through arguments and return values.** While they run, thread pods can also send each other messages through a `Mailbox[T]` and change a `Shared[T]` (Phase 9 step A).
5. **Placement is checked at compile time.** E.g. `pod[gpu] f(x)` is a compile error if `f` (or anything it calls) uses I/O, strings, recursion or non-GPU types.
6. **Variables cross into pods by value (snapshot at launch).** A pod sees the value a `var` had when the pod started; later changes on either side are invisible to the other. Results come back via the return value. Mailboxes and `Shared[T]` (Phase 9 step A) are two opt-in ways to talk while a pod runs. Assigning to a captured outer `var` inside a pod is a compile error. No global `var`s (global `let` constants only). Internally: copy-on-write `Arc`, so big arrays aren't copied unless someone mutates them.
7. **Same result, any kind.** Switching `f(x)` to `pod[thread]`, `pod[isolated]` or `pod[gpu]` changes speed and isolation, never the answer.
8. **GPU target = WGSL via the `wgpu` crate** so it runs on NVIDIA, AMD, Intel and Apple GPUs (Vulkan / DX12 / Metal). The GPU IR never mentions vendor features.
9. **Effects are tracked (from Phase 7).** Every built-in is `pure`, `io` or `nondet`, and a function's effect is what it calls. `pod[gpu]` accepts only pure code; rule 7 is guaranteed for pure functions. Side effects (files, console, window, sound) are explicit and visible to the checker.

## Crates

Flock keeps its dependencies few and writes the rest itself: lexer, parser, error reports, the REPL, the CLI and the isolated pods' wire format (`src/wire.rs`) are all hand-written.

| Purpose | Crate |
|---|---|
| GPU (`pod[gpu]`, and drawing in Phase 9) | `wgpu`, `pollster` |
| Maps and sets | `imbl` (persistent sorted collections) |
| Games (Phase 9 step B, behind the `game` feature) | `png` and `ab_glyph` (text), in #125; a window (`winit`) and audio (`rodio`) still to come |
| Tests | `cargo test` + golden-file runner (`tests/programs/*.flk` + `*.out`, `*.err`) |

A new crate needs a reason: something that would take a phase of its own to write (a window on three operating systems, audio, a GPU stack).

## Repo layout

```
flock/
  Cargo.toml
  src/
    main.rs          // CLI: run, repl, check, test, bench, gpus, gpu-plan
    lexer.rs  parser.rs  ast.rs
    check.rs  types.rs  place.rs  reach.rs   // type, effect and placement checks
    modules.rs       // imports, std, flock.mod
    builtins.rs      // the one registry of built-ins
    value.rs  array.rs  // values and typed arrays
    interp.rs  interp/  // shared runtime; tree-walker (tree.rs) and bytecode VM (vm/), pod pool, workers
    worker.rs  wire.rs  // pod[isolated] worker process and its wire format
    mailbox.rs  shared.rs  // Phase 9 step A
    gpu/             // WGSL generation, device, buffer pool
    game/            // drawing (#125), then window, input, audio (Phase 9 step B)
  std/               // standard library written in Flock
  examples/phase0/ ... phase9/, games/
  tests/programs/    // golden tests: *.flk + expected *.out (and *.err)
  vscode-flock/      // VS Code extension: colors, hover, completion, snippets
```

---

## Where things stand (January 2027)

- Phases 0 to 8 and Phase 9 step A are done. Phase 9 step B (games) has started: #125 draws shapes and text.
- Speed is no longer what holds Flock back: `fib(30)` runs in 62 ms on the VM, faster than CPython. What it lacks now is tooling and the parts of a standard library that everyday programs need (running programs, HTTP, dates, reading single keys). So a phase for those (Phase 10) comes before the remaining GPU and compiler work.
- GPU-side loops (Phase 11) are narrower than first planned: they help training loops on the GPU, and little else. The part that helps every chain of `pod[gpu]` calls, submitting steps together, comes first.
- The native compiler (Phase 12) starts with `flock build`, a single executable, which is more useful to users than a JIT now that the VM meets its speed targets.
- The time estimates of the finished phases were written before Phase 0; Phases 0 to 9 step A took under four weeks in all (6 December 2026 to 1 January 2027). The phases still to do have no estimate.

## Phases

Every phase ends with a working `flock` binary, example programs, and golden tests. Nothing in a phase depends on a later phase.

### Phase 0 — Toolchain + calculator  *(~1 evening)*  ✅ done
- Cargo project, `flock run <file>`, `flock repl`, `flock --version`.
- Lexer + parser + interpreter for integer/float arithmetic and `show`.
- Golden-test runner wired into `cargo test`.

**Done when / try it yourself**
```
flock run examples/phase0/calc.flk     # show(1 + 2 * 3)  ->  7
flock repl                             # > 10 / 4  ->  2.5
cargo test                           # all green
```

### Phase 1 — Core sequential language  *(~1–2 weekends)*  ✅ done
- Types at runtime: `int`, `float`, `bool`, `str`, arrays `[T]`.
- `let`, `var`, `fn`, `return`, `if/else`, `while`, `for i in 0..n`, recursion.
- Lambdas `(x) => x * 2`; built-ins `len`, `map`, `filter`, `reduce`, `range`, `show`.
- Runtime errors with file:line:col and a source snippet.
- VS Code extension `vscode-flock/`: TextMate grammar + language config so `.flk` files get colours, comments and bracket matching.

**Done when / try it yourself**
```
flock run examples/phase1/fib.flk          # fib(25)
flock run examples/phase1/fizzbuzz.flk
flock run examples/phase1/arrays.flk       # map/filter/reduce
flock run examples/phase1/bad.flk          # nice error pointing at the line
```

### Phase 2 — Static types + structs  *(~1–2 weekends)*  ✅ done
- Type annotations on function parameters (required) and return types (inferred when omitted); inference for `let` and lambdas (unification with constraints). Int → float is the only automatic conversion.
- `struct Point { x: float, y: float }`, field access, struct literals.
- `flock check <file>` reports type errors **before** running.
- **Variable-slot resolution**: during the same pass as the type checker, turn every variable name into a numbered slot so the interpreter no longer looks up strings in hash maps. Target: roughly Python speed (`fib(30)` from ~1.0 s to ~0.2–0.3 s). *Result: `fib(30)` 0.98 s → 0.37 s; a 3M-iteration loop 0.64 s → 0.20 s (≈ CPython).*
- (Needed for phases 4–5: pods must serialize typed values; GPU needs exact types.)
- **Unused-value check**: an expression statement whose value is thrown away is a compile error, unless its type is `()`.
  Catches the line-break trap and ignored results of pure functions:
  ```
  let total = 1
              - 2          // error: value `-2` is unused (put the operator at the end of the previous line)
  push(xs, 4)              // error: `push` returns a new array that is unused (did you mean `xs = push(xs, 4)`?)
  ```
  Values that are used are fine: the last expression of a function or of an `if`/block used as a value.
  Explicit discard: `let _ = expr`.

**Done when / try it yourself**
```
flock check examples/phase2/ok.flk         # no errors
flock check examples/phase2/type_err.flk   # "expected int, found str" at line N
flock check examples/phase2/unused.flk     # "value is unused" for a `- 2` line and an ignored push()
flock run   examples/phase2/fib.flk        # time it: should be ~3-5x faster than Phase 1
flock run   examples/phase2/structs.flk
```

### Phase 3 — Futures + `pod[thread]`  *(~1 weekend)*  ✅ done
- `pod[thread] f(args)` -> `Future[T]`; `await fut` -> `T`.
- Runtime: values become `Send` (`Arc`), thread pool (start with `std::thread`, move to a pool).
- A failure inside a spawned call surfaces at `await` with the original error location.
- Built-in `thread_id()` for visibility; `flock run --trace` logs spawn/await events.
- *Done as: one OS thread per pod (no deadlocks when pods await pods; a pool is a later optimization), `Future[T]` type, unawaited pods are a check error unless `let _ =`, the program waits for background pods and warns about their errors, `clock()` for timing. Values became `Arc` (~10% single-thread cost).*

**Done when / try it yourself**
```
flock run examples/phase3/parallel_sum.flk   # 4 threads ~3-4x faster than inline version
flock run examples/phase3/thread_error.flk   # error reported at await, not a hang
flock run --trace examples/phase3/hello_threads.flk
```

### Phase 4 — `pod[isolated]` (isolated processes)  *(~1–2 weekends)*  ✅ done
- The `flock` binary re-launches itself as a worker (`flock __worker`), receives program + function + serialized args over stdin, returns the result over stdout.
- Values crossing the boundary are serialized with `serde`; the checker rejects non-transferable values (e.g. a `Future`).
- **Crash isolation**: if the pod panics, exits or is killed, the caller gets an error at `await` — it does not crash.
- Error handling syntax: `await fut` (propagate) and `await fut else <fallback>`.
- Built-in `pod_id()` (process id).
- *Done as: a small custom binary format (`src/wire.rs`) instead of `serde`: values must carry code by number (functions by global slot, lambdas by number + captures, structs by number), which `serde` wouldn't do for us, and it keeps Flock dependency-free. The worker re-checks the same source(s) to get the same numbers; the REPL sends every accepted entry. Also added `exit(code)`. Futures can't cross the process boundary (check error when the types show it, runtime error otherwise).*

**Done when / try it yourself**
```
flock run examples/phase4/two_pods.flk       # prints two different pod_id()s
flock run examples/phase4/crash.flk          # pod crashes, main prints fallback and continues
flock run examples/phase4/heavy.flk          # CPU-heavy work across 4 pods
```

### Phase 5 — `pod[gpu]` (any GPU via WGSL)  *(~2–3 weekends)*  ✅ done
- GPU-safe subset checker: `f32`/`i32`/`u32` scalars and arrays, arithmetic, math built-ins, `map`, `reduce`; no I/O, strings, recursion or heap structs.
- Lowering: typed AST -> **dataflow graph** of array ops (map, zip, reduce, scan, gather, built-ins) -> kernel plan -> WGSL -> `wgpu` compute pipelines (validated by `naga`).
- **Compiler decides automatically**: graph construction, kernel boundaries (a reduce that feeds later ops forces a split), workgroup size, dispatch size, reduction strategy, temp buffer allocation.
- **Programmer decides**: the algorithm, written as array ops. Scalar code (incl. loops and `if`) inside a `map` lambda runs per element, one GPU invocation each.
- Shape specialization: compile on first call per (function, input shapes, device) and cache.
- Hand-written built-in kernels for things the compiler can't derive well: `matmul`, `scan`, `sort`, later `conv`.
- `flock gpu-plan <file>` prints the graph and the kernels it was split into.
- Step A: element-wise `map` (one invocation per element). Step B: `reduce` (workgroup tree reduction in `var<workgroup>` memory).
- `flock gpus` lists available adapters (should show the RTX 3080 on Windows, the M4 on macOS).
- Pipeline cache so the same function isn't recompiled each call.
- *Done as: a new explicit `f32` type (literals adapt; f32 doesn't mix with float), `zip_with` for two-array kernels, GPU functions over `f32`/`[f32]` with `let`s, `map`, `zip_with`, `reduce` (+ * max min) and scalar math/`if` inside lambdas. One kernel per map/reduce (fusion is Phase 6). Scalars shared through one buffer. No GPU → error at `await` (recoverable with `else`); `FLOCK_GPU=off` simulates it, and `FLOCK_GPU` also picks a GPU by number, API or name (`flock gpus` lists each card once with a number per API). WGSL is validated by `naga` in unit tests; CI installs Mesa so GPU tests run on Linux. Deferred: `i32`/`u32`, indexing, `matmul`/`scan`/`sort` kernels, shape specialization (not needed so far: kernels don't depend on sizes).*

**Done when / try it yourself**
```
flock gpus                                   # lists your GPU(s) and backend (Vulkan/DX12/Metal)
flock run examples/phase5/saxpy.flk          # gpu result == inline result
flock run examples/phase5/softmax.flk        # within float tolerance of inline
flock check examples/phase5/bad_gpu.flk      # "show is not allowed in pod[gpu]" error
# Run the same files on the Mac to prove portability.
```

### Phase 6 — Efficiency + the validation demo  *(~1–2 weekends)*  ✅ done
- GPU fusion: `map∘map` and `map -> reduce` become one kernel.
- Keep arrays resident on the GPU between consecutive `pod[gpu]` calls (no round trip to CPU).
- **Future chaining**: passing an un-awaited `pod[gpu]` future into another `pod[gpu]` call queues it on the GPU with no CPU sync. Only `await` forces a sync.
  ```
  var w = init_weights()
  for i in 0..10000 {
    w = pod[gpu] step(w, batch(i))                      // queued, no wait
    if i % 100 == 0 {
      if await pod[gpu] loss(w) < 0.01 { break }        // sync every 100 steps
    }
  }
  ```
- `flock bench <file>` times each kind (standalone / thread / cpu / gpu) of the same function.
- Demo: a **pipeline** that uses all placements together, with a timing report. For example: generate/read frames → `pod[gpu]` filter → `pod[isolated]` detector (a crash doesn't stop the pipeline) → `pod[thread]` aggregation → results. This is where Flock's model clearly beats the alternatives.
- *Done as: fusion merges a map into the one later step that uses it (map∘map, maps feeding a zip_with, map/zip_with→reduce); arrays used twice are kept, unused maps dropped; `flock gpu-plan` shows fused lines. Future chaining works for **every** pod kind: a pod call takes a `Future[T]` where `T` is expected and waits for it inside the pod (plain calls still need `await`). A `pod[gpu]` future completes when its work is submitted; the result stays on the GPU (f32 results too, computed by one GPU thread) and is read back only by `await`, so GPU→GPU chains never touch the CPU. Arrays are remembered on the GPU by identity (weak references, 512 MB cap), so the same array or an awaited GPU result isn't uploaded again; `--trace` reports uploaded / reused / chained per GPU pod. `flock bench` runs the whole program in a fresh process per placement (as written, inline, thread, isolated, gpu), forcing every pod call that way and falling back (with the reason) when a function can't. Demos: `pipeline.flk` (synthetic sensor frames), `train.flk` (chained gradient descent), `softmax.flk` (bench). Not done: fusing an array that's used twice (recomputing it), a thread pool.*
- ✅ GPU code calls other functions (issue #40): a function declared with `fn` that takes and returns `f32`/`bool`, only computes and isn't recursive can be called from `pod[gpu]` code or passed to `map`/`zip_with` (`map(xs, relu)`). Each becomes a WGSL function the kernels call; its body follows the lambda rules. Inline runs the same function on the CPU (rule 7).

**Done when / try it yourself**
```
flock bench examples/phase6/softmax.flk      # inline vs thread vs pod vs gpu table
flock run   examples/phase6/pipeline.flk     # the "pitch" program: a mixed-placement pipeline
flock run   examples/phase6/train.flk        # chained GPU steps vs awaiting every step
flock gpu-plan tests/gpu/fusion.flk          # which kernels were fused
```

### Phase 7 — Standard library  *(~4–6 weekends, in four steps)*  ✅ done
Today Flock has ~20 built-ins and no I/O except `show`, so it can't be used for real programs. This phase makes it a usable general-purpose language. It comes before the remaining GPU and compiler work because every later phase (games, demos, the native compiler's test suite) needs it.

**Step 0: speed prep (~2–3 evenings, before anything else in this phase)**  ✅ done (PR #12)
Most of the library will be written in Flock, so any quadratic built-in becomes a quadratic library function. Four small fixes first (see the performance analysis in the Flock project, bottlenecks #3–#5):
- **`push` without copying**: when `xs = push(xs, v)` holds the only reference, append in place (`Arc::make_mut`). 40k pushes go from 5.1 s to milliseconds, which is this phase's "amortized O(1) append" requirement.
- **Array built-ins borrow their input**: `map`, `filter`, `fold`, `reduce`, `zip_with` iterate the array instead of cloning it first (~20% faster).
- **O(1) `len` and `s[i]` for ASCII strings**: keep an ASCII flag (or character count) with each string, so string functions written in Flock aren't quadratic.
- **A speed gate in CI**: `flock bench`-style cases with time limits for the cases above (push, map, string indexing, pod round trips), so later work can't quietly bring them back.

**Principles**
- **Values stay values.** Collections are persistent (copy-on-write); nothing in the library hands out shared mutable state, so every library function is safe in any pod. (The two exceptions, `std.mailbox` and `std.shared` from Phase 9 step A, are opt-in, and what uses them isn't pure.)
- **Effects are tracked (design rule 9).** Every built-in is tagged `pure`, `io` (files, console, clock, sound, window) or `nondet` (time, OS randomness). A function's effect is the union of what it calls. The checker rejects `io`/`nondet` inside `pod[gpu]`; `pod[thread]` and `pod[isolated]` may use them. Rule 7 ("same result, any kind") is guaranteed for pure functions.
- **Errors are values.** Anything that can fail for reasons outside the program (parsing, files, lookups) returns `Result`/`Option` instead of stopping the program.
- **One registry.** Built-ins are defined once (name, type signature, effect, GPU-allowed) instead of in parallel lists in `check.rs` and `interp.rs`, so adding a function is a table entry, an implementation and a golden test. The checker resolves each call to its registry entry, so calls no longer compare names as strings at run time.
- **Shared globals.** Modules put the whole library in the globals table, so pods share globals through one `Arc` (copied only if changed) instead of copying the table for every pod.
- **Written in Flock where possible.** Once the language features below exist, most of the library lives in `std/*.flk` and doubles as a large test suite; Rust is kept for speed-critical code (sort, split, join, map/set operations, until the Phase 8 VM) and I/O primitives.

**Step A: language features the library needs**
- ✅ **Generics** on functions, structs and enums: `fn first[T](xs: [T]) -> Option[T]`, `struct Pair[A, B] { a: A, b: B }`.
- ✅ **Enums with data + `match`** (checked for exhaustiveness, including nested patterns): `enum Shape { Circle(float), Rect { width: float, length: float } }`. Variants hold unnamed values (matched by position) or named fields (matched by name, `..` skips the rest); patterns also cover ints, strings, bools, ranges, `|` and `if` guards; arms are expressions, so any arm can start a pod.
- ✅ **`Option[T]` and `Result[T, E]`** in the prelude, and `?` to return an error early.
- ✅ **Tuples**: `(int, str)`, so functions can return two things (e.g. a random number and the next generator state).
- ✅ **Maps and sets**: `{str: int}` with literals `{"a": 1}`, `set(xs)`; persistent sorted trees (the `imbl` crate), so copies stay cheap and pod-safe, and iteration is in key order. `for (k, v) in m` unpacks.
- ✅ **Modules**: `import std.string`, `import "game/player"` (Go-style: paths from the project root, which `flock.mod` marks; a folder is one module), `as`, `.{names}`; `pub` marks what a module exports.
- ✅ **String interpolation** `"score: {score}"` (with `{{`/`}}` for braces) and `1e9` float notation.
- ✅ **Number formats**: floats print with an exponent when very large or very small (`1e308`, `1.5e-7`); `"{x:.2}"`, `"{x:e}"`, `"{x:.2e}"`, `"{x:full}"` pick a format, and `std.string` has `fixed`, `sci` and `full`.
- ✅ **Padding and alignment**: `"{x:>8}"`, `"{x:<8}"`, `"{x:^8}"`, a fill character (`"{n:0>5}"`), combined with number formats (`"{price:>10.2}"`), for any value; widths count characters. `std.string` has `pad_left` and `pad_right` for widths known at run time.
- ✅ **Deep recursive values**: `==`, `str`/`show`, freeing, and sending to an isolated pod all use work lists, so a list millions of links long doesn't overflow the native stack.
- ✅ **Method syntax**: `x.f(a)` is `f(x, a)`, looked up in the module that defines `x`'s type (`std.list` for arrays, `std.string` for strings, a module's own structs), then among the names in scope: `xs.sort().take(3)`, `"a,b".split(",")`, `v.add(w)`. On its own line it changes the value it's called on (`p.items.push(x)` is `p.items = push(p.items, x)`, in place), so values stay values and no deep copy is needed.

**Step B: pure library** (all `pure`, so usable in every kind of pod; `f32` versions where it makes sense)  ✅ done: see [docs/STDLIB.md](docs/STDLIB.md)

| Module | Contents |
|---|---|
| `std.prelude` | Today's built-ins, `Option`, `Result`, `assert`, `assert_eq` |
| `std.string` | `split`, `join`, `trim`, `contains`, `replace`, `starts_with`, `ends_with`, `upper`, `lower`, `repeat`, `slice`, `find`, `chars`, `parse_int`/`parse_float` → `Result` |
| `std.list` | `sort`, `sort_by`, `reverse`, `slice`, `concat`, `zip`, `enumerate`, `any`, `all`, `find`, `index_of`, `sum`, `product`, `unique`, `flatten`, `take`, `drop`, `chunks`, `set_at`; appending must be amortized O(1) |
| `std.map`, `std.set` | `get` → `Option`, `insert`, `remove`, `contains`, `keys`, `values`, `entries`, `merge`, `union`, `intersect` |
| `std.math` | integer `div`/`mod`, `floor`, `ceil`, `round`, `trunc`, `log`, `log2`, `log10`, `sin`, `cos`, `tan`, `atan2`, `hypot`, `clamp`, `lerp`, `sign`, constants `pi`, `e`, `inf` |
| `std.bits` | `band`, `bor`, `bxor`, `bnot`, `shl`, `shr` (arithmetic), `ushr` (logical), `wrapping_add`/`sub`/`mul`, `count_ones`, `leading_zeros`, `trailing_zeros`; shifts outside 0 to 63 are errors |
| `std.vec` | `Vec2`/`Vec3` structs with `add`, `sub`, `scale`, `dot`, `length`, `normalize`, `distance`, `rotate` (needed by games and simulations) |
| `std.random` | **Seeded generator as a value**: `let (n, rng) = next_int(rng, 1, 6)`. Deterministic, so it's `pure` and the same seed gives the same result in any pod. `random_seed()` (OS randomness) is the only `nondet` part. |
| `std.json` | `parse` → `Result`, `stringify` (config files, save games) |

**Step C: effects** (tagged `io`/`nondet`)  ✅ done: inferred effects, `pod[gpu]` rejects io/nondet; `std.io`, `fs`, `env`, `time`, `pods` (`pod` is a keyword); `flock test`

| Module | Contents |
|---|---|
| `std.io` | `print` (no newline), `eprint`, `read_line` → `Option[str]` |
| `std.fs` | `read_file`, `write_file`, `append_file`, `read_lines`, `exists`, `list_dir`, `remove` → all `Result` |
| `std.env` | `args()`, `env(name)` → `Option[str]` |
| `std.time` | `now()`, `sleep(seconds)`, `clock()` (moved from built-ins) |
| `std.pod` | `await_all`, `await_any`, `await_timeout`, `pmap(xs, f)` (splits work across thread pods) |

Plus `flock test <dir>` that runs every `test_*` function and reports failures with their location.

**Done when / try it yourself**
```
flock run  examples/phase7/word_count.flk examples/phase7/book.txt   # fs + string + map: top 10 words
flock run  examples/phase7/dice.flk                   # seeded random: same output every run
flock run  examples/phase7/config.flk examples/phase7/broken.json   # json + Result + ? on a bad file
flock check examples/phase7/bad_effect.flk           # "read_file is not allowed in pod[gpu]"
flock test tests/std/                                 # the library's own tests
```

### Phase 8 — Performance  *(~3–4 weekends, after Phase 7)*  ✅ done
Games (Phase 9) need 60 fps, and from Phase 7 on most code is library code running on the interpreter, so the speed work happens here, once the language is complete, instead of at the end. Order matters: each step builds on the previous one. Background: the performance analysis in the Flock project (Dec 2026), bottlenecks #1, #2, #8, #10, #13.

1. **Typed array storage** (first, so the VM is built on it): `[int]`, `[float]`, `[f32]` stored as `Vec<i64>`, `Vec<f64>`, `Vec<f32>` instead of 32-byte `Value`s. 4–8× less memory, whole-array built-ins become plain number loops, the VM can specialize array opcodes, and a GPU upload/readback becomes a memory copy (the cost Phase 6 still pays per `await`). In five PRs:
   - ✅ All array code goes through one `Array` type (`src/array.rs`) that hides how elements are stored.
   - ✅ Typed storage, with every golden test run on both storages (`FLOCK_ARRAYS=boxed` turns it off).
   - ✅ Fast built-ins: `sort`, `reverse`, `concat`, `flatten`, `slice`, `unique`, `sum` and `==` work on the numbers directly, and `map`, `fold` and others go through a range without building it.
   - ✅ `pod[gpu]` without converting each element: an `[f32]` goes to the GPU and back as plain numbers.
   - ✅ Arrays of numbers sent to `pod[isolated]` as one block.

   Known limits, and what fixes each:

   | Limit | Fixed by |
   |---|---|
   | Loops that run Flock code for each element (`map` with a lambda, `for` with `xs[i]`) are only about 5% faster: the interpreter is the slow part. | Step 2, the bytecode VM |
   | `[bool]` arrays still take 32 bytes per element. | Not planned yet: they're rare, so the gain is small |

2. ✅ **Bytecode VM** (was planned as a later phase): compile each function to register bytecode when it's first called. The checker's numbered local slots are the first registers, one stack of values per pod replaces a `Vec` per call, and built-ins are called by number. Target: `fib(30)` from 394 ms to about 150 ms, a 3M-step loop from 205 ms to about 70 ms (2-core VM). In a prototype with Flock's own `Value`, registers and a value stack ran `fib` about equally fast, and registers ran the loop twice as fast. The tree-walking interpreter stays as the reference (`FLOCK_ENGINE=tree`): every golden test runs on both. Measured: `fib(30)` 62 ms (6.4× faster, and faster than CPython's 84 ms), the loop 77 ms (2.6×; its target was 70 ms). PRs:
   - ✅ One base for two engines: built-ins, `spawn` and `await` move out of the tree-walker.
   - ✅ VM core: numbers, control flow, calls, arrays.
   - ✅ The rest of the language; only a function too large for 16-bit registers still runs on the tree-walker.
   - ✅ Fast paths (compare-and-jump, constants, lambdas in `map` and `fold`), and on by default.
3. ✅ **Warm isolated workers**: reuse `flock __worker` processes. Every `pod[isolated]` call started a process, checked the whole program again and resent every global. PRs:
   - ✅ Send only the globals the call can reach, and a clear error for values of 4 GB or more (#73).
   - ✅ Reuse the process: it keeps the checked program and the globals it was sent, and runs one call at a time. One that crashed or exited is replaced. Two isolated pods that run one after the other can then have the same `pod_id()`.

   Measured: a tiny call takes about 0.05 ms once the process runs (it was 1.6 ms), also with `std` imports (3.0 ms) or a 1M-int global (15 ms). At most one waiting process per core is kept, so with more calls at once than cores the others still start one.
4. ✅ **Pod pool**: a queue and a few threads instead of one OS thread per pod. PRs:
   - ✅ The pool. `await` runs the pod it's waiting for if that one hasn't started, and never another one: a pod run on top of a paused one could be waiting for it, and neither would finish. When a thread has to block (a running pod, `time.sleep`, input, files, an isolated pod, the GPU), the pool can start a spare one, and also when pods compute for so long that no other can start.
   - ✅ Completion signals: `await_any` no longer polls every 1 ms, and a pod with future arguments is queued when they're ready instead of holding a thread.
   - ✅ A pod that starts pods without end waits for a moment when 10,000 haven't finished, so they don't fill the memory. The main program still waits while 256 haven't: it can't run one itself instead, because it would be stuck under a pod that never ends, or that waits for something the main program does later.

   Measured (2-core VM): 3.4 µs per pod when starting many (46 µs before; target 5), 6.7 µs one at a time (67 µs; target 25), `fib(16)` with a pod per call 5 ms (227 ms), 10,000 `await_any` calls with a slow pod in them 0.04 s (10.7 s).

   With Phase 9's mailboxes and shared values, pods could be waiting for something that the main program does later. So pods that have used one don't count for the 256, and the main program goes on when all the others wait too, or when none has started or finished for a second.
5. ✅ **GPU buffer pool**. PRs:
   - ✅ Reuse buffers, keep the generated shader text, and drop the lock around setting up a call (wgpu's error scopes belong to one thread each now; OpenGL still takes turns). Measured on a software GPU: tiny calls 10–25% faster, 4 buffers made in 1,000 calls instead of 4,000. `train.flk` is about the same there: nearly all its time is the kernels.
   - Submitting several chained steps together moved to Phase 11. On an Apple M4, 250 chained steps on 100,000 numbers take 34–37 ms, against 107–122 ms with an `await` after each step.

After step 1, steps 3–5 can be built alongside step 2.

Every step comes with a `flock bench` case in the CI speed gate (Phase 7 step 0) that would clearly fail without it.

**Done when / try it yourself**
```
flock run   examples/phase8/calls.flk        # fib, loops, lambdas, structs; with FLOCK_ENGINE=tree: the old interpreter
flock bench examples/phase8/pods.flk         # many small thread and isolated pods, pods starting pods: pool + warm workers
flock run   examples/phase6/train.flk        # chained GPU steps: most of today's per-step cost gone
FLOCK_ENGINE=tree cargo test                 # the tests on the reference interpreter too
```

### Phase 9 — Pods that talk, then graphical games  *(~4–6 weekends, after Phase 8)*

**Step A: message passing and an explicit shared type**  ✅ done

Values are copied everywhere (rule 2). That's what makes pods safe, so both additions are opt-in: everything else stays a value, and code that uses them is not pure (rule 9), so `pod[gpu]` rejects it and rule 7's same-result promise doesn't cover it.

1. ✅ **Mailboxes** (`std.mailbox`): `Mailbox[T]` is one value, with a fixed size.
   - `send` waits while it's full, `recv` waits for a message, and `for x in box` ends when it's closed and empty. `try_send` and `try_recv` don't wait; both give a `Result`, which has to be handled.
   - Each message is read once. Waiting on several mailboxes at once: use one, with an enum as the message.
   - Thread pods and the main program only. Futures of `pod[gpu]`s can go through one, and the data stays on the GPU.
2. ✅ **Stuck programs stop**: when the main program and every pod wait for a message or a pod, that's an error that says who waits for what. A pod that waits for its own future is an error at once.
3. ✅ **`Shared[T]`** (`std.shared`): `update(f)` runs `f` under a lock that Flock takes and releases, and `read` gives a copy without waiting.
   - A failed update keeps the old value. So adding to a big array copies it.
   - No `await`, pod, mailbox or other `Shared` inside an update, so updates can't block each other forever.

Left for later, if programs need them:
- Mailboxes for isolated pods: messages framed over the worker's pipe, like its output is.
- A send-only end of a mailbox.
- A `send` that drops the oldest message to make room.

**Done when / try it yourself**
```
flock run examples/phase9/pipeline.flk       # producer and consumer pods connected by a mailbox
flock run examples/phase9/gpu_pipeline.flk   # two GPU stages with a mailbox of futures between them
flock run examples/phase9/counter.flk        # thread pods changing one Shared value
flock check examples/phase9/bad_shared.flk   # error: a Shared can't be sent to pod[isolated]
```

**Step B: graphical games**  🟡 in progress

PRs:
- 🟡 Drawing: shapes and text into a picture, on the same GPU as `pod[gpu]` (#125).
- **Before the window:** fix #82. On OpenGL, waiting for a `pod[gpu]` result holds wgpu's one lock on the GL context for up to 2 seconds, and another thread that waits for it longer than 1 second (on Windows) panics. Today only `pod[gpu]` programs that choose `FLOCK_GPU=gl` can hit it; once a game draws every frame on the same device while pods use the GPU, every frame can. Wait in short steps, or take the same turn as submitting work.
- Window, frame loop and input.
- Then images, sound, and `--record` / `--replay` with headless picture tests.

In five PRs, each with something to try:
1. ✅ Drawing: shapes, colors, text, and pictures as PNG files (`examples/phase9/shapes.flk`).
2. ✅ The window: keyboard, mouse, the game loop, and Pong (`examples/phase9/pong.flk`).
3. ✅ Images, many dots at once, ready-made particles and the camera, with Snake (`examples/games/snake/window.flk`, `examples/phase9/particles.flk`).
4. ✅ Sound: tones and WAV, OGG and MP3 files (`examples/phase9/sounds.flk`, and in Pong and Snake).
5. Recording and replaying games, collisions, a timer and tile maps.

A window, keyboard/mouse input, 2D drawing and sound, so Flock can be used to write small games. It's also the most visible demo of Flock's model: game logic stays pure, and heavy work moves to pods without changing results.

**Model: the game is three pure functions; the runtime owns the window and the loop.**
```
struct Game { paddle: Vec2, ball: Vec2, speed: Vec2, score: int }

fn init() -> Game { ... }
fn update(g: Game, input: Input, dt: float) -> Game { ... }    // pure: new state from old
fn draw(g: Game) -> [Shape] { ... }                            // pure: a list of shapes

fn main() {
  run_game(Window { title: "Pong", width: 800, height: 600 }, init(), update, draw)
}
```
- `update` runs at a fixed rate (60 per second by default) and `draw` every frame. Because both are pure and `Input` is a value, a game is **deterministic**: record the inputs and the run can be replayed exactly (`flock run --record` / `--replay`), which also makes games testable.
- Sound is requested from `update` by returning `Step[Game] { state, play: [Sound] }`, so it stays a value too.
- `run_game` must run on the main thread (macOS requires the window there), so calling it inside a pod is a check error.

**Library: `std.game`** (tagged `io`)
- `Input`: keys held / pressed / released this frame (`Key` enum), mouse position and buttons, window size.
- `Shape` enum: `Rect`, `Circle`, `Line`, `Polygon`, `Sprite(image, position, rotation, scale)`, `Text(str, position, size)`; `Color` with `rgb`/`rgba` and named colors; a 2D camera (offset + zoom).
- Assets: `load_image`, `load_sound`, `load_font` → `Result`, loaded once before the game starts.
- Helpers: rectangle/circle collision, `Timer`, simple tile maps.

**Implementation**
- Window and input: `winit`. Drawing: a batched 2D renderer on **`wgpu`**, which Flock already uses for `pod[gpu]` (one GPU stack, vendor-neutral, rule 8). Images: `png`. Text: `ab_glyph`. Audio: `rodio`.
- Behind a cargo feature (`game`, on by default) so a build without it stays small.
- **Without a screen**: `game.save_picture` writes a frame to a PNG file, and `game.play` runs `update` on a list of inputs. So games can be tested on CI, on the software GPUs it already uses.
- The window stays on the main thread (macOS requires it), and the program runs on its own thread, as it does today.
- Performance target: 60 fps with ~1,000 shapes on the Phase 8 VM. For large numbers of particles the library has its own, and decides by itself whether the GPU moves them. Simulations with rules of their own can go to `pod[thread]` or `pod[gpu]`.

**Done when / try it yourself**
```
flock run examples/phase9/pong.flk           # a playable game: keyboard input, score text, sound
flock run examples/phase9/snake.flk          # grid game with seeded random food
flock run examples/phase9/particles.flk      # 100k particles, drawn at 60 fps
flock run --record run.rec examples/phase9/pong.flk && flock run --replay run.rec examples/phase9/pong.flk
cargo test --test game_pictures              # pictures compared with saved ones
```

### Phase 10 — Tooling and everyday standard library
What people writing Flock every day miss most, now that it's fast. Each item has an issue with the details.

**Step A: the call limit** (#75, #88)
- `flock run --max-depth N` and `FLOCK_MAX_DEPTH`, for `run`, `test`, `bench` and `repl`, and for every kind of CPU pod. The error shows the limit in use and how to raise it. This waited for the VM, which is done: Flock-to-Flock calls on the VM don't use the native stack.
- Check how much native stack is left before each deep call (as `pool::note_deep_stack` already can), so no limit crashes the process, also on the tree-walker in a debug build (#88) and through built-ins such as `map` with a recursive lambda.

**Step B: `flock fmt`** (#42)
- `flock fmt <file|dir>` rewrites in place, `flock fmt --check` for CI. Keeps comments, no configuration.
- Breaks long lines after an operator, never before it, since an operator at the start of a line starts a new statement.
- First test: `examples/` and `std/` come out unchanged a second time, and still run the same.

**Step C: `flock lsp`** (#47, step 3)
- The VS Code extension already has hover, completion and snippets for `std`, from `std-docs.json`. A language server adds what needs the checker: errors underlined while typing, exact types on hover (which function a method call is), go to definition across modules and into `std`, and completion by the value's type.
- To decide: write the JSON-RPC layer by hand (as the rest of Flock is) or use `lsp-server` + `lsp-types`.

**Step D: the standard library for everyday programs** (#43, #46)
- `time.format` and `time.parse`, UTC and local time. Pure given the time, so allowed everywhere.
- `std.process`: `run(cmd, args) -> Result[Output, str]`. A good fit for `pod[isolated]`: a program that hangs or crashes only takes the pod down.
- A minimal `std.http`: `get` and `post`, giving a `Result`.
- `std.term`: raw mode, reading one key with a timeout, terminal size, cursor movement, so terminal programs don't need Enter after every key. And `\x1b` / `\u{...}` escapes in strings.
- All of these except `time.format` are `io`.

**Done when / try it yourself**
```
flock run --max-depth 50000 examples/phase10/deep.flk   # recursion past 10,000 calls
flock fmt --check examples/ std/                        # no changes
flock run examples/phase10/git_log.flk                  # std.process + time.format
flock run examples/phase10/menu.flk                     # std.term: arrow keys, no Enter
```

### Phase 11 — GPU: chained steps together, then GPU-side loops
**Step A: submit chained `pod[gpu]` calls together** (moved from Phase 8). `w = pod[gpu] step(w)` in a loop submits each step by itself today. Collect steps that nothing awaits yet and submit them in one command buffer. On an Apple M4, 250 chained steps on 100,000 numbers take 34–37 ms today; most of that is per-submit cost.

**Step B: GPU-side loops**, only once a program needs them (training loops are the one case so far):
- Compile a loop whose condition depends on GPU data (e.g. `while loss > 0.01`) so the CPU doesn't check it every iteration.
- Portable approach (WebGPU can't launch kernels from the GPU): submit iterations in **batches** (e.g. 64) in one command buffer; after each step a tiny kernel evaluates the condition and writes a stop flag; remaining steps use **indirect dispatch** with 0 workgroups once stopped.
- Result: one CPU sync per batch instead of per iteration, still on any GPU.
- Batch size chosen automatically (start fixed, tune later).

**Done when / try it yourself**
```
flock bench examples/phase11/train_loop.flk   # step by step vs submitted together vs batched GPU loop
flock gpu-plan examples/phase11/train_loop.flk # shows the batched loop + stop-flag kernel
```

### Phase 12 — Native compiler (`flock build`)  *(once the language design is stable: after Phase 10's formatter and language server have shown where it isn't)*
- Same front end (lexer, parser, type checker); new back end that turns typed code into machine code with **Cranelift** (the Rust-native code generator used by Wasmtime; much simpler than LLVM). It starts from the Phase 8 bytecode, which already has typed arrays and a value stack.
- Step A: `flock build main.flk` produces a standalone executable, with the pod runtime linked in. At first it can embed the program and the VM, and compile to machine code function by function as Cranelift support grows.
- Step B (optional, if programs need more speed than the VM gives): Cranelift JIT for `flock run`.
- The tree-walking interpreter stays for the REPL and as the reference implementation that the VM's and compiler's output is tested against.

**Done when / try it yourself**
```
flock build examples/phase12/fib.flk -o fib.exe && ./fib.exe   # same output as `flock run`
flock bench examples/phase12/fib.flk                              # interpreter vs VM vs native
```

---

## Later (not planned yet)
- GPU autotuning: try several workgroup sizes per device and cache the fastest (next to Phase 11's batch-size tuning).
- Fusing a GPU array that's used twice by recomputing cheap expressions (softmax would become 2 kernels instead of 4).
- Checker follow-up from the #18 review: when the value being looped over is itself a parameter with no written type, a field of its elements can't be read yet. `(m) => map(m, (p) => p.1 * 2)` and `(m) => { for p in m { show(p.1) } }` fail with "can't tell what type this is, so `.1` can't be checked", as they did before #18. (`map(m, (p) => p.1 * 2)` with a known `m` works.) Since #18, the element type is settled once the whole program is checked, but `.1` is checked as soon as it is reached. Fix: postpone `.N` (and `.field`) on a type that isn't known yet the same way, settling it after the element types. Until then, write the type: `(m: {str: int}) => ...`.
- Phase 6 review leftovers: `flock bench`'s isolated column doesn't convert or time pods started inside isolated pods; a pod calling a built-in directly doesn't wait for future arguments.
- Atomic reference counts (~10% on single-threaded code) stay an accepted cost; the VM could use non-atomic counts for values that provably never leave a thread.
- Vendor-specific GPU-side loops (e.g. CUDA conditional graphs) as an optional fast path beyond Phase 11.
- Optional vendor fast paths (CUDA/Metal/HIP) behind the same GPU IR.
- Package manager and third-party packages (modules exist since Phase 7; `flock fmt` and `flock lsp` in Phase 10 come first).
- Pods on other machines (distributed placement).

## Open decisions
- Integer/float default widths (`int` = i64, `float` = f64 on CPU; GPU requires f32 — explicit conversion or auto-narrowing?).
