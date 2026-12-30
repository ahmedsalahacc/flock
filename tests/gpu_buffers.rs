//! `pod[gpu]` calls use GPU buffers again instead of making new ones. In a
//! test binary of its own because it counts the buffers the whole process
//! makes; its tests take turns for the same reason.

use std::process::Command;
use std::sync::{Mutex, MutexGuard};

use flock::gpu::device::{gpu, BufferStats, Gpu};

/// The GPU, for one test at a time. `None`: this machine has none.
fn take_gpu() -> Option<(&'static Gpu, MutexGuard<'static, ()>)> {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    match gpu() {
        Ok(g) => Some((g, turn)),
        Err(e) => {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI: {e}");
            eprintln!("note: no usable GPU here, skipping: {e}");
            None
        }
    }
}

/// Runs a program and returns the buffer counts before and after it.
fn run(gpu: &Gpu, source: &str) -> (BufferStats, BufferStats) {
    let before = gpu.buffer_stats();
    flock::run_source(source, Box::new(std::io::sink()), false).expect("runs");
    (before, gpu.buffer_stats())
}

/// 1,000 calls in a loop make a handful of buffers, not several each.
#[test]
fn a_loop_of_gpu_calls_reuses_its_buffers() {
    let Some((gpu, _turn)) = take_gpu() else {
        return;
    };
    for (what, source) in [
        (
            "scalars",
            "fn inc(x: f32) -> f32 { return x + 1.0 }
var s = f32(0)
for i in 0..1000 { s = await pod[gpu] inc(s) }
assert(s == 1000.0)",
        ),
        (
            "a new array each time, and an array back",
            "fn f(xs: [f32], k: f32) -> [f32] {
  let top = reduce(xs, max)
  return map(xs, (x) => x * k + top)
}
for i in 0..1000 {
  let r = await pod[gpu] f([f32(i), f32(0)], 0.5)
  assert(r[1] == f32(i))
}",
        ),
        (
            "chained",
            "fn step(w: [f32]) -> [f32] { return map(w, (x) => x * 0.5 + 1.0) }
var w = pod[gpu] step([1, 2, 3])
for i in 0..1000 { w = pod[gpu] step(w) }
assert((await w)[0] == 2.0)",
        ),
    ] {
        let (before, after) = run(gpu, source);
        let created = after.created - before.created;
        let reused = after.reused - before.reused;
        eprintln!("{what}: {created} buffers made, {reused} used again");
        // Chained calls are pods of their own, so several can be setting up
        // at once, each with its own buffers.
        assert!(created < 200, "{what}: 1000 calls made {created} buffers");
        assert!(reused >= 1000, "{what}: only {reused} used again");
    }
}

/// Buffers that nothing uses any more take a bounded amount of memory, also
/// when every call needs a different size.
#[test]
fn unused_buffers_take_bounded_memory() {
    let Some((gpu, _turn)) = take_gpu() else {
        return;
    };
    // About 4 MB for each result: 240 MB in all.
    let (_, after) = run(
        gpu,
        "import std.list
fn double(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }
let xs: [f32] = map(0..1_000_000, (i) => f32(i))
for i in 0..60 {
  let r = await pod[gpu] double(list.slice(xs, 0, 1_000_000 - i))
  assert(r[1] == 2.0)
}",
    );
    eprintln!("{after:?}");
    assert!(after.unused_bytes <= 128 << 20, "{after:?}");
    assert!(after.unused <= 256, "{after:?}");
}

/// The memory this process uses now, in MB.
fn memory_mb() -> usize {
    let id = std::process::id().to_string();
    let (output, unit) = if cfg!(windows) {
        let get = format!("(Get-Process -Id {id}).PrivateMemorySize64");
        (
            Command::new("powershell")
                .args(["-NoProfile", "-Command", &get])
                .output(),
            1 << 20,
        )
    } else {
        let args = ["-o", "rss=", "-p", &id];
        (Command::new("ps").args(args).output(), 1 << 10)
    };
    let output = output.expect("reads the memory use");
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim().parse::<usize>().expect("a number") / unit
}

/// Calls that fail after their arguments were uploaded kept all of it in
/// memory until a later call succeeded (review of #83).
#[test]
fn failing_calls_take_bounded_memory() {
    let Some((gpu, _turn)) = take_gpu() else {
        return;
    };
    let failing = |n: usize| {
        let source = format!(
            "fn dot(xs: [f32], ys: [f32]) -> f32 {{ return reduce(zip_with(xs, ys, (x, y) => x * y), (a, b) => a + b) }}
let short: [f32] = [1, 2]
let base = map(0..200_000, (i) => f32(i))
for i in 0..{n} {{
  let xs = push(base, f32(i))   // a new array each time
  let r = await pod[gpu] dot(xs, short) else f32(-1.0)
  assert(r == f32(-1.0))
}}"
        );
        run(gpu, &source);
    };
    failing(20);
    let before = memory_mb();
    for i in 0..1 { let t = std::time::Instant::now(); failing(50); eprintln!("TRY {} after {}: {} MB, {:?}", std::env::var("TRY").unwrap_or_default(), i * 50 + 50, memory_mb(), t.elapsed()); }
    let base = memory_mb();
    for i in 0..4 { let t = std::time::Instant::now(); run(gpu, "fn dbl(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }
let base = map(0..200_000, (i) => f32(i))
for i in 0..50 { let xs = push(base, f32(i))
  assert(len(await pod[gpu] dbl(xs)) == 200_001) }"); eprintln!("ok calls {i}: {} MB (from {base}), {:?}", memory_mb(), t.elapsed()); }
    let grown = memory_mb().saturating_sub(before);
    eprintln!("300 failing calls: {grown} MB more");
    assert!(grown < 100, "300 failing calls left {grown} MB");
}
