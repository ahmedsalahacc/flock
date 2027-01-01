# Flock

A small, clean, functional language where code runs sequentially by default and
**where a call runs is chosen at the call site** (`pod[thread]`, `pod[isolated]`, `pod[gpu]`).
See [docs/LANGUAGE.md](docs/LANGUAGE.md) for the full language reference, [docs/STDLIB.md](docs/STDLIB.md) for the standard library, and [ROADMAP.md](ROADMAP.md) for the plan.

**Current status: Phase 6** — `pod[thread]`, `pod[isolated]` and `pod[gpu]`: run any call on another thread, in a separate process, or on any GPU (Vulkan, Metal, DX12 or OpenGL via `wgpu`). Pods can take other pods' futures, GPU results stay on the GPU between `pod[gpu]` calls, GPU kernels are fused, and `flock bench` compares every placement.

## Build and try it

```powershell
cargo test                                                  # unit + golden tests
cargo run --release -- run examples/phase3/parallel_sum.flk # inline vs 4 pods, with a speed-up
cargo run -- run --trace examples/phase3/hello_threads.flk  # watch pods start and finish
cargo run -- run examples/phase3/thread_error.flk           # an error inside a pod
cargo run -- run examples/phase4/crash.flk                  # an isolated pod crashes, main carries on
cargo run -- run examples/phase4/two_pods.flk               # separate processes, separate pod_id()s
cargo run --release -- run examples/phase4/heavy.flk        # 4 thread pods vs 4 isolated pods
cargo run -- gpus                                           # the GPUs Flock can use; FLOCK_GPU=<n> picks one
cargo run -- run examples/phase5/saxpy.flk                  # the same function inline and on the GPU
cargo run -- gpu-plan examples/phase5/softmax.flk           # how softmax becomes 4 GPU kernels
cargo run --release -- run examples/phase5/bench.flk        # inline vs GPU timings
cargo run --release -- run examples/phase6/pipeline.flk     # GPU -> isolated -> thread pipeline; crashes lose one frame
cargo run --release -- run examples/phase6/train.flk        # chained GPU steps vs awaiting each one
cargo run --release -- bench examples/phase6/softmax.flk    # the same program inline / thread / isolated / gpu
cargo run --release -- run examples/phase9/pong.flk         # Pong in a window
cargo run --release -- run examples/games/snake/window.flk    # Snake in a window
cargo run --release -- run examples/phase9/level.flk        # a small jump-and-run
cargo run --release -- run examples/phase9/particles.flk    # 100,000 stars and 100,000 particles
cargo run -- run examples/phase9/shapes.flk                 # draws shapes and text to shapes.png
cargo run -- run examples/phase9/sounds.flk                 # plays a short melody
cargo run -- run examples/phase2/ok.flk           # structs, lambdas, fold/reduce
cargo run -- run examples/phase2/structs.flk      # structs are values
cargo run -- check examples/phase2/type_err.flk   # a type error, found before running
cargo run -- check examples/phase2/unused.flk     # an ignored push() result
cargo run -- repl
```

Install `flock` on your PATH so you can drop `cargo run --`:

```powershell
cargo install --path .
flock check examples/phase2/ok.flk
flock run examples/phase2/fib.flk
```

On Linux, sound in `std.game` needs ALSA: `sudo apt install libasound2-dev` (Debian, Ubuntu) or `sudo dnf install alsa-lib-devel` (Fedora) before you build. To build without sound, and without that package:

```bash
cargo build --release --no-default-features --features game
```

### With Docker

No Rust needed: the image builds `flock` and runs it. It includes Mesa's software GPU, so `pod[gpu]` works on any machine (slowly: it runs on the CPU).

```bash
docker build -t flock .
docker run --rm flock run /usr/share/flock/examples/phase7/dice.flk   # the examples are in the image
docker run --rm -v "$PWD:/work" flock run main.flk                    # your own files: the folder is mounted at /work
docker run --rm -it flock repl                                        # -it for the REPL and anything that reads input
```

`docker build -t flock:slim --target slim .` builds a smaller image (129 MB instead of 488 MB) without the software GPU. There, `pod[gpu]` reports that no GPU is available, unless you pass one in from the host.

Syntax highlighting for `.flk` files: see [vscode-flock/README.md](vscode-flock/README.md).

## A quick tour

```
struct Item {
  name: str,
  price: float,
  qty: int
}

// Parameters need types; the return type follows `->`.
// Functions return values only with `return`.
fn total(items: [Item]) -> float {
  return fold(items, 0.0, (acc, it) => acc + it.price * it.qty)
}

fn main() {
  let cart = [                                   // types are inferred: [Item]
    Item { name: "coffee", price: 4.5, qty: 2 },
    Item { name: "bagel", price: 2.25, qty: 3 },
  ]
  var count = 0                                  // `var` is mutable, `let` isn't
  for it in cart { count = count + it.qty }

  let label = if count > 3 { "big order" } else { "small order" }   // `if` is an expression
  show(label, total(cart))                       // big order 15.75
  show(map(cart, (it) => it.name))               // lambdas infer their types: ["coffee", "bagel"]
}
```

Enums hold one of several shapes of data, and `match` takes them apart (the checker makes sure every case is handled):

```
enum Room {
  Rect { width: float, length: float },
  Circle(float),
}

fn area(room: Room) -> float {
  return match room {
    Rect { width, length } => width * length,
    Circle(r) => 3.14159 * r * r,              // r: the value stored in Circle(...)
  }
}

fn parse_age(s: str) -> Result[int, str] {     // Option and Result are built in
  if len(s) == 0 { return Err("empty") }
  return Ok(int(s))
}
```

What the checker guarantees before anything runs:

- **Types match**: `area(3, "4")` → `expected int, found str`. Ints become floats where a float is expected; nothing else converts silently.
- **Scoping rules hold**: `let` can't be reassigned, functions can't see top-level `var`s, lambdas capture *values* (a snapshot), never variables.
- **No silently ignored values**: `push(xs, 1)` on its own line, or a line that starts with `- 3`, is an error.
- **Functions return on every path** and never end on a forgotten value.

These are the rules `pod[...]` calls rely on: a pod always gets a snapshot, so moving a call to a thread (and later a process or the GPU) can't change its result.

### The standard library

```
import std.fs
import std.string
import std.map

fn count_words(path: str) -> Result[{str: int}, str] {
  let text = fs.read_file(path)?            // `?` passes an Err on
  var counts: {str: int} = {:}
  for w in string.split(string.lower(text), " ") {
    counts[w] = map.get_or(counts, w, 0) + 1
  }
  return Ok(counts)
}

match count_words("notes.txt") {
  Ok(c) => show("{len(c)} different words"),
  Err(e) => show("can't count: {e}"),
}
```

Modules (`import`, `pub`), string interpolation, maps, sets, tuples, seeded random numbers, JSON and files: see [docs/STDLIB.md](docs/STDLIB.md). `flock test tests/std/` runs the library's own tests; `flock test tests/std/ sort` runs only the ones whose name contains `sort`.

## Pods

```
import std.math

fn work(a: int, b: int) -> int { ... }

let size = math.div(n, 4)
let jobs = map(0..4, (p) => pod[thread] work(p * size, (p + 1) * size))   // 4 threads at once
let total = fold(jobs, 0, (acc, job) => acc + await job)                   // wait for each
```

`pod[thread] f(x)` starts the call on another thread and returns a `Future[T]`; `await` gives the result. Errors inside a pod are reported at the `await`, pointing at the failing line inside the pod.

`pod[isolated] f(x)` does the same in a **separate process**: if it crashes (or calls `exit`), only the pod stops, and the caller can carry on:

```
let reading = await pod[isolated] read_sensor(port) else 0   // 0 if the pod failed or crashed
```

`pod[gpu] f(x)` compiles `f` into GPU kernels (written with `f32`, `map`, `zip_with` and `reduce`) and runs it on any GPU:

```
fn softmax(x: [f32]) -> [f32] {
  let m = reduce(x, max)
  let e = map(x, (v) => exp(v - m))
  let s = reduce(e, (a, b) => a + b)
  return map(e, (v) => v / s)
}
let probs = await pod[gpu] softmax(scores) else softmax(scores)   // inline if there's no GPU
```

Pods can take other pods' futures and wait for them themselves, so a whole pipeline can be queued with one `await` at the end. Between `pod[gpu]` calls the data never leaves the GPU:

```
var w = pod[gpu] step(f32(0), xs, ys)
for i in 0..1000 { w = pod[gpu] step(w, xs, ys) }      // queued on the GPU, no waiting
show(await w)
```

Pods can also talk while they run: a `Mailbox` passes messages, and a `Shared` holds one value that several pods change.

```
let box: Mailbox[str] = mailbox.new(100)
let loader = pod[thread] load(box)             // box.send(...), then box.close()
for image in box { show("got {image}") }       // waits for each message

let hits = shared.new(0)
hits.update((n) => n + 1)                      // from any thread pod; no update gets lost
```

See [docs/LANGUAGE.md](docs/LANGUAGE.md#pods-running-calls-on-other-threads-and-processes), [mailboxes](docs/LANGUAGE.md#mailboxes-pods-that-talk), [shared values](docs/LANGUAGE.md#shared-values) and [GPU pods](docs/LANGUAGE.md#gpu-pods-podgpu).

## Speed

Each function is compiled to bytecode the first time it's called, with its variables in numbered registers. Arrays of numbers are stored compactly, and built-ins such as `sort` and `sum` work on them directly.

Release build, Dec 2026, 2-core VM (CPython 3.13 for comparison):

| | Flock | CPython |
|---|---|---|
| `fib(30)` | 62 ms | 84 ms |
| `s = s + i % 7`, 3 million steps | 77 ms | 94 ms |

`examples/phase8/calls.flk` shows the difference between the VM and the older tree-walking interpreter. Native compilation is Phase 11 (see ROADMAP).

Pods are cheap to start: about 3–7 µs for a `pod[thread]` and well under 1 ms for a `pod[isolated]` once its process runs (the first takes a few ms). `flock bench examples/phase8/pods.flk` compares the ways to run many small ones.

Phase 3 made values thread-safe (atomic reference counts), which costs about 10% in single-threaded code; `pod[thread]` gives that back many times over on multi-core work (`examples/phase3/parallel_sum.flk`: 1.8× on a 2-core machine).

## Layout

```
src/
  main.rs      CLI: run, check, repl, gpus, gpu-plan, bench, --version
  lib.rs       Session: lex -> parse -> check -> interpret
  lexer.rs     source -> tokens
  parser.rs    tokens -> AST (recursive descent + Pratt precedence)
  ast.rs       syntax tree types (the checker fills in slots and field indexes)
  types.rs     types and unification (inference with constraints)
  check.rs     type checker, scoping rules, unused values, slot resolution
  value.rs     runtime values (copy-on-write arrays, strings and structs; futures)
  builtins.rs  every function written in Rust, by number: its name and effect
  interp.rs    runs a checked program; one interpreter per thread
  interp/      the tree-walker (tree.rs), the bytecode VM (vm.rs, vm/), built-ins (builtins.rs, stdlib.rs), operators (ops.rs), pods (pods.rs, runtime.rs)
  error.rs     errors with file:line:col and a caret snippet
  gpu/         pod[gpu]: compiler to GPU steps + fusion (mod.rs), WGSL shaders (wgsl.rs), wgpu runtime (device.rs)
  game/        std.game: shapes to triangles (paint.rs), text (glyphs.rs), images (images.rs), many dots and particles (dots.rs), drawing with wgpu (render.rs), the window (window.rs), sound (sound.rs)
  bench.rs     flock bench: one run per placement, and the report
tests/
  golden.rs    runs every tests/programs/*.flk and compares output; tests `flock check`
  programs/    NAME.flk + NAME.out (expected stdout) [+ NAME.err (expected error)]
  gpu/         programs that run on a GPU (skipped when none is available; required on CI)
  pictures/    programs that draw with std.game, and what their pictures must look like
  sounds/      small WAV, OGG and MP3 files
  bench/       a small program for the `flock bench` test
examples/phase0/ ... examples/phase6/
docs/LANGUAGE.md  the language reference
docs/STDLIB.md    the standard library
std/              the standard library's Flock source (built into the binary)
vscode-flock/     VS Code syntax highlighting
```

### Adding a golden test

Create `tests/programs/my_test.flk` and `tests/programs/my_test.out` with the exact
expected output. For a program that should fail, also add `my_test.err` with the exact
error text. Then `cargo test`.

The golden tests also run with every array stored as general values instead of plain
numbers. If only that run fails, reproduce it with `FLOCK_ARRAYS=boxed cargo test --test golden`,
or `FLOCK_ARRAYS=boxed flock run my_test.flk` for one program.

They run on both engines too. The bytecode VM runs programs normally, and
`FLOCK_ENGINE=tree` picks the tree-walking interpreter, the simpler reference
implementation. Both must print exactly the same. If they don't, one of them has a bug.
