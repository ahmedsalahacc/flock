//! That `pod[gpu]` calls leave nothing behind (#81). In a test binary of its
//! own, with one test, because it counts every byte the process allocates.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: passes every call on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Relaxed);
        System.dealloc(p, layout)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

// #81: wgpu keeps about 300 bytes for each thread that ever used the GPU,
// and every call had a thread of its own.
#[test]
fn fix_gpu_calls_leave_nothing_behind() {
    if let Err(e) = flock::gpu::device::gpu() {
        assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI: {e}");
        eprintln!("note: no usable GPU here, skipping: {e}");
        return;
    }
    let mut session = flock::Session::new(Box::new(std::io::sink()), true, false);
    session
        .run("fn inc(x: f32) -> f32 { return x + 1.0 }")
        .expect("runs");
    // One after another, and started before the last one is done.
    let mut calls = |n: usize| {
        for each in ["s = await pod[gpu] inc(s)", "w = pod[gpu] inc(w)"] {
            session
                .run(&format!(
                    "if true {{\nvar s = f32(0)\nvar w = pod[gpu] inc(s)\nfor i in 0..{n} {{ {each} }}\nlet _ = await w\n}}"
                ))
                .expect("runs");
        }
    };
    calls(500);
    let before = LIVE.load(Relaxed);
    calls(3000);
    let grown = LIVE.load(Relaxed) - before;
    let threads = session.pod_threads_started();
    eprintln!("6000 calls left {grown} bytes ({threads} threads)");
    // It was about 1.6 MB.
    assert!(
        grown < 300_000,
        "6000 calls left {grown} bytes ({threads} threads)"
    );
}
