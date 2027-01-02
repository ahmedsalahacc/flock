//! `std.game` in a build without the `game` feature.

use crate::value::Value;

#[path = "silent.rs"]
pub mod sound;

const WITHOUT: &str =
    "this build of Flock has no std.game: it was built without the `game` feature";

pub enum Scene {}

impl Scene {
    pub fn read(_window: &Value, _shapes: &Value) -> Result<Scene, String> {
        Err(WITHOUT.into())
    }
}

pub fn picture(scene: &Scene) -> Result<Vec<u8>, String> {
    match *scene {}
}

pub fn text_size(_text: &str, _size: f64) -> Result<[f64; 2], String> {
    Err(WITHOUT.into())
}

pub mod record {
    use super::{window::Input, WITHOUT};

    pub fn is_recording() -> bool {
        false
    }

    pub fn start(_path: &str, _source: &str) -> Result<(), String> {
        Err(WITHOUT.into())
    }

    pub fn replay(_path: &str, _source: &str) -> Result<(), String> {
        Err(WITHOUT.into())
    }

    pub fn opened() -> Option<String> {
        None
    }

    pub fn finish() -> Option<String> {
        None
    }

    pub fn seed(new: i64) -> i64 {
        new
    }

    pub fn input(now: Input) -> Input {
        now
    }

    pub fn end(_state: impl FnOnce() -> String) -> Option<String> {
        None
    }
}

pub mod window {
    use std::process::ExitCode;

    use super::{Scene, WITHOUT};

    pub struct Keys {
        pub held: Vec<i64>,
        pub pressed: Vec<i64>,
        pub released: Vec<i64>,
    }

    pub struct Input {
        pub updates: u32,
        pub keys: Keys,
        pub mouse: [f64; 2],
        pub scroll: f64,
    }

    pub fn open(scene: Scene, _title: &str) -> Result<(), String> {
        match scene {}
    }

    pub fn show(scene: Scene) -> Result<(), String> {
        match scene {}
    }

    pub fn next_input() -> Input {
        unreachable!("{WITHOUT}")
    }

    pub fn close() {}

    /// Runs the program on a thread with this much stack.
    pub fn run_program(stack: usize, program: fn() -> ExitCode) -> ExitCode {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn(program)
            .expect("start interpreter thread")
            .join()
            .unwrap_or(ExitCode::FAILURE)
    }
}

pub fn read_image(_file: std::fs::File) -> Result<[i64; 3], String> {
    Err(WITHOUT.into())
}
