//! `game.run` with a real window. `main` is this program's own, because macOS
//! allows windows only on the main thread.
//!
//! Needs a screen: on Linux without one, `xvfb-run cargo test`.

#[cfg(not(feature = "game"))]
fn main() {}

#[cfg(feature = "game")]
fn main() -> std::process::ExitCode {
    // `cargo test NAME` and `--list` mean other tests.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let other = |a: &String| !a.starts_with('-') && !"game_window".contains(a.as_str());
    if args.iter().any(|a| a == "--list" || other(a)) {
        return std::process::ExitCode::SUCCESS;
    }
    flock::game::window::run_program(flock::STACK_SIZE, windows::all)
}

#[cfg(feature = "game")]
mod windows {
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use flock::game::window::{click_close, press, with_device};
    use flock::Session;

    const UP: i64 = 2;
    const SPACE: i64 = 4;

    const GAME: &str = "import std.game
import std.game.{Input, Step}
import std.time
import std.vec.{vec2}
let window = game.window(\"Flock test\", 320, 200)
fn draw(n: int) -> [game.Shape] {
  return [game.Circle(vec2(float(n % 320), 100.0), 20.0, game.RED), game.Text(\"{n}\", vec2(5.0, 5.0), 20.0, game.WHITE),
    game.Points([f32(9.0), f32(20.0)], [f32(50.0), f32(50.0)], 5.0, game.BLUE),
    game.Particles(game.fire(100), vec2(160.0, 200.0), float(n) / 60.0)]
}
// Ends after `n` updates.
fn count(n: int) -> int {
  return game.run_steps(window, 0, (s, input, dt) => if s + 1 == n { game.stop(n) } else { game.go_on(s + 1) }, draw)
}";

    fn run(s: &mut Session, source: &str) {
        if let Err(e) = s.run(source) {
            panic!("{source}\n{}\n{:?}", e.message, e.notes);
        }
    }

    /// Runs `f` after a while, when the window is there.
    fn later(f: impl FnOnce() + Send + 'static) {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(700));
            f();
        });
    }

    pub fn all() -> ExitCode {
        flock::interp::pool::has_big_stack();
        let mut s = Session::new(Box::new(std::io::stdout()), false, false);
        run(&mut s, GAME);
        if let Err(e) = s.run("assert(count(1) == 1)") {
            // CI has a screen everywhere.
            assert!(std::env::var_os("CI").is_none(), "{}", e.message);
            println!("note: skipping: {}", e.message);
            return ExitCode::SUCCESS;
        }
        // Each test on its own line, like the others.
        type Test = fn(&mut Session);
        let tests: [(&str, Test); 7] = [
            ("a_game_runs_60_times_a_second", speed),
            ("keys_reach_update_once", keys),
            ("closing_the_window_ends_the_game", close),
            ("an_error_closes_the_window", error),
            ("a_lost_gpu_is_opened_again", lost),
            ("a_gpu_lost_while_the_window_opens", lost_at_once),
            ("pods_and_the_window_lose_the_same_gpu", both_lost),
        ];
        for (name, test) in tests {
            test(&mut s);
            println!("test {name} ... ok");
        }
        ExitCode::SUCCESS
    }

    fn speed(s: &mut Session) {
        let start = Instant::now();
        run(s, "assert(count(90) == 90)");
        let took = start.elapsed().as_secs_f64();
        // 1.5 seconds and the time to open the window. Never faster.
        assert!((1.35..10.0).contains(&took), "{took}");
    }

    fn keys(s: &mut Session) {
        later(|| {
            press(UP, true);
            std::thread::sleep(Duration::from_millis(200));
            press(UP, false);
            // So short that both are in the same update.
            press(SPACE, true);
            press(SPACE, false);
        });
        run(
            s,
            "struct Seen { held: int, pressed: [game.Key], released: [game.Key] }
fn see(s: Seen, input: Input, dt: float) -> Step[Seen] {
  var n = s
  if input.is_held(game.Up) { n.held = s.held + 1 }
  for k in input.pressed { n.pressed.push(k) }
  for k in input.released { n.released.push(k) }
  return if contains(n.released, game.Space) { game.stop(n) } else { game.go_on(n) }
}
let seen = game.run_steps(window, Seen { held: 0, pressed: [], released: [] }, see, (s) => draw(s.held))
assert(seen.held >= 5 and seen.held <= 40)
assert(\"{seen.pressed}\" == \"[Up, Space]\")
assert(\"{seen.released}\" == \"[Up, Space]\")",
        );
    }

    fn close(s: &mut Session) {
        later(click_close);
        run(
            s,
            "assert(game.run(window, 0, (n, input, dt) => n + 1, draw) > 5)",
        );
        // And a new window can be opened.
        run(s, "assert(count(5) == 5)");
    }

    fn error(s: &mut Session) {
        let e = s
            .run("let _ = game.run(window, 0, (n, input, dt) => [1, 2][n], draw)")
            .unwrap_err();
        assert!(e.message.contains("out of bounds"), "{}", e.message);
        let nan = "game.run(window, 0, (n, input, dt) => n, (n) => [game.Circle(vec2(0.0, 0.0 / 0.0), 1.0, game.RED)])";
        let e = s.run(&format!("let _ = {nan}")).unwrap_err();
        assert!(e.message.contains("`Circle`"), "{}", e.message);
        run(s, "assert(count(5) == 5)");
    }

    fn lost(s: &mut Session) {
        later(|| with_device(|d| d.destroy()));
        run(s, "assert(count(90) == 90)");
    }

    /// Before the first picture too: wgpu panics when it's asked for a picture
    /// of a surface that it couldn't set up.
    fn lost_at_once(s: &mut Session) {
        let end = Instant::now() + Duration::from_millis(1500);
        std::thread::spawn(move || {
            while Instant::now() < end {
                with_device(|d| d.destroy());
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        for _ in 0..3 {
            run(s, "assert(count(5) == 5)");
        }
        std::thread::sleep(end.saturating_duration_since(Instant::now()));
        run(s, "assert(count(5) == 5)");
    }

    /// On Windows both use the card's one DX12 device: neither can open it
    /// again before the other has let go.
    fn both_lost(s: &mut Session) {
        run(
            s,
            "fn total(xs: [f32]) -> f32 { return reduce(xs, (a, b) => a + b) }
let xs: [f32] = map(0..1000, (i) => f32(i))
fn sum(s: int, input: Input, dt: float) -> Step[int] {
  let t = await pod[gpu] total(xs) else f32(-1)
  let n = if t == 499500.0 { s + 1 } else { s }
  return if n == 90 { game.stop(n) } else { game.go_on(n) }
}
assert(await pod[gpu] total(xs) == 499500.0)",
        );
        later(remove);
        run(s, "assert(game.run_steps(window, 0, sum, draw) == 90)");
    }

    #[cfg(windows)]
    fn remove() {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D12::ID3D12Device5;
        with_device(|device| unsafe {
            match device.as_hal::<wgpu::hal::api::Dx12>() {
                Some(d) => {
                    // Windows' software GPU goes on with its work after
                    // this, in memory that wgpu lets go of: a crash.
                    let idle = device.poll(wgpu::PollType::wait_indefinitely());
                    idle.expect("the GPU is done");
                    let d: ID3D12Device5 = d.raw_device().cast().expect("Windows 10 or later");
                    d.RemoveDevice();
                }
                None => device.destroy(),
            }
        });
    }

    #[cfg(not(windows))]
    fn remove() {
        with_device(|d| d.destroy());
        flock::gpu::device::lose_gpu(true);
    }
}
