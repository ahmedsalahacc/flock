//! Shapes to triangles.

use std::ops::Range;
use std::sync::Arc;

use super::dots::{Particles, Points};
use super::glyphs::{layout, Atlas, Full};
use super::images::Image;
use super::scene::{Color, Point, Scene, Shape, Sprite};

/// Three of these are a triangle. `mode` says what the shader does with `uv`:
/// - 0: nothing, the triangle is filled;
/// - -1: `uv` is a place in the texture with the characters;
/// - -2 and -3: `uv` is a place in the image, in its pixels, inside `part`.
///   -2 mixes the pixels around it, -3 takes the one it's in;
/// - above 0: a circle with this radius, `uv` is the distance to its center.
///   Both are in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vertex {
    /// In the GPU's units: -1 to 1, with y upwards.
    pub at: Point,
    pub uv: Point,
    pub mode: f32,
    pub color: Color,
    /// Left, top, right and bottom of the part of the image to show.
    pub part: [u16; 4],
}

impl Vertex {
    pub const BYTES: usize = 32;

    pub fn bytes(&self) -> [u8; Vertex::BYTES] {
        let mut out = [0; Vertex::BYTES];
        let numbers = [self.at[0], self.at[1], self.uv[0], self.uv[1], self.mode];
        for (to, n) in out.as_chunks_mut::<4>().0.iter_mut().zip(numbers) {
            *to = n.to_le_bytes();
        }
        out[20..24].copy_from_slice(&self.color);
        for (to, n) in out[24..].as_chunks_mut::<2>().0.iter_mut().zip(self.part) {
            *to = n.to_le_bytes();
        }
        out
    }
}

const FILLED: f32 = 0.0;
const CHARACTER: f32 = -1.0;
const SMOOTH: f32 = -2.0;
const SHARP: f32 = -3.0;

/// Where the scene goes in the picture: both in pixels.
#[derive(Clone, Copy)]
pub struct View {
    /// How many pixels are one unit of the game.
    pub scale: f32,
    pub offset: Point,
    pub picture: [u32; 2],
}

impl View {
    /// As large as fits in the window without changing its shape, in the
    /// middle. The rest of the window stays black.
    pub fn fit(game: [u32; 2], window: [u32; 2]) -> View {
        let [gw, gh] = game.map(|n| n.max(1) as f32);
        let [w, h] = window.map(|n| n.max(1) as f32);
        let scale = (w / gw).min(h / gh);
        View {
            scale,
            offset: [
                ((w - gw * scale) / 2.0).round(),
                ((h - gh * scale) / 2.0).round(),
            ],
            picture: window,
        }
    }

    /// The part of the window the game is in: left, top, width and height.
    pub fn area(&self, game: [u32; 2]) -> [u32; 4] {
        let [x, y] = self.offset.map(|n| n.max(0.0) as u32);
        let size = |i: usize, start: u32| {
            let size = (game[i] as f32 * self.scale).round() as u32;
            size.min(self.picture[i].saturating_sub(start))
        };
        [x, y, size(0, x), size(1, y)]
    }

    /// From the window's pixels to the game's units.
    pub fn back(&self, at: [f64; 2]) -> [f64; 2] {
        [0, 1].map(|i| (at[i] - f64::from(self.offset[i])) / f64::from(self.scale))
    }
}

/// What the GPU draws with one call. The fewer, the faster.
pub enum Batch<'a> {
    /// Corners of triangles. They use one image at most; they can all use the
    /// characters too.
    Triangles {
        corners: Range<u32>,
        image: Option<Arc<Image>>,
    },
    Points(&'a Points),
    Particles(&'a Particles),
}

/// A scene, ready for the GPU.
#[derive(Default)]
pub struct Frame<'a> {
    pub corners: Vec<Vertex>,
    /// In the order to draw them.
    pub batches: Vec<Batch<'a>>,
}

struct Painter<'a, 's> {
    view: View,
    atlas: &'a mut Atlas,
    out: Frame<'s>,
}

/// The scene's triangles and dots. With `background`, that comes first. Characters that aren't in `atlas` yet are
/// added to it.
pub fn paint<'a>(
    scene: &'a Scene,
    view: View,
    background: bool,
    atlas: &mut Atlas,
) -> Result<Frame<'a>, String> {
    loop {
        let could_grow = atlas.can_grow();
        if let Ok(frame) = try_paint(scene, view, background, atlas) {
            return Ok(frame);
        }
        atlas.grow();
        if !could_grow {
            // One more try: it can be full of characters from other frames.
            return try_paint(scene, view, background, atlas)
                .map_err(|Full| "too much text in too many sizes in one picture".into());
        }
    }
}

fn try_paint<'a>(
    scene: &'a Scene,
    view: View,
    background: bool,
    atlas: &mut Atlas,
) -> Result<Frame<'a>, Full> {
    let mut p = Painter {
        view,
        atlas,
        out: Frame::default(),
    };
    if background {
        let [w, h] = [scene.width as f32, scene.height as f32];
        let corners = [[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]];
        p.filled(corners, scene.background);
        p.out.add(0..p.out.corners.len() as u32, None);
    }
    for shape in &scene.shapes {
        let start = p.out.corners.len() as u32;
        let image = p.shape(shape)?;
        let end = p.out.corners.len() as u32;
        if start < end {
            p.out.add(start..end, image);
        }
    }
    Ok(p.out)
}

impl Frame<'_> {
    /// Triangles join the last ones, unless they need another image.
    fn add(&mut self, new: Range<u32>, new_image: Option<&Arc<Image>>) {
        if let Some(Batch::Triangles { corners, image }) = self.batches.last_mut() {
            let same = match (&image, new_image) {
                (Some(a), Some(b)) => a.id == b.id,
                _ => true,
            };
            if same {
                corners.end = new.end;
                if image.is_none() {
                    *image = new_image.cloned();
                }
                return;
            }
        }
        self.batches.push(Batch::Triangles {
            corners: new,
            image: new_image.cloned(),
        });
    }
}

impl<'s> Painter<'_, 's> {
    /// Adds the shape's triangles and gives the image they use, or adds a batch
    /// if it's many dots.
    fn shape(&mut self, shape: &'s Shape) -> Result<Option<&'s Arc<Image>>, Full> {
        match shape {
            Shape::Rect(at, size, color) => {
                let end = [at[0] + size[0], at[1] + size[1]];
                self.filled([*at, [end[0], at[1]], end, [at[0], end[1]]], *color);
            }
            Shape::Circle(center, radius, color) => self.circle(*center, *radius, *color),
            Shape::Line(from, to, width, color) => self.line(*from, *to, *width, *color),
            Shape::Polygon(corners, color) => {
                for triangle in cut(corners) {
                    for at in triangle {
                        let at = self.pixel(at);
                        self.vertex(at, [0.0; 2], FILLED, *color);
                    }
                }
            }
            Shape::Text(text, at, size, color) => self.text(text, *at, *size, *color)?,
            Shape::Sprite(s) => {
                self.sprite(s);
                return Ok(Some(&s.image));
            }
            Shape::Points(p) => self.out.batches.push(Batch::Points(p)),
            Shape::Particles(p) => self.out.batches.push(Batch::Particles(p)),
        }
        Ok(None)
    }

    /// A point of the game, in the picture's pixels.
    fn pixel(&self, p: Point) -> Point {
        let View { scale, offset, .. } = self.view;
        [p[0] * scale + offset[0], p[1] * scale + offset[1]]
    }

    fn vertex(&mut self, at: Point, uv: Point, mode: f32, color: Color) {
        let [w, h] = self.view.picture.map(|n| n as f32);
        self.out.corners.push(Vertex {
            at: [at[0] / w * 2.0 - 1.0, 1.0 - at[1] / h * 2.0],
            uv,
            mode,
            color,
            part: [0; 4],
        });
    }

    /// Four corners in pixels, in order, each with its `uv`.
    fn quad(&mut self, corners: [(Point, Point); 4], mode: f32, color: Color) {
        for i in [0, 1, 2, 0, 2, 3] {
            let (at, uv) = corners[i];
            self.vertex(at, uv, mode, color);
        }
    }

    fn filled(&mut self, corners: [Point; 4], color: Color) {
        let corners = corners.map(|p| (self.pixel(p), [0.0; 2]));
        self.quad(corners, FILLED, color);
    }

    fn circle(&mut self, center: Point, radius: f32, color: Color) {
        let r = radius * self.view.scale;
        if r <= 0.0 {
            return;
        }
        let [x, y] = self.pixel(center);
        let d = r + 1.0; // room for the soft edge
        let corner = |dx: f32, dy: f32| ([x + dx, y + dy], [dx, dy]);
        let corners = [corner(-d, -d), corner(d, -d), corner(d, d), corner(-d, d)];
        self.quad(corners, r, color);
    }

    fn line(&mut self, from: Point, to: Point, width: f32, color: Color) {
        let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
        let length = dx.hypot(dy);
        if length == 0.0 || width <= 0.0 {
            return;
        }
        // Half the width, sideways.
        let (sx, sy) = (-dy / length * width / 2.0, dx / length * width / 2.0);
        self.filled(
            [
                [from[0] + sx, from[1] + sy],
                [to[0] + sx, to[1] + sy],
                [to[0] - sx, to[1] - sy],
                [from[0] - sx, from[1] - sy],
            ],
            color,
        );
    }

    fn sprite(&mut self, s: &Sprite) {
        let scale = s.scale * self.view.scale;
        let [left, top, right, bottom] = s.part.map(f32::from);
        let (w, h) = ((right - left) * scale / 2.0, (bottom - top) * scale / 2.0);
        if w == 0.0 || h == 0.0 {
            return;
        }
        let [x, y] = self.pixel(s.center);
        let turned = s.angle != 0.0;
        let mut corners = [[-w, -h], [w, -h], [w, h], [-w, h]].map(|[dx, dy]| {
            if !turned {
                return [x + dx, y + dy];
            }
            let (sin, cos) = s.angle.sin_cos();
            let (sin, cos) = (sin as f32, cos as f32);
            [x + dx * cos - dy * sin, y + dx * sin + dy * cos]
        });
        // Sharp pixels are all equally large only if the edges are on whole
        // pixels. Both edges are moved, so tiles next to each other still are.
        if !s.smooth && !turned {
            corners = corners.map(|p| p.map(f32::round));
        }
        // Nothing to mix: one pixel of the image is one of the picture.
        let exact = scale == 1.0 && !turned && corners[0].iter().all(|n| n.fract() == 0.0);
        let mode = if s.smooth && !exact { SMOOTH } else { SHARP };
        let (from, to) = if s.mirrored {
            (right, left)
        } else {
            (left, right)
        };
        let uv = [[from, top], [to, top], [to, bottom], [from, bottom]];
        let start = self.out.corners.len();
        self.quad([0, 1, 2, 3].map(|i| (corners[i], uv[i])), mode, [255; 4]);
        for v in &mut self.out.corners[start..] {
            v.part = s.part;
        }
    }

    fn text(&mut self, text: &str, at: Point, size: f32, color: Color) -> Result<(), Full> {
        let px = size * self.view.scale;
        if px <= 0.0 {
            return Ok(());
        }
        let start = self.pixel(at);
        let mut characters = Vec::new();
        layout(text, px, |id, at| characters.push((id, at)));
        for (id, baseline) in characters {
            let Some(place) = self.atlas.place(id, px)? else {
                continue;
            };
            let [w, h] = place.size.map(|n| n as f32 * place.stretch);
            // On whole pixels, so letters are sharp.
            let x = (start[0] + baseline[0]).round() + place.offset[0] * place.stretch;
            let y = (start[1] + baseline[1]).round() + place.offset[1] * place.stretch;
            let side = self.atlas.side as f32;
            let [u0, v0] = place.at.map(|n| n as f32 / side);
            let [u1, v1] = [0, 1].map(|i| (place.at[i] + place.size[i]) as f32 / side);
            let corners = [
                ([x, y], [u0, v0]),
                ([x + w, y], [u1, v0]),
                ([x + w, y + h], [u1, v1]),
                ([x, y + h], [u0, v1]),
            ];
            self.quad(corners, CHARACTER, color);
        }
        Ok(())
    }
}

/// Twice the area of a triangle; above 0 if its corners go clockwise on the
/// screen.
fn area(a: Point, b: Point, c: Point) -> f64 {
    let [a, b, c] = [a, b, c].map(|p| p.map(f64::from));
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

/// Cuts a polygon into triangles by taking away one corner at a time: one
/// that points outwards, with no other corner in its triangle. A polygon that
/// crosses itself gives some triangles too.
fn cut(corners: &[Point]) -> Vec<[Point; 3]> {
    let mut left: Vec<Point> = corners.to_vec();
    left.dedup();
    let whole: f64 = (1..left.len().saturating_sub(1))
        .map(|i| area(left[0], left[i], left[i + 1]))
        .sum();
    if whole < 0.0 {
        left.reverse();
    }
    let mut out = Vec::new();
    let mut i = 0;
    let mut skipped = 0;
    while left.len() > 3 {
        let n = left.len();
        let (a, b, c) = (left[(i + n - 1) % n], left[i % n], left[(i + 1) % n]);
        let inside = |p: &Point| {
            ![a, b, c].contains(p)
                && area(a, b, *p) >= 0.0
                && area(b, c, *p) >= 0.0
                && area(c, a, *p) >= 0.0
        };
        let outwards = area(a, b, c) > 0.0;
        let flat = area(a, b, c) == 0.0;
        if flat || (outwards && !left.iter().any(inside)) || skipped > n {
            if !flat {
                out.push([a, b, c]);
            }
            left.remove(i % n);
            skipped = 0;
            i %= left.len();
        } else {
            i = (i + 1) % n;
            skipped += 1;
        }
    }
    if let [a, b, c] = left[..] {
        out.push([a, b, c]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::array::Array;

    fn total(triangles: &[[Point; 3]]) -> f64 {
        triangles
            .iter()
            .map(|t| area(t[0], t[1], t[2]).abs() / 2.0)
            .sum()
    }

    #[test]
    fn polygons_are_cut_into_triangles_that_fill_them() {
        let square = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
        // An arrow: one corner points inwards.
        let arrow = [[0.0, 0.0], [10.0, 5.0], [0.0, 10.0], [3.0, 5.0]];
        // A U shape.
        let u = [
            [0.0, 0.0],
            [2.0, 0.0],
            [2.0, 8.0],
            [8.0, 8.0],
            [8.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [0.0, 10.0],
        ];
        for (corners, size) in [(&square[..], 100.0), (&arrow[..], 35.0), (&u[..], 52.0)] {
            let mut backwards = corners.to_vec();
            backwards.reverse();
            for corners in [corners, &backwards] {
                let t = cut(corners);
                assert!((total(&t) - size).abs() < 1e-6, "{t:?}");
                assert!(t.len() <= corners.len() - 2);
            }
        }
    }

    #[test]
    fn the_game_keeps_its_shape_in_any_window() {
        let same = View::fit([800, 600], [800, 600]);
        assert_eq!((same.scale, same.offset), (1.0, [0.0; 2]));
        let wide = View::fit([800, 600], [2000, 1200]);
        assert_eq!((wide.scale, wide.offset), (2.0, [200.0, 0.0]));
        assert_eq!(wide.area([800, 600]), [200, 0, 1600, 1200]);
        assert_eq!(wide.back([200.0, 0.0]), [0.0, 0.0]);
        assert_eq!(wide.back([1000.0, 600.0]), [400.0, 300.0]);
        let high = View::fit([800, 600], [400, 1000]);
        assert_eq!(high.area([800, 600]), [0, 350, 400, 300]);
        for window in [[1, 1], [3, 700], [701, 2], [0, 0]] {
            let area = View::fit([800, 600], window).area([800, 600]);
            assert!(area[0] + area[2] <= window[0] && area[1] + area[3] <= window[1]);
        }
    }

    #[test]
    fn strange_polygons_end() {
        for corners in [
            vec![],
            vec![[1.0, 1.0]],
            vec![[0.0, 0.0], [5.0, 5.0]],
            vec![[0.0, 0.0]; 7],
            // All on one line, a bow tie and a star that crosses itself.
            vec![[0.0, 0.0], [1.0, 1.0], [2.0, 2.0], [3.0, 3.0]],
            vec![[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 10.0]],
            (0..5)
                .map(|i| (i as f32 * 2.513).sin_cos().into())
                .collect(),
        ] {
            assert!(cut(&corners).len() <= corners.len().saturating_sub(2));
        }
    }

    fn text_scene(shapes: Vec<Shape>) -> Scene {
        Scene {
            width: 100,
            height: 100,
            background: [0; 4],
            shapes,
        }
    }

    const VIEW: View = View {
        scale: 1.0,
        offset: [0.0; 2],
        picture: [100, 100],
    };

    fn corners(scene: &Scene, atlas: &mut Atlas) -> Result<Vec<Vertex>, String> {
        paint(scene, VIEW, false, atlas).map(|frame| frame.corners)
    }

    fn sprite(id: i64) -> Shape {
        Shape::Sprite(Sprite {
            image: Arc::new(Image {
                id,
                size: [4, 2],
                pixels: vec![255; 32],
            }),
            part: [1, 0, 3, 2],
            smooth: true,
            mirrored: false,
            center: [10.0, 10.0],
            scale: 1.0,
            angle: 0.0,
        })
    }

    #[test]
    fn a_new_batch_only_for_another_image() {
        let circle = || Shape::Circle([5.0; 2], 2.0, [255; 4]);
        let text = || Shape::Text("hi".into(), [0.0; 2], 20.0, [255; 4]);
        let nothing = || Shape::Circle([5.0; 2], 0.0, [255; 4]);
        let dots = || {
            Shape::Points(Points {
                x: Array::new(vec![]),
                y: Array::new(vec![]),
                scale: 1.0,
                offset: [0.0; 2],
                diameter: 1.0,
                color: [255; 4],
            })
        };
        let batches = |shapes| {
            let scene = text_scene(shapes);
            let mut atlas = Atlas::new(64, 256);
            let frame = paint(&scene, VIEW, false, &mut atlas).unwrap();
            let mut end = 0;
            let batch = |b: &Batch| match b {
                Batch::Triangles { corners, image } => {
                    assert_eq!(corners.start, end);
                    end = corners.end;
                    let image = image.as_ref().map_or("none".into(), |i| i.id.to_string());
                    format!("{image}: {}", corners.len() / 6)
                }
                Batch::Points(_) => "dots".into(),
                Batch::Particles(_) => "particles".into(),
            };
            let batches: Vec<String> = frame.batches.iter().map(batch).collect();
            assert_eq!(end as usize, frame.corners.len());
            batches.join(", ")
        };
        assert_eq!(batches(vec![]), "");
        assert_eq!(batches(vec![nothing()]), "");
        assert_eq!(batches(vec![circle(), text(), circle()]), "none: 4");
        // Shapes before and after a sprite go with it.
        let one = vec![circle(), sprite(1), text(), sprite(1), circle()];
        assert_eq!(batches(one), "1: 6");
        let two = vec![sprite(1), circle(), sprite(2), circle(), sprite(1)];
        assert_eq!(batches(two), "1: 2, 2: 2, 1: 1");
        let dots = vec![sprite(1), dots(), nothing(), dots(), circle(), sprite(1)];
        assert_eq!(batches(dots), "1: 1, dots, dots, 1: 2");
    }

    #[test]
    fn sprites_are_exact_only_on_whole_pixels() {
        let mode = |change: &dyn Fn(&mut Sprite)| {
            let Shape::Sprite(mut s) = sprite(1) else {
                unreachable!()
            };
            change(&mut s);
            let scene = text_scene(vec![Shape::Sprite(s)]);
            let corners = corners(&scene, &mut Atlas::new(64, 256)).unwrap();
            assert!(corners.iter().all(|v| v.part == [1, 0, 3, 2]));
            corners[0].mode
        };
        assert_eq!(mode(&|_| {}), SHARP);
        assert_eq!(mode(&|s| s.center[0] = 10.5), SMOOTH);
        assert_eq!(mode(&|s| s.scale = 2.0), SMOOTH);
        assert_eq!(mode(&|s| s.angle = 0.1), SMOOTH);
        assert_eq!(mode(&|s| (s.angle, s.smooth) = (0.1, false)), SHARP);
    }

    #[test]
    fn the_atlas_grows_and_forgets_old_characters() {
        let text = |s: &str, size| Shape::Text(s.into(), [0.0; 2], size, [255; 4]);
        let mut atlas = Atlas::new(64, 256);
        let all = ('a'..='z').collect::<String>();
        let t = corners(&text_scene(vec![text(&all, 30.0)]), &mut atlas).unwrap();
        assert_eq!(t.len(), 26 * 6);
        assert!(atlas.side > 64);
        // Each size on its own fits, all of them don't.
        for size in 20..70 {
            let scene = text_scene(vec![text("abcdefg", size as f32)]);
            let t = corners(&scene, &mut atlas).unwrap();
            assert_eq!(t.len(), 7 * 6);
            assert!(t.iter().all(|v| v.uv[0] <= 1.0 && v.uv[1] <= 1.0));
        }
        assert_eq!(atlas.side, 256);
        let many = (20..70).map(|size| text(&all, size as f32)).collect();
        assert!(corners(&text_scene(many), &mut atlas).is_err());
    }
}
