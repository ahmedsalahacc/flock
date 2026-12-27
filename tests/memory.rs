//! How much memory arrays take. In a test binary of its own, with one test,
//! because it counts every byte the process allocates.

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

// An `[int]` or `[float]` takes 8 bytes per element and an `[f32]` 4, not
// the 32 of a `Value`: kept in a variable, and at the peak while a built-in
// makes it. Going through a range doesn't build it first, and sorting,
// reversing and joining work on the numbers directly.
#[test]
fn numbers_in_arrays_take_their_own_size() {
    const N: usize = 1_000_000;
    // Room for the program itself and everything else.
    const OTHER: usize = 1_000_000;
    let mut session = flock::Session::new(Box::new(std::io::sink()), false, false);
    session
        .run("import std.list\nlet xs = map(0..1_000_000, (i) => (i * 7919) % 1_000_003)\nlet fs = map(xs, (x) => float(x))\nlet parts = list.chunks(xs, 1000)")
        .expect("runs");
    for (source, kept, making) in [
        ("map(0..1_000_000, (i) => i)", 8, 8),
        ("map(0..1_000_000, (i) => float(i))", 8, 8),
        ("map(0..1_000_000, (i) => f32(i))", 4, 4),
        ("fold(0..1_000_000, 0, (a, i) => a + i)", 0, 0),
        // Growing: up to twice the room, and a copy while it moves.
        ("filter(0..1_000_000, (i) => i >= 0)", 16, 24),
        ("list.sort(xs)", 8, 8),
        ("list.sort(fs)", 8, 8),
        ("list.reverse(xs)", 8, 8),
        ("list.concat(xs, xs)", 16, 16),
        ("list.flatten(parts)", 8, 8),
        // Also a set of the ints seen so far.
        ("list.unique(xs)", 16, 48),
    ] {
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        let name = format!("a{}", source.replace(|c: char| !c.is_alphanumeric(), "_"));
        session
            .run(&format!("let {name} = {source}"))
            .expect("runs");
        let live = LIVE.load(Relaxed) - before;
        let peak = PEAK.load(Relaxed) - before;
        assert!(live < kept * N + OTHER, "`{source}` keeps {live} bytes");
        assert!(peak < making * N + OTHER, "`{source}` needs {peak} bytes");
    }
}
