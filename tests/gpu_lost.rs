//! `pod[gpu]` after the GPU was lost, as when its driver restarts (issue
//! #91). In a test binary of its own, with one test at a time, because the
//! whole process shares the GPU.

use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::Duration;

use flock::gpu::device::{gpu, lose_gpu};
use flock::Session;

const FNS: &str = "fn twice(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }
fn total(xs: [f32]) -> f32 { return reduce(xs, (a, b) => a + b) }
let xs: [f32] = map(0..1000, (i) => f32(i))";

/// `None`: this machine has no GPU.
fn turn() -> Option<MutexGuard<'static, ()>> {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = gpu() {
        assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI: {e}");
        eprintln!("note: no usable GPU here, skipping: {e}");
        return None;
    }
    Some(turn)
}

/// On a thread like the main program's.
fn with_session(test: impl FnOnce(&mut Session) + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .stack_size(flock::STACK_SIZE)
        .spawn(move || {
            flock::interp::pool::has_big_stack();
            let mut session = Session::new(Box::new(std::io::sink()), false, false);
            run(&mut session, FNS);
            test(&mut session);
            let _ = tx.send(());
        })
        .unwrap();
    if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(60)) {
        panic!("still running");
    }
    thread.join().unwrap();
}

fn run(session: &mut Session, source: &str) {
    let r = session.run(source);
    r.map_err(|e| format!("{}\n{:?}", e.message, e.notes))
        .unwrap();
}

/// The same function and the same array, whose kernel and copy were on the
/// GPU that's gone.
#[test]
fn later_calls_use_a_new_gpu() {
    let Some(_turn) = turn() else { return };
    with_session(|s| {
        for _ in 0..3 {
            run(s, "assert(await pod[gpu] total(xs) == 499500.0)");
            run(s, "assert((await pod[gpu] twice(xs))[7] == 14.0)");
            let before = Arc::downgrade(&gpu().unwrap());
            lose_gpu(false);
            run(s, "assert(await pod[gpu] total(xs) == 499500.0)");
            assert_eq!(before.strong_count(), 0);
        }
        // A result that was read back before is a value like any other.
        run(s, "let ys = await pod[gpu] twice(xs)");
        lose_gpu(false);
        run(s, "assert(await pod[gpu] total(ys) == 999000.0)");
    });
}

/// A result that was still on the GPU is gone, and the error says why.
#[test]
fn results_on_the_lost_gpu_are_errors() {
    let Some(_turn) = turn() else { return };
    with_session(|s| {
        run(s, "let a = pod[gpu] twice(xs)\nlet b = pod[gpu] twice(xs)");
        // Both have submitted their work.
        std::thread::sleep(Duration::from_millis(500));
        lose_gpu(false);
        let e = s.run("let _ = await a").unwrap_err();
        let why = "the GPU was lost (its driver restarted, or it was unplugged)";
        assert_eq!(e.message, format!("{why} before this result was read back"));
        let e = s.run("let _ = await pod[gpu] total(b)").unwrap_err();
        assert!(e.message.starts_with(why), "{}", e.message);
        assert!(e.message.contains("an earlier pod[gpu]"), "{}", e.message);
        run(s, "assert(await b else [f32(5)] == [f32(5)])");
        run(s, "assert(await pod[gpu] total(xs) == 499500.0)");
    });
}

/// With DX12 a lost GPU can't be opened again while anything holds on to it.
/// Here: kernels, copies of arrays, and a result that nobody has awaited.
#[test]
fn nothing_holds_on_to_the_lost_gpu() {
    let Some(_turn) = turn() else { return };
    with_session(|s| {
        run(s, "let kept = pod[gpu] twice(xs)");
        std::thread::sleep(Duration::from_millis(500));
        let now = gpu().unwrap();
        let (before, name) = (Arc::downgrade(&now), now.info.name.clone());
        drop(now);
        lose_gpu(false);
        run(s, "assert(await pod[gpu] total(xs) == 499500.0)");
        assert_eq!(before.strong_count(), 0);
        assert_eq!(gpu().unwrap().info.name, name);
        run(s, "assert(await kept else [f32(5)] == [f32(5)])");
    });
}

/// `std.game` draws with the same GPU, and keeps some things on it.
#[test]
#[cfg(feature = "game")]
fn pictures_use_a_new_gpu() {
    let Some(_turn) = turn() else { return };
    with_session(|s| {
        let file = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("lost.png");
        let picture = format!(
            "match game.save_picture({file:?}, game.window(\"\", 50, 50), shapes) {{
  Ok(_) => {{}}
  Err(e) => assert(false)
}}"
        );
        run(
            s,
            "import std.game\nimport std.vec.{vec2}
fn sprite() -> game.Shape {
  return match game.load_image(\"examples/phase9/assets/sprites.png\") {
    Ok(image) => game.Sprite(image, vec2(25.0, 30.0), 0.5, 0.0)
    Err(_) => game.Circle(vec2(0.0, 0.0), 1.0, game.RED)
  }
}
let shapes = [
  game.Text(\"hi\", vec2(5.0, 5.0), 20.0, game.WHITE),
  sprite(),
  game.Points([f32(5)], [f32(5)], 4.0, game.RED),
  game.Particles(game.effect(10), vec2(25.0, 25.0), 0.1),
]",
        );
        run(s, &picture);
        let first = std::fs::read(&file).unwrap();
        for _ in 0..2 {
            let before = Arc::downgrade(&gpu().unwrap());
            lose_gpu(false);
            std::fs::remove_file(&file).unwrap();
            run(s, &picture);
            assert_eq!(before.strong_count(), 0);
            assert!(std::fs::read(&file).unwrap() == first);
        }
    });
}

/// While several pods use it: each result is right or an error, and it all
/// works afterwards.
#[test]
fn losing_it_while_pods_use_it() {
    let Some(_turn) = turn() else { return };
    // A few times only: opening a GPU can take 0.2 s.
    let loser = std::thread::spawn(move || {
        for _ in 0..10 {
            lose_gpu(true);
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    with_session(|s| {
        run(
            s,
            "fn steps(k: int) -> int {
  var lost = 0
  for i in 0..100 {
    let ys = map(xs, (x) => x + f32(k))
    let sum = await pod[gpu] total(pod[gpu] twice(ys)) else f32(-1)
    if sum == -1.0 { lost = lost + 1 } else { assert(sum == f32(999000 + 2000 * k)) }
  }
  return lost
}
let lost = fold(map(0..4, (k) => pod[thread] steps(k)), 0, (a, p) => a + await p)",
        );
    });
    loser.join().unwrap();
    with_session(|s| run(s, "assert(await pod[gpu] total(xs) == 499500.0)"));
}
