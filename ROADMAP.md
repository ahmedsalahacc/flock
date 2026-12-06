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
2. **Values, not references.** All values behave as if copied (internally shared immutably via `Arc`). Nothing can be mutated by two places at once, so every function is safe to move to a thread, pod or GPU.
3. **`let` is immutable; `var` is local-only mutation.** A function may use `var` internally, but it can't leak mutation outside — every function is pure from the outside.
4. **Pods talk only through arguments and return values (for now).** Mailboxes/channels are deferred (Ahmed has a design idea for them).
5. **Placement is checked at compile time.** E.g. `pod[gpu] f(x)` is a compile error if `f` (or anything it calls) uses I/O, strings, recursion or non-GPU types.
6. **Variables cross into pods by value (snapshot at launch).** A pod sees the value a `var` had when the pod started; later changes on either side are invisible to the other. Results come back only via the return value. Assigning to a captured outer `var` inside a pod is a compile error. No global `var`s (global `let` constants only). Internally: copy-on-write `Arc`, so big arrays aren't copied unless someone mutates them.
7. **Same result, any kind.** Switching `f(x)` to `pod[thread]`, `pod[isolated]` or `pod[gpu]` changes speed and isolation, never the answer.
8. **GPU target = WGSL via the `wgpu` crate** so it runs on NVIDIA, AMD, Intel and Apple GPUs (Vulkan / DX12 / Metal). The GPU IR never mentions vendor features.

## Crates (planned)

| Purpose | Crate |
|---|---|
| CLI | `clap` |
| Lexer | hand-written (or `logos`) |
| Parser | hand-written recursive descent + Pratt (best error messages) |
| Error reports | `ariadne` or `miette` |
| REPL | `rustyline` |
| Pod serialization | `serde` + `postcard` (or `bincode`) |
| GPU | `wgpu`, `pollster`, `bytemuck` |
| Tests | `cargo test` + golden-file runner (`tests/programs/*.flk` + `*.out`) |

## Repo layout (single crate to start)

```
planguage/          (repo folder; language = Flock)
  Cargo.toml
  src/
    main.rs          // CLI: run, repl, check, gpus, bench
    lexer.rs  parser.rs  ast.rs
    types.rs         // type + placement checker
    interp.rs        // tree-walking interpreter (= inline execution)
    runtime/
      future.rs  thread.rs  pod.rs
    gpu/
      ir.rs  wgsl.rs  device.rs
  examples/phase1/ ... phase6/
  tests/programs/    // golden tests: *.flk + expected *.out
  vscode-flock/      // VS Code syntax highlighting
```

---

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

### Phase 6 — Efficiency + the validation demo  *(~1–2 weekends)*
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

**Done when / try it yourself**
```
flock bench examples/phase6/softmax.flk      # inline vs thread vs pod vs gpu table
flock run   examples/phase6/pipeline.flk     # the "pitch" program: a mixed-placement pipeline
```

### Phase 7 — GPU-side loops  *(~2–3 weekends, after Phase 6 is proven)*
- Compile a loop whose condition depends on GPU data (e.g. `while loss > 0.01`) so the CPU doesn't check it every iteration.
- Portable approach (WebGPU can't launch kernels from the GPU): submit iterations in **batches** (e.g. 64) in one command buffer; after each step a tiny kernel evaluates the condition and writes a stop flag; remaining steps use **indirect dispatch** with 0 workgroups once stopped.
- Result: one CPU sync per batch instead of per iteration, still on any GPU.
- Batch size chosen automatically (start fixed, tune later).

**Done when / try it yourself**
```
flock bench examples/phase7/train_loop.flk   # per-iteration host loop vs batched GPU loop
flock gpu-plan examples/phase7/train_loop.flk # shows the batched loop + stop-flag kernel
```

### Phase 8 — Native compiler (`flock build`)  *(~3–4 weekends, once the language design is stable)*
- Same front end (lexer, parser, type checker); new back end that turns typed code into machine code with **Cranelift** (the Rust-native code generator used by Wasmtime; much simpler than LLVM).
- Step A: a bytecode VM as an intermediate step (~2–3× over the slot-resolved interpreter).
- Step B: Cranelift JIT for `flock run` (near-native CPU speed).
- Step C: `flock build main.flk` produces a standalone executable, with the pod runtime linked in.
- The interpreter stays for the REPL and as the reference implementation that the compiler's output is tested against.

**Done when / try it yourself**
```
flock build examples/phase8/fib.flk -o fib.exe && ./fib.exe   # same output as `flock run`
flock bench examples/phase8/fib.flk                              # interpreter vs JIT vs native
```

---

## Later (not planned yet)
- **Mailboxes / channels between pods** — Ahmed's design.
- GPU autotuning: try several workgroup sizes per device and cache the fastest.
- Vendor-specific GPU-side loops (e.g. CUDA conditional graphs) as an optional fast path beyond Phase 7.
- Optional vendor fast paths (CUDA/Metal/HIP) behind the same GPU IR.
- Modules/imports, standard library, package manager.
- Pods on other machines (distributed placement).

## Open decisions
- Integer/float default widths (`int` = i64, `float` = f64 on CPU; GPU requires f32 — explicit conversion or auto-narrowing?).
