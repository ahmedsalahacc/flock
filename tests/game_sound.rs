//! Programs that play sounds, with and without an audio device. How sounds
//! are made and read is tested in `src/game/sound.rs`.
#![cfg(feature = "sound")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Writes `program` (and ALSA's configuration) to a folder of its own, and
/// runs it: its stdout, its stderr and how long it took.
fn run(name: &str, program: &str, alsa: &str) -> (String, String, Duration) {
    let dir = folder(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.flk"), program).unwrap();
    std::fs::write(dir.join("asound.conf"), alsa).unwrap();
    let start = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_flock"))
        .arg("run")
        .arg(dir.join("main.flk"))
        .env("ALSA_CONFIG_PATH", dir.join("asound.conf"))
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).to_string();
    assert!(out.status.success(), "{}", text(&out.stderr));
    (text(&out.stdout), text(&out.stderr), start.elapsed())
}

fn folder(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sound_{name}"))
}

/// On Linux there is no device here, also on a computer with speakers:
/// ALSA's configuration is empty. Elsewhere it depends on the computer.
#[test]
fn a_program_without_a_device() {
    let program = "import std.game
for i in 0..200 { game.play_sound(game.tone(440.0, 60.0)) }
let pods = map(0..4, (i) => pod[thread] game.play_sound(game.tone(440.0, 60.0)))
for p in pods { await p }
show(\"done\")
";
    let (out, err, time) = run("no_device", program, "");
    assert_eq!(out.trim_end(), "done");
    // Sounds of a minute don't keep it running.
    assert!(time < Duration::from_secs(20), "it took {time:?}");
    let warnings = err.lines().count();
    assert!(warnings <= 1, "{err}");
    if cfg!(target_os = "linux") {
        assert!(
            warnings == 1 && err.starts_with("warning: no sound: "),
            "{err}"
        );
    }
}

/// A device that writes what it plays to a file.
#[cfg(target_os = "linux")]
#[test]
fn two_sounds_over_each_other() {
    let played = folder("to_file").join("played.raw");
    let _ = std::fs::remove_file(&played);
    let alsa = format!(
        "pcm.nothing {{ type null }}
pcm.!default {{ type file  slave.pcm nothing  format raw  file {played:?} }}
"
    );
    let program = format!(
        "import std.game
import std.time
match game.load_sound({:?}) {{
  Ok(s) => {{
    game.play_sound(s)
    game.play_sound(game.tone(1000.0, 0.1))
  }}
  Err(e) => show(e)
}}
time.sleep(0.2)
",
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/sounds/tone.mp3")
    );
    let (out, err, _) = run("to_file", &program, &alsa);
    assert_eq!((out.as_str(), err.as_str()), ("", ""));
    let bytes = std::fs::read(&played).unwrap();
    std::fs::remove_file(&played).unwrap();
    // 32-bit floats. Each sound alone reaches 0.5.
    let samples = bytes.as_chunks::<4>().0.iter();
    let peak = samples.fold(0.0, |most: f32, b| most.max(f32::from_le_bytes(*b).abs()));
    assert!((0.8..=1.1).contains(&peak), "{peak}");
}
