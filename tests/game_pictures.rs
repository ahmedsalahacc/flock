//! Pictures that `std.game` draws: each `tests/pictures/NAME.flk` writes one
//! to the file it gets as an argument, and it must look like `NAME.png`.
//! After a change that should look different, look at the new ones:
//!
//! ```text
//! FLOCK_BLESS=1 cargo test --test game_pictures
//! ```
//!
//! GPUs differ a little at soft edges, so a few pixels may too.
#![cfg(feature = "game")]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Picture {
    width: usize,
    height: usize,
    /// Red, green, blue and alpha of each pixel.
    pixels: Vec<[u8; 4]>,
}

impl Picture {
    fn at(&self, x: usize, y: usize) -> [u8; 4] {
        self.pixels[y * self.width + x]
    }
}

fn read(path: &Path) -> Picture {
    let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
    let mut reader = png::Decoder::new(file).read_info().unwrap();
    let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut bytes).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgba);
    Picture {
        width: info.width as usize,
        height: info.height as usize,
        pixels: bytes.as_chunks().0.to_vec(),
    }
}

/// No GPU: nothing can be drawn. On CI that's an error.
fn has_gpu() -> bool {
    let gpu = flock::gpu::device::gpu();
    if let Err(e) = &gpu {
        assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI: {e}");
        eprintln!("note: no usable GPU here, skipping: {e}");
    }
    gpu.is_ok()
}

fn draw(name: &str, engine: &str) -> Picture {
    let program = format!("{}/tests/pictures/{name}.flk", env!("CARGO_MANIFEST_DIR"));
    let out =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("picture_{name}_{engine}.png"));
    let _ = std::fs::remove_file(&out);
    let run = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", &program, out.to_str().unwrap()])
        .env("FLOCK_ENGINE", engine)
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).to_string();
    assert!(
        run.status.success() && run.stdout.is_empty(),
        "{name}: {}{}",
        text(&run.stdout),
        text(&run.stderr)
    );
    read(&out)
}

fn check(name: &str) -> Option<Picture> {
    if !has_gpu() {
        return None;
    }
    let wanted = PathBuf::from(format!(
        "{}/tests/pictures/{name}.png",
        env!("CARGO_MANIFEST_DIR")
    ));
    for engine in ["vm", "tree"] {
        let got = draw(name, engine);
        let file = format!("picture_{name}_{engine}.png");
        let drawn = Path::new(env!("CARGO_TARGET_TMPDIR")).join(file);
        if std::env::var_os("FLOCK_BLESS").is_some() {
            std::fs::copy(&drawn, &wanted).unwrap();
        }
        let want = read(&wanted);
        assert_eq!((got.width, got.height), (want.width, want.height));
        let far = |(a, b): (&[u8; 4], &[u8; 4])| (0..4).map(|i| a[i].abs_diff(b[i])).max();
        let differences = got.pixels.iter().zip(&want.pixels).map(far);
        let count = |most| differences.clone().filter(|d| *d > Some(most)).count();
        // Of all pixels: none very different, 1 in 100 a little.
        assert!(
            count(64) == 0 && count(8) <= got.pixels.len() / 100,
            "{} doesn't look like {}: {} pixels differ, {} of them a lot",
            drawn.display(),
            wanted.display(),
            count(8),
            count(64)
        );
    }
    Some(draw(name, "vm"))
}

#[test]
fn shapes() {
    let Some(p) = check("shapes") else { return };
    // Inside shapes, colors are exact.
    let background = [20, 24, 48, 255];
    assert_eq!(p.at(5, 5), background);
    assert_eq!(p.at(20, 15), [255, 255, 255, 255]);
    assert_eq!(p.at(9, 20), background);
    assert_eq!(p.at(10, 20), [255, 255, 255, 255]);
    assert_eq!(p.at(110, 35), [60, 179, 90, 255]);
    assert_eq!(p.at(60, 65), [50, 120, 230, 255]);
    // Half red over white, and over the background.
    let near = |got: [u8; 4], want: [u8; 4]| (0..4).all(|i| got[i].abs_diff(want[i]) <= 1);
    assert!(near(p.at(40, 30), [255, 127, 127, 255]));
    assert!(near(p.at(60, 45), [138, 12, 24, 255]));
    // Where the arrow points inwards.
    assert_eq!(p.at(153, 40), background);
    assert_eq!(p.at(170, 40), [247, 140, 40, 255]);
}

#[test]
fn see_through() {
    let Some(p) = check("see_through") else {
        return;
    };
    assert_eq!((p.width, p.height), (71, 40));
    assert_eq!(p.at(0, 0), [0, 0, 0, 0]);
    assert_eq!(p.at(20, 20), [0, 120, 255, 255]);
    let [r, g, b, a] = p.at(50, 20);
    assert!(r == 0 && g.abs_diff(120) <= 2 && b >= 253 && a == 100);
}

#[test]
fn big_text() {
    check("big_text");
}
