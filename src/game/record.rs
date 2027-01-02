//! `flock run --record FILE` writes down what the player does, and
//! `--replay FILE` plays it again. `update` gives the same result for the same
//! input, so that is enough to get the same game.
//!
//! A recording is text, a line for each thing:
//!
//! ```text
//! flock recording 1
//! program 9e3f...         a hash of its source, with its modules
//! seed 52...              what `random.random_seed()` gave
//! input 1 2,15 2 - 103.5 20.0 0.0
//!                         updates, keys held, pressed and released (by
//!                         number), the mouse and the wheel
//! end 12ab...             the game ended, and a hash of its last state
//! ```

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use super::window::{Input, Keys};

const FIRST: &str = "flock recording 1";

enum Mode {
    Off,
    Record {
        to: File,
        path: String,
        source: String,
        /// The lines before the first game opens. Until then the file keeps
        /// what it has: the program can still have a mistake.
        before: Option<String>,
    },
    Replay(Replay),
}

struct Replay {
    path: String,
    source: String,
    /// The recording's `program` line, until the first game opens.
    program: Option<String>,
    lines: VecDeque<String>,
    /// The player closed this game's window.
    closed: bool,
    /// This game already went another way than the recorded one.
    differs: bool,
}

static MODE: Mutex<Mode> = Mutex::new(Mode::Off);
/// The checker asks this: such a game's `update` has to be pure.
static RECORDING: AtomicBool = AtomicBool::new(false);

pub fn is_recording() -> bool {
    RECORDING.load(Ordering::Relaxed)
}

fn mode() -> std::sync::MutexGuard<'static, Mode> {
    MODE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `program` line: the main file and the project's modules. They are all
/// loaded when a game opens.
fn program(source: &str) -> String {
    let mut all = source.to_string();
    for file in crate::modules::project_sources() {
        all.push('\0');
        all.push_str(&file);
    }
    format!("program {}", hash(&all))
}

/// The same on every machine and with every version.
fn hash(text: &str) -> String {
    let fnv = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{fnv:016x}")
}

/// Records the games that `source` runs to the file `path`.
pub fn start(path: &str, source: &str) -> Result<(), String> {
    let mut file = File::options();
    let file = file.write(true).create(true).truncate(false).open(path);
    RECORDING.store(true, Ordering::Relaxed);
    *mode() = Mode::Record {
        to: file.map_err(|e| format!("can't write `{path}`: {e}"))?,
        path: path.to_string(),
        source: source.to_string(),
        before: Some(String::new()),
    };
    Ok(())
}

/// Plays the recording in the file `path`.
pub fn replay(path: &str, source: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("can't read `{path}`: {e}"))?;
    let replay = Replay::new(path, source, &text);
    *mode() = Mode::Replay(
        replay.ok_or_else(|| format!("`{path}` isn't a recording of `flock run --record`"))?,
    );
    Ok(())
}

/// A game's window is open. Gives a warning if the recording is of another
/// program.
pub fn opened() -> Option<String> {
    let mut mode = mode();
    match &mut *mode {
        Mode::Off => None,
        Mode::Record {
            to, source, before, ..
        } => {
            let first = format!("{FIRST}\n{}\n{}", program(source), before.take()?);
            // Something like a pipe can't be emptied.
            let emptied = match to.metadata() {
                Ok(m) if m.is_file() => to.set_len(0),
                _ => Ok(()),
            };
            match emptied {
                Ok(()) => mode.write(&first),
                Err(e) => mode.stop(&e),
            }
            None
        }
        Mode::Replay(r) => {
            (r.closed, r.differs) = (false, false);
            let changed = r.program.take()? != program(&r.source);
            changed.then(|| {
                let path = &r.path;
                format!("the program has changed since `{path}` was recorded, so the game can be different")
            })
        }
    }
}

/// The program is done. Gives a warning if it ran no game to record.
pub fn finish() -> Option<String> {
    match &*mode() {
        Mode::Record {
            path,
            before: Some(_),
            ..
        } => Some(format!(
            "nothing was recorded to `{path}`: the program ran no game"
        )),
        _ => None,
    }
}

impl Mode {
    /// Adds text to the recording. It's in the file at once, so a game that
    /// ends with an error can be played again.
    fn write(&mut self, text: &str) {
        if let Mode::Record { to, before, .. } = self {
            match before {
                Some(before) => before.push_str(text),
                None => {
                    if let Err(e) = to.write_all(text.as_bytes()) {
                        self.stop(&e);
                    }
                }
            }
        }
    }

    fn stop(&mut self, e: &std::io::Error) {
        if let Mode::Record { path, .. } = self {
            eprintln!("warning: the recording stops here: can't write `{path}`: {e}");
        }
        *self = Mode::Off;
    }
}

impl Replay {
    fn new(path: &str, source: &str, text: &str) -> Option<Replay> {
        let mut lines: VecDeque<String> = text.lines().map(String::from).collect();
        (lines.pop_front()? == FIRST).then(|| Replay {
            path: path.to_string(),
            source: source.to_string(),
            program: Some(lines.pop_front().unwrap_or_default()),
            lines,
            closed: false,
            differs: false,
        })
    }

    /// The next line, if it starts with `word`: the rest of it.
    fn next(&mut self, word: &str) -> Option<String> {
        let rest = self.lines.front()?.strip_prefix(word)?.trim().to_string();
        self.lines.pop_front();
        Some(rest)
    }

    fn input(&mut self, now: Input) -> Input {
        if now.updates == 0 {
            self.closed = true;
            return now;
        }
        let line = self.next("input");
        line.as_deref().and_then(read).unwrap_or_else(|| {
            // The recorded game ended here, or the line makes no sense. If
            // there's nothing more, it ended with an error or was killed.
            self.differs |= line.is_some() || !self.lines.is_empty();
            Input { updates: 0, ..now }
        })
    }

    /// Did this game end like the recorded one? If the player closed it, there
    /// is nothing to compare.
    fn end(&mut self, state: impl FnOnce() -> String) -> bool {
        // What is left of this game mustn't go to the next one.
        while self.lines.front().is_some_and(|l| !l.starts_with("end")) {
            self.lines.pop_front();
            self.differs = true;
        }
        let recorded = self.next("end");
        self.closed || !self.differs && recorded.is_none_or(|r| r == hash(&state()))
    }
}

/// `random.random_seed()` in the main program: the recorded one in a replay.
pub fn seed(new: i64) -> i64 {
    let mut mode = mode();
    if let Mode::Replay(r) = &mut *mode {
        return r.next("seed").and_then(|s| s.parse().ok()).unwrap_or(new);
    }
    mode.write(&format!("seed {new}\n"));
    new
}

/// What the player did: in a replay, what was recorded, and not what happens
/// now. The recording's end closes the window.
pub fn input(now: Input) -> Input {
    let mut mode = mode();
    if let Mode::Replay(r) = &mut *mode {
        return r.input(now);
    }
    mode.write(&(line(&now) + "\n"));
    now
}

/// A game ended, and `state` is its last state as text. In a replay: a
/// warning if that isn't how the recorded one ended.
pub fn end(state: impl FnOnce() -> String) -> Option<String> {
    let mut mode = mode();
    match &mut *mode {
        Mode::Off => None,
        Mode::Record { .. } => {
            mode.write(&format!("end {}\n", hash(&state())));
            None
        }
        Mode::Replay(r) => (!r.end(state)).then(|| {
            "this replay ended differently than the recorded game: the program reads \
             something else that changes, like a file or the time"
                .to_string()
        }),
    }
}

fn line(input: &Input) -> String {
    let list = |keys: &[i64]| match keys {
        [] => "-".to_string(),
        keys => keys
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(","),
    };
    let Keys {
        held,
        pressed,
        released,
    } = &input.keys;
    format!(
        "input {} {} {} {} {:?} {:?} {:?}",
        input.updates,
        list(held),
        list(pressed),
        list(released),
        input.mouse[0],
        input.mouse[1],
        input.scroll
    )
}

/// The rest of an `input` line.
fn read(line: &str) -> Option<Input> {
    let list = |s: &str| match s {
        "-" => Some(Vec::new()),
        s => s.split(',').map(key).collect(),
    };
    let words: Vec<&str> = line.split(' ').collect();
    let [updates, held, pressed, released, x, y, scroll] = words[..] else {
        return None;
    };
    Some(Input {
        updates: updates.parse().ok()?,
        keys: Keys {
            held: list(held)?,
            pressed: list(pressed)?,
            released: list(released)?,
        },
        mouse: [x.parse().ok()?, y.parse().ok()?],
        scroll: scroll.parse().ok()?,
    })
}

/// A key that there is: a changed file mustn't crash the program.
fn key(n: &str) -> Option<i64> {
    let n = n.parse().ok()?;
    (0..super::window::KEY_COUNT).contains(&n).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_are_read_as_they_were_written() {
        for input in [
            Input {
                updates: 1,
                keys: Keys::default(),
                mouse: [0.0, -0.5],
                scroll: 0.0,
            },
            Input {
                updates: 5,
                keys: Keys {
                    held: vec![2, 50],
                    pressed: vec![50],
                    released: vec![0, 1, 3],
                },
                mouse: [1.0 / 3.0, 1e-9],
                scroll: -2.25,
            },
        ] {
            let text = line(&input);
            let back = read(text.strip_prefix("input ").unwrap()).unwrap();
            assert_eq!(line(&back), text);
            assert_eq!(back.mouse, input.mouse);
        }
        for bad in [
            "",
            "1",
            "1 - - - 0 0",
            "x - - - 0 0 0",
            "1 99 - - 0 0 0",
            "1 -1 - - 0 0 0",
        ] {
            assert!(read(bad).is_none(), "{bad}");
        }
    }

    /// Two games: the player holds Up in the first, for 3 updates, and
    /// nothing in the second, for 1.
    fn two_games() -> Replay {
        let up = "input 1 2 - - 0.0 0.0 0.0\n".repeat(3);
        let (one, two) = (hash("one"), hash("two"));
        let text = format!(
            "{FIRST}\nprogram 0\n{up}end {one}\nseed 7\ninput 1 - - - 0.0 0.0 0.0\nend {two}\n"
        );
        Replay::new("two.rec", "", &text).unwrap()
    }

    fn now(updates: u32) -> Input {
        Input {
            updates,
            keys: Keys::default(),
            mouse: [0.0; 2],
            scroll: 0.0,
        }
    }

    /// The second game, as it was recorded.
    fn second(r: &mut Replay) {
        (r.closed, r.differs) = (false, false);
        assert_eq!(r.next("seed").unwrap(), "7");
        let input = r.input(now(1));
        assert_eq!((input.updates, input.keys.held), (1, vec![]));
        assert!(r.end(|| "two".into()));
    }

    #[test]
    fn a_game_that_ends_early_leaves_nothing_for_the_next() {
        // As it was recorded.
        let mut r = two_games();
        (0..3).for_each(|_| assert_eq!(r.input(now(1)).keys.held, [2]));
        assert!(r.end(|| "one".into()));
        second(&mut r);
        // By itself, after 1 of 3 updates.
        let mut r = two_games();
        r.input(now(1));
        assert!(!r.end(|| "one".into()));
        second(&mut r);
        // The player closes it: no warning.
        let mut r = two_games();
        r.input(now(1));
        assert_eq!(r.input(now(0)).updates, 0);
        assert!(r.end(|| "another".into()));
        second(&mut r);
    }

    #[test]
    fn a_game_that_goes_on_longer_is_different() {
        let mut r = two_games();
        (0..3).for_each(|_| assert_eq!(r.input(now(1)).updates, 1));
        assert_eq!(r.input(now(1)).updates, 0);
        assert!(!r.end(|| "one".into()));
        second(&mut r);
    }
}
