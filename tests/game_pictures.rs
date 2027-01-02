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

    /// Are these two parts of the picture, both `size`, the same? Places are
    /// rounded in another way in each, so a little less or more is fine.
    fn same(&self, a: [usize; 2], b: [usize; 2], size: [usize; 2]) {
        for (x, y) in (0..size[1]).flat_map(|y| (0..size[0]).map(move |x| (x, y))) {
            let (p, q) = (self.at(a[0] + x, a[1] + y), self.at(b[0] + x, b[1] + y));
            assert!(
                near(p, q, 3),
                "{p:?} and {q:?} at {a:?} and {b:?} + {x}, {y}"
            );
        }
    }
}

fn near(a: [u8; 4], b: [u8; 4], most: u8) -> bool {
    (0..4).all(|i| a[i].abs_diff(b[i]) <= most)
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
    draw_with(name, &[("FLOCK_ENGINE", engine)])
}

fn draw_with(name: &str, env: &[(&str, &str)]) -> Picture {
    let engine = env[0].1;
    let program = format!("{}/tests/pictures/{name}.flk", env!("CARGO_MANIFEST_DIR"));
    let out =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("picture_{name}_{engine}.png"));
    let _ = std::fs::remove_file(&out);
    let run = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", &program, out.to_str().unwrap()])
        .envs(env.iter().copied())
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
    assert!(near(p.at(40, 30), [255, 127, 127, 255], 1));
    assert!(near(p.at(60, 45), [138, 12, 24, 255], 1));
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

const BACKGROUND: [u8; 4] = [20, 24, 48, 255];
const WHITE: [u8; 4] = [255; 4];
const RED: [u8; 4] = [230, 57, 70, 255];
const BLUE: [u8; 4] = [50, 120, 230, 255];
const GREEN: [u8; 4] = [60, 179, 90, 255];

#[test]
fn sprites() {
    let Some(p) = check("sprites") else { return };
    // The whole file, pixel by pixel.
    let sheet = read(Path::new("examples/phase9/assets/sprites.png"));
    for (x, y) in (0..32).flat_map(|y| (0..64).map(move |x| (x, y))) {
        let (got, want) = (p.at(8 + x, 8 + y), sheet.at(x, y));
        match want[3] {
            255 => assert_eq!(got, want, "{x}, {y}"),
            0 => assert_eq!(got, BACKGROUND, "{x}, {y}"),
            // Half see-through.
            _ => assert!(near(got, [60, 122, 152, 255], 2), "{got:?}"),
        }
    }
    // Sharp: each pixel is 3 x 3 of the same color.
    for (x, y) in (0..48).flat_map(|y| (0..48).map(move |x| (x, y))) {
        let want = match sheet.at(x / 3, y / 3) {
            [_, _, _, 0] => BACKGROUND,
            color => color,
        };
        assert_eq!(p.at(136 + x, 8 + y), want, "{x}, {y}");
    }
    // Left and right change places.
    for (x, y) in (0..16).flat_map(|y| (0..48).map(move |x| (x, y))) {
        let want = match sheet.at(47 - x, y) {
            [_, _, _, 0] => BACKGROUND,
            color => color,
        };
        assert_eq!(p.at(140 + x, 92 + y), want, "{x}, {y}");
    }
    // Smooth: nothing of the alien next to it, or of the bricks below. The
    // blue window of the ship has soft edges, but not in the middle.
    assert_eq!(p.at(103, 20), BLUE);
    assert!((8..56).all(|y| !near(p.at(127, y), [145, 80, 210, 255], 60)));
    // Turned by a quarter: its nose, which was up, is at the right.
    assert_eq!(p.at(24, 74), BLUE);
    assert_eq!(p.at(13, 73), [247, 140, 40, 255]);
    // Half see-through over white, a solid one over it, and a circle on top.
    assert!(near(p.at(104, 70), [177, 237, 255, 255], 2));
    assert_eq!(p.at(115, 72), BLUE);
    assert_eq!(p.at(117, 74), RED);
    // Much smaller: about the color of the bricks, and not one of its pixels.
    let small = p.at(179, 74);
    assert!(small[0] > 150 && small[0] < 210 && small[1] > 30 && small[1] < 75);
    // No line between tiles.
    assert!((3..40).all(|x| p.at(x, 110) == BLUE));
    assert!((53..92).all(|x| p.at(x, 110) == BLUE));
    assert_eq!(p.at(190, 110), BACKGROUND);
}

#[test]
fn dots() {
    let Some(p) = check("dots") else { return };
    p.same([0, 0], [60, 0], [60, 53]);
    p.same([15, 54], [45, 54], [30, 20]);
    assert!(near(p.at(10, 10), [204, 169, 57, 255], 1));
    assert_eq!(p.at(10, 110), BLUE);
    assert_eq!(p.at(20, 110), WHITE);
    assert_eq!(p.at(60, 110), GREEN);
    // The ones without a place.
    assert!((0..120).all(|x| (50..70).contains(&x) || x < 40 || p.at(x, 110) == BACKGROUND));
    // When arrays store `Value`s.
    let boxed = draw_with("dots", &[("FLOCK_ARRAYS", "boxed")]);
    assert!(boxed.pixels == p.pixels);
}

#[test]
fn particles() {
    let Some(p) = check("particles") else { return };
    assert_eq!(p.at(10, 10), WHITE);
    // Halfway to the right, and to red.
    assert!(near(p.at(40, 30), [243, 156, 163, 255], 1));
    assert!((0..80).all(|x| p.at(x, 50) == BACKGROUND));
    // Which color it has at the start depends on the seed, but it's the same
    // a year later.
    p.same([86, 0], [86, 20], [74, 20]);
    assert!((86..160).any(|x| p.at(x, 10) != BACKGROUND));
    assert!((110..160).all(|x| p.at(x, 50) == BACKGROUND));
}

#[test]
fn camera() {
    let Some(p) = check("camera") else { return };
    // Inside another one, and far away.
    p.same([101, 10], [191, 10], [78, 79]);
    p.same([101, 10], [11, 10], [78, 79]);
    assert_eq!(p.at(140, 50), [247, 140, 40, 255]);
    assert_eq!(p.at(102, 50), [128, 128, 128, 255]);
    assert_eq!(p.at(178, 88), GREEN);
    // 10 + 40 * 0.5 to the right of the middle, twice as large.
    assert_eq!(p.at(160, 74), [240, 110, 170, 255]);
    assert_eq!(p.at(3, 3), RED);
}

// The speed gate for drawing, like tests/perf.rs: the limit is loose, and
// there to catch something that turns quadratic.
#[test]
fn many_shapes_are_drawn_fast() {
    if !has_gpu() {
        return;
    }
    let source = std::fs::read_to_string("tests/pictures/speed.flk").unwrap();
    let limit = source.lines().next().unwrap();
    let limit = limit.strip_prefix("// limit: ").unwrap();
    let limit: u64 = limit.strip_suffix('s').unwrap().parse().unwrap();
    let start = std::time::Instant::now();
    draw("speed", "vm");
    let took = start.elapsed();
    eprintln!("50,000 shapes and 100,000 dots, 3 times: {took:.2?}");
    assert!(
        took.as_secs() < limit,
        "took {took:?}, the limit is {limit} s"
    );
}
