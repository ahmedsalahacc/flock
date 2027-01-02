//! `std.game`: drawing in 2D, and sound (`sound`, with `decode` for files).
//!
//! A frame is a list of shapes, which are ordinary Flock values. `scene`
//! reads them, `paint` turns them into triangles (with `glyphs` for the
//! text), and `render` draws those on the GPU, the one that `pod[gpu]` uses.
//! `window` shows them, and reads the keys and the mouse.
//! `dots` draws many dots at once, and particles, which the GPU moves.
//! `images` keeps the pixels of the images that the program loaded.

#[cfg(feature = "sound")]
mod decode;
mod dots;
mod glyphs;
mod images;
mod paint;
pub mod record;
pub(crate) mod render;
mod scene;
#[cfg(feature = "sound")]
pub mod sound;
#[cfg(not(feature = "sound"))]
#[path = "silent.rs"]
pub mod sound;
pub mod window;

pub use glyphs::text_size;
pub use images::read_image;
pub use scene::Scene;

use crate::interp::pool::blocking;

/// The scene as a PNG file's contents.
pub fn picture(scene: &Scene) -> Result<Vec<u8>, String> {
    let mut pixels = render::picture(scene)?;
    blocking(|| {
        // The GPU gives colors times their alpha, and PNG wants them without.
        if scene.background[3] < 255 {
            for [r, g, b, a] in pixels.as_chunks_mut::<4>().0 {
                for part in [r, g, b] {
                    *part = match *a {
                        0 => 0,
                        a => (u32::from(*part) * 255 / u32::from(a)).min(255) as u8,
                    };
                }
            }
        }
        png(scene.width, scene.height, &pixels)
    })
}

fn png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let written = encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(pixels));
    written.map_err(|e| format!("can't make the picture: {e}"))?;
    Ok(out)
}
