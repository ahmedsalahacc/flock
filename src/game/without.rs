//! `std.game` in a build without the `game` feature.

use crate::value::Value;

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

pub fn read_image(_file: std::fs::File) -> Result<[i64; 3], String> {
    Err(WITHOUT.into())
}
