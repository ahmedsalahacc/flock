//! `flock run --record` and `--replay`, with a real window. On Linux without
//! a screen: `xvfb-run cargo test`.
#![cfg(feature = "game")]

use std::process::Command;

/// Walks about at random, and ends by itself after 40 updates.
const GAME: &str = "import std.game
import std.game.{Input, Step}
import std.random
import std.random.{Rng}

struct Walk { at: int, n: int, ups: int, rng: Rng }

fn update(w: Walk, input: Input, dt: float) -> Step[Walk] {
  let (by, rng) = random.next_int(w.rng, -5, 5)
  let next = Walk {
    at: w.at + by,
    n: w.n + 1,
    rng: rng,
    ups: if input.was_pressed(game.Up) { w.ups + 1 } else { w.ups },
  }
  return if next.n == 40 { game.stop(next) } else { game.go_on(next) }
}

let start = Walk { at: 0, n: 0, ups: 0, rng: random.new(random.random_seed()) }
let w = game.run_steps(game.window(\"Walk\", 200, 100), start, update, (w) => [])
show(w.at, w.ups)
";

/// The output, the errors, and if it went well.
fn flock(args: &[&str]) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_flock"))
        .arg("run")
        .args(args)
        .output()
        .unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap().replace('\r', "");
    (text(out.stdout), text(out.stderr), out.status.success())
}

fn file(name: &str, text: &str) -> String {
    let path = format!("{}/{name}", env!("CARGO_TARGET_TMPDIR"));
    std::fs::write(&path, text).unwrap();
    path
}

fn no_screen() -> bool {
    let none = cfg!(target_os = "linux")
        && std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none();
    assert!(!none || std::env::var_os("CI").is_none(), "no screen on CI");
    if none {
        eprintln!("note: no screen here, skipping");
    }
    none
}

#[test]
fn a_replay_is_the_same_game() {
    if no_screen() {
        return;
    }
    let game = file("walk.flk", GAME);
    let recording = file("walk.rec", "");
    let (first, err, ok) = flock(&["--record", &recording, &game]);
    assert!(ok, "{err}");
    for _ in 0..2 {
        let again = flock(&["--replay", &recording, &game]);
        // The system's graphics driver can have warnings of its own.
        assert!(
            !again.1.contains("warning: ") || !again.1.contains("replay"),
            "{}",
            again.1
        );
        assert_eq!((&again.0, again.2), (&first, true));
    }
    // What the player did comes from the recording: here, Up in every input.
    let text = std::fs::read_to_string(&recording).unwrap();
    let played = text.replace("input 1 - -", "input 1 2 2");
    assert_ne!(played, text);
    let (out, err, ok) = flock(&["--replay", &file("up.rec", &played), &game]);
    assert!(ok);
    assert_ne!(out, first);
    assert!(err.contains("ended in another state"), "{err}");
    // Another program.
    let other = file("walk_2.flk", &GAME.replace("-5, 5", "-5, 6"));
    let (_, err, _) = flock(&["--replay", &recording, &other]);
    assert!(err.contains("the program has changed since"), "{err}");
}

#[test]
fn a_game_that_cant_be_recorded() {
    let game = file(
        "log.flk",
        "import std.game\nimport std.game.{Input}\n\
         fn log(n: int) { show(n) }\n\
         fn update(n: int, input: Input, dt: float) -> int {\n  log(n)\n  return n + 1\n}\n\
         let n = game.run(game.window(\"Log\", 200, 100), 0, update, (n) => [])\nshow(n)\n",
    );
    let (out, err, ok) = flock(&["--record", &file("log.rec", ""), &game]);
    assert!(!ok && out.is_empty());
    let want = "this game can't be recorded: its `update` uses `log` (which calls `show`), \
                and it reaches the outside world";
    assert!(err.contains(want) && err.contains("log.flk:5"), "{err}");
}

#[test]
fn files_that_dont_work() {
    let game = file("walk_3.flk", GAME);
    let (_, err, ok) = flock(&["--replay", &file("no.rec", "hello"), &game]);
    assert!(!ok && err.contains("isn't a recording"), "{err}");
    let (_, err, ok) = flock(&["--replay", "nowhere.rec", &game]);
    assert!(!ok && err.contains("can't read `nowhere.rec`"), "{err}");
    let (_, err, ok) = flock(&["--record"]);
    assert!(!ok && err.contains("`--record` needs a file"), "{err}");
}
