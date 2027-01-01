//! That starting pods in a loop doesn't fill the memory. In a test binary of
//! its own, with one test, because it counts every byte the process
//! allocates (see `memory.rs`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::Duration;

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

// SAFETY: passes every call on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size() as isize;
        PEAK.fetch_max(LIVE.fetch_add(size, Relaxed) + size, Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Relaxed);
        System.dealloc(p, layout)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The most memory `source` takes at once, on top of what was there.
fn peak(session: &mut flock::Session, source: &str) -> isize {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    session.run(source).map_err(|e| e.message).expect("runs");
    PEAK.load(Relaxed) - before
}

#[test]
fn starting_pods_in_a_loop_keeps_memory_level() {
    // One pool thread, so a pod that starts others keeps them from running.
    std::env::set_var("FLOCK_POD_THREADS", "1");
    let n = if cfg!(debug_assertions) {
        100_000
    } else {
        1_000_000
    };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(flock::STACK_SIZE)
        .spawn(move || {
            flock::interp::pool::has_big_stack();
            let mut session = flock::Session::new(Box::new(std::io::sink()), false, false);
            session
                .run("fn inc(x: int) -> int { return x + 1 }")
                .map_err(|e| e.message)
                .expect("runs");
            for (what, source, limit) in [
                ("dropped", "for i in 0..N { let _ = pod[thread] inc(i) }", 1_000_000),
                (
                    "awaited in batches",
                    "for i in 0..N / 100 { let ps = map(0..100, (j) => pod[thread] inc(j))\nlet s = fold(ps, 0, (a, p) => a + await p) }",
                    1_000_000,
                ),
                (
                    "a chain",
                    "if true { var w = pod[thread] inc(0)\nfor i in 0..N { w = pod[thread] inc(w) }\nlet last = await w }",
                    1_000_000,
                ),
                // 200 kB for each pod that hasn't run: 256 of them, not all 600.
                // One mailbox let the main program start them all (#119).
                (
                    "with an unused mailbox",
                    "import std.mailbox
fn total(xs: [int]) -> int { return fold(0..5, 0, (n, i) => n + fold(xs, 0, (a, b) => a + b)) }
let unused: Mailbox[int] = mailbox.new(1)
let xs = map(0..25_000, (i) => i)
for i in 0..600 { var ys = xs
  ys[0] = i
  let _ = pod[thread] total(ys) }",
                    60_000_000,
                ),
                // About 0.7 kB for each of the 10,000 that can wait.
                (
                    "started by a pod",
                    "fn many() -> int { for i in 0..N { let _ = pod[thread] inc(i) }\nreturn 0 }\nlet done = await pod[thread] many()",
                    20_000_000,
                ),
            ] {
                let source = source.replace("0..N / 100", &format!("0..{}", n / 100));
                let used = peak(&mut session, &source.replace('N', &n.to_string()));
                eprintln!("{n} pods, {what}: {used} bytes at the peak");
                assert!(used < limit, "{what}: {used} bytes");
            }
            let _ = tx.send(());
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(100))
        .expect("passes in time");
}
