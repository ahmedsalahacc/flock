//! How much memory reading a message of an isolated pod takes. In a test
//! binary of its own, with one test, because it counts every byte the
//! process allocates.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use flock::array::Array;
use flock::ast::Defs;
use flock::value::Value;
use flock::wire;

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

/// The most memory `f` had in use at once, on top of what was there.
fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let result = f();
    (result, PEAK.load(Relaxed) - before)
}

#[test]
fn messages_take_no_more_memory_than_they_need() {
    const N: usize = 1_000_000;
    const OTHER: usize = 1000;
    let defs = Defs::default();

    // Sending a million ints takes one buffer of 8 bytes each, and reading
    // them one array of 8 bytes each: no copies, nothing that grows.
    let args = [Value::Array(Array::from((0..N as i64).collect::<Vec<_>>()))];
    let (sent, used) = peak(|| wire::encode_values(&args).unwrap());
    assert!(used < 8 * N + OTHER, "sending took {used} bytes");
    let (back, used) = peak(|| wire::decode_values(&sent, &defs).unwrap());
    assert!(used < 8 * N + OTHER, "reading took {used} bytes");
    assert!(back[0].equals(&args[0]));

    // A length with nothing behind it is an error, not gigabytes: for each
    // tag that has one, in front of a few bytes that are there.
    let huge = u32::MAX.to_le_bytes();
    for tag in 0..=u8::MAX {
        let message = [&[tag][..], &huge, &[0; 20]].concat();
        let read = || wire::decode_value(&mut wire::Dec::new(&message), &defs).is_err();
        let (failed, used) = peak(read);
        assert!(used < OTHER, "tag {tag} took {used} bytes");
        // The tags of values without a length read something else here.
        assert!(
            failed || matches!(tag, 0..=3 | 6 | 11..=13 | 21),
            "tag {tag}"
        );
    }
    let message = [&huge[..], &[0; 20]].concat();
    let (r, used) = peak(|| wire::decode_values(&message, &defs).is_err());
    assert!(r && used < OTHER, "a list of values took {used} bytes");

    // The same for a whole frame, which is read from a pipe: at most 1 MB
    // is set aside before the bytes are there.
    let frame = [&[wire::F_RESULT][..], &huge, &[0; 20]].concat();
    let (r, used) = peak(|| wire::read_frame(&mut &frame[..]).is_err());
    assert!(r && used < 2_000_000, "a frame took {used} bytes");
}
