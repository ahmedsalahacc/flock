//! Sound in a build without the `sound` feature: files can't be loaded, and
//! playing does nothing.

use crate::value::Value;

pub fn load(_path: &str) -> Result<(i64, f64), String> {
    Err("this build of Flock has no sound: it was built without the `sound` feature".into())
}

pub fn play(_sounds: &Value) -> Result<(), String> {
    Ok(())
}

pub fn play_one(_sound: &Value) -> Result<(), String> {
    Ok(())
}
