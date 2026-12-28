//! How much memory a `pod[gpu]` call takes on the CPU. In a test binary of
//! its own, with one test, because it counts every byte the process
//! allocates (see `memory.rs`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: passes every call on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        System.dealloc(p, layout)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

// An `[f32]` is written straight to the GPU's memory, and a result read back
// is the array's storage: no copies in between, and no 32-byte `Value` for
// each number.
//
// On Linux's software GPU the peaks are 0, 4, 4 and 0 bytes per element;
// going through `Value`s they were 8, 36, 36 and 6. The limits leave room
// for `wgpu` itself: with OpenGL it can keep a copy of a buffer (4 bytes per
// element) in the process's memory.
#[test]
fn a_gpu_call_copies_numbers_only_to_and_from_the_gpu() {
    if let Err(e) = flock::gpu::device::gpu() {
        assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI: {e}");
        eprintln!("note: no usable GPU here, skipping: {e}");
        return;
    }
    const N: usize = 1_000_000;
    // Room for the program itself and everything else.
    const OTHER: usize = 1_000_000;
    let mut session = flock::Session::new(Box::new(std::io::sink()), false, false);
    // The first calls also compile the kernels.
    session
        .run(
            "fn double(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }
fn total(xs: [f32]) -> f32 { return reduce(xs, (a, b) => a + b) }
let one: [f32] = [1]
let warm = (await pod[gpu] double(one), await pod[gpu] total(one))
let a = map(0..1_000_000, (i) => f32(i))
let b = map(0..1_000_000, (i) => f32(i))
let c = map(0..1_000_000, (i) => f32(i))",
        )
        .expect("runs");
    for (i, (source, limit)) in [
        // Upload only.
        ("await pod[gpu] total(a)", 6),
        // Upload and read back.
        ("await pod[gpu] double(b)", 16),
        // One upload and one read back for the two calls.
        ("await pod[gpu] double(pod[gpu] double(c))", 16),
        // What `else` runs without a GPU: the same tree of sums on the CPU.
        ("total(a)", 3),
    ]
    .into_iter()
    .enumerate()
    {
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        session.run(&format!("let r{i} = {source}")).expect("runs");
        let peak = PEAK.load(Relaxed).saturating_sub(before);
        eprintln!("`{source}`: {peak} bytes at the peak");
        assert!(peak < limit * N + OTHER, "`{source}` needs {peak} bytes");
    }
}
