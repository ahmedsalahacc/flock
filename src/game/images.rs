//! The images that the program loaded. A `game.Image` is a plain value with
//! an `id`; the pixels are here, for as long as the process runs.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::io::{BufReader, Read, Seek};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

/// Every GPU can draw this.
const MAX_SIDE: u32 = 8192;

#[derive(Debug, PartialEq)]
pub struct Image {
    pub id: i64,
    pub size: [u32; 2],
    /// Red, green and blue times alpha, and alpha. So the color of pixels
    /// that can't be seen doesn't show where they're mixed with others.
    pub pixels: Vec<u8>,
}

static IMAGES: LazyLock<Mutex<HashMap<i64, Arc<Image>>>> = LazyLock::new(Mutex::default);

fn images() -> MutexGuard<'static, HashMap<i64, Arc<Image>>> {
    IMAGES.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn get(id: i64) -> Option<Arc<Image>> {
    images().get(&id).cloned()
}

/// Reads a PNG file and keeps it: its id, width and height.
pub fn read_image(file: impl Read + Seek) -> Result<[i64; 3], String> {
    let (size, pixels) = decode(file)?;
    let id = keep(size, pixels);
    Ok([id, size[0].into(), size[1].into()])
}

/// The id is made from the pixels. So the same image isn't kept twice, and it
/// has the same id in another process and when a game is replayed.
fn keep(size: [u32; 2], pixels: Vec<u8>) -> i64 {
    let mut hash = DefaultHasher::new();
    for n in size {
        hash.write_u32(n);
    }
    hash.write(&pixels);
    // 52 bits, which JSON can hold.
    keep_as((hash.finish() >> 12) as i64, size, pixels)
}

fn keep_as(mut id: i64, size: [u32; 2], pixels: Vec<u8>) -> i64 {
    let mut images = images();
    while let Some(other) = images.get(&id) {
        if other.size == size && other.pixels == pixels {
            return id;
        }
        id += 1;
    }
    images.insert(id, Arc::new(Image { id, size, pixels }));
    id
}

fn decode(file: impl Read + Seek) -> Result<([u32; 2], Vec<u8>), String> {
    let broken = |e: png::DecodingError| match e {
        png::DecodingError::IoError(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => {
            e.to_string()
        }
        e => format!("the PNG file is broken: {e}"),
    };
    let mut file = BufReader::new(file);
    let mut start = Vec::new();
    (&mut file)
        .take(8)
        .read_to_end(&mut start)
        .map_err(|e| e.to_string())?;
    if start != b"\x89PNG\r\n\x1a\n" {
        return Err("it isn't a PNG file, the only kind that Flock can read".into());
    }
    file.rewind().map_err(|e| e.to_string())?;
    // `MAX_SIDE` is the limit that counts.
    let limits = png::Limits { bytes: 1 << 30 };
    let mut decoder = png::Decoder::new_with_limits(file, limits);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let header = decoder.read_header_info().map_err(broken)?;
    let size = [header.width, header.height];
    if size.iter().any(|n| *n > MAX_SIDE) {
        return Err(format!(
            "the image is {} x {} pixels: each side can be at most {MAX_SIDE}",
            size[0], size[1]
        ));
    }
    let mut reader = decoder.read_info().map_err(broken)?;
    let bytes = reader
        .output_buffer_size()
        .ok_or("the image is too large")?;
    let mut data = vec![0; bytes];
    let info = reader.next_frame(&mut data).map_err(broken)?;
    data.truncate(info.buffer_size());
    let pixels = match info.color_type {
        png::ColorType::Grayscale => rgba::<1>(&data, |[v]| [v, v, v, 255]),
        png::ColorType::GrayscaleAlpha => rgba::<2>(&data, |[v, a]| [v, v, v, a]),
        png::ColorType::Rgb => rgba::<3>(&data, |[r, g, b]| [r, g, b, 255]),
        png::ColorType::Rgba => rgba::<4>(&data, |pixel| pixel),
        png::ColorType::Indexed => unreachable!("expanded to colors"),
    };
    Ok((size, pixels))
}

/// Each pixel as red, green, blue and alpha, the colors times alpha.
fn rgba<const N: usize>(data: &[u8], color: impl Fn([u8; N]) -> [u8; 4]) -> Vec<u8> {
    let times = |c: u8, a: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
    let pixels = data.as_chunks::<N>().0.iter();
    pixels
        .flat_map(|p| {
            let [r, g, b, a] = color(*p);
            [times(r, a), times(g, a), times(b, a), a]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use png::{BitDepth, ColorType};
    use std::io::Cursor;

    fn file(
        size: [u32; 2],
        color: ColorType,
        depth: BitDepth,
        data: &[u8],
        change: impl FnOnce(&mut png::Encoder<&mut Vec<u8>>),
    ) -> Cursor<Vec<u8>> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, size[0], size[1]);
        e.set_color(color);
        e.set_depth(depth);
        change(&mut e);
        let mut w = e.write_header().unwrap();
        w.write_image_data(data).unwrap();
        w.finish().unwrap();
        Cursor::new(out)
    }

    #[test]
    fn every_kind_of_png_becomes_rgba() {
        use {BitDepth::*, ColorType::*};
        let same = |color, depth, data: &[u8], want: &[u8]| {
            let f = file([2, 1], color, depth, data, |e| {
                if color == Indexed {
                    e.set_palette(vec![9, 9, 9, 10, 20, 30, 200, 100, 50]);
                    e.set_trns(vec![255, 255, 51]);
                }
            });
            assert_eq!(decode(f).unwrap(), ([2, 1], want.to_vec()), "{color:?}");
        };
        let solid = [10, 20, 30, 255, 200, 100, 50, 255];
        let clear = [10, 20, 30, 255, 40, 20, 10, 51];
        let gray = [0, 0, 0, 255, 255, 255, 255, 255];
        same(Rgb, Eight, &[10, 20, 30, 200, 100, 50], &solid);
        same(Rgba, Eight, &[10, 20, 30, 255, 200, 100, 50, 51], &clear);
        same(Indexed, Eight, &[1, 2], &clear);
        same(Indexed, Two, &[0b0110_0000], &clear);
        same(Grayscale, Eight, &[0, 255], &gray);
        same(Grayscale, One, &[0b0100_0000], &gray);
        same(Grayscale, Sixteen, &[0, 0, 255, 255], &gray);
        let half = [0, 0, 0, 255, 51, 51, 51, 51];
        same(GrayscaleAlpha, Eight, &[0, 255, 255, 51], &half);
        let wide = [10, 0, 20, 0, 30, 0, 255, 255, 200, 0, 100, 0, 50, 0, 51, 0];
        same(Rgba, Sixteen, &wide, &clear);
    }

    #[test]
    fn what_cant_be_read_is_an_error() {
        let error = |f: Cursor<Vec<u8>>| decode(f).unwrap_err();
        for junk in [&b""[..], b"GIF89a", b"\xff\xd8\xff\xe0 a JPEG file"] {
            let e = error(Cursor::new(junk.to_vec()));
            assert!(e.starts_with("it isn't a PNG file"), "{e}");
        }
        let row = |n: u32| {
            let data = vec![0; n as usize];
            file([n, 1], ColorType::Grayscale, BitDepth::Eight, &data, |_| {})
        };
        assert_eq!(decode(row(8192)).unwrap().0, [8192, 1]);
        assert_eq!(
            error(row(8193)),
            "the image is 8193 x 1 pixels: each side can be at most 8192"
        );
        // Cut off at every place, and with every byte changed.
        let whole = row(20).into_inner();
        for end in 8..whole.len() - 12 {
            let e = error(Cursor::new(whole[..end].to_vec()));
            assert!(e.starts_with("the PNG file is broken"), "{e}");
        }
        for i in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[i] ^= 0x55;
            let _ = decode(Cursor::new(bytes));
        }
    }

    #[test]
    fn the_same_pixels_are_kept_once() {
        let pixels = |n| vec![n; 4];
        let a = keep([1, 1], pixels(1));
        assert_eq!(keep([1, 1], pixels(1)), a);
        assert_ne!(keep([1, 1], pixels(2)), a);
        assert!((0..1 << 52).contains(&a));
        // Two images whose ids would be the same.
        let b = keep_as(a, [1, 1], pixels(3));
        assert_ne!(b, a);
        assert_eq!(keep_as(a, [1, 1], pixels(3)), b);
        assert_eq!(get(a).unwrap().pixels, pixels(1));
        assert_eq!(get(b).unwrap().pixels, pixels(3));
        assert!(get(-1).is_none());
    }
}
