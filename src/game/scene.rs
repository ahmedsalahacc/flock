//! Reading a frame from Flock values. The checker has checked their types
//! (`std/game.flk`), so only the numbers can be wrong.

use std::sync::Arc;

use super::dots::{Effect, Particles, Points};
use super::images::{self, Image};
use crate::array::Array;
use crate::value::Value;

/// A width or height that every GPU can draw.
const MAX_SIZE: i64 = 8192;
const MAX_PARTICLES: i64 = 1_000_000;
/// How many `World`s can be inside each other.
const MAX_WORLDS: u32 = 16;

pub type Point = [f32; 2];
/// Red, green, blue and alpha.
pub type Color = [u8; 4];

pub struct Scene {
    pub width: u32,
    pub height: u32,
    pub background: Color,
    pub shapes: Vec<Shape>,
}

/// What to draw, as it's seen in the window: a `World`'s shapes are in it one
/// by one, already moved by its camera.
pub enum Shape {
    Rect(Point, Point, Color),
    Circle(Point, f32, Color),
    Line(Point, Point, f32, Color),
    Polygon(Vec<Point>, Color),
    Text(String, Point, f32, Color),
    Sprite(Sprite),
    Points(Points),
    Particles(Particles),
}

pub struct Sprite {
    pub image: Arc<Image>,
    /// Left, top, right and bottom, in the image's pixels.
    pub part: [u16; 4],
    pub smooth: bool,
    /// Left and right change places.
    pub mirrored: bool,
    pub center: Point,
    pub scale: f32,
    pub angle: f64,
}

impl Scene {
    /// `window`: a `game.Window`. `shapes`: a `[game.Shape]`.
    pub fn read(window: &Value, shapes: &Value) -> Result<Scene, String> {
        let [_title, width, height, background] = fields(window) else {
            unreachable!("a game.Window has 4 fields")
        };
        let size = |v: &Value| match v {
            Value::Int(n) if (1..=MAX_SIZE).contains(n) => Ok(*n as u32),
            other => Err(format!(
                "the window's width and height must be from 1 to {MAX_SIZE}, not {other}"
            )),
        };
        let Value::Array(list) = shapes else {
            unreachable!("shapes are an array")
        };
        let (width, height) = (size(width)?, size(height)?);
        let mut reader = Reader {
            middle: [width, height].map(|n| f64::from(n) / 2.0),
            shapes: Vec::with_capacity(list.len()),
        };
        let window = Seen {
            scale: 1.0,
            offset: [0.0; 2],
            depth: 0,
        };
        reader.shapes(list, window)?;
        Ok(Scene {
            width,
            height,
            background: color(background),
            shapes: reader.shapes,
        })
    }
}

fn fields(v: &Value) -> &[Value] {
    match v {
        Value::Struct(s) => &s.fields,
        Value::Enum(e) => &e.fields,
        Value::Tuple(t) => t,
        _ => unreachable!("a struct, an enum or a tuple"),
    }
}

/// How the shapes being read are seen: a place `p` in them is at
/// `p * scale + offset` in the window. In `f64`, so a camera far from (0, 0)
/// works too.
#[derive(Clone, Copy)]
struct Seen {
    scale: f64,
    offset: [f64; 2],
    /// How many `World`s this is in.
    depth: u32,
}

struct Reader {
    /// The middle of the window.
    middle: [f64; 2],
    shapes: Vec<Shape>,
}

impl Reader {
    fn shapes(&mut self, list: &Array, seen: Seen) -> Result<(), String> {
        for (i, v) in list.iter().enumerate() {
            self.shape(&v, seen).map_err(|e| {
                let Value::Enum(shape) = &v else {
                    unreachable!("a game.Shape")
                };
                let separator = if e.starts_with("shape ") { ": " } else { ", " };
                format!("shape {i}, a `{}`{separator}{e}", shape.layout.name)
            })?;
        }
        Ok(())
    }

    /// An error goes after "shape 1, a `Rect`, ".
    fn shape(&mut self, v: &Value, seen: Seen) -> Result<(), String> {
        let Value::Enum(e) = v else {
            unreachable!("a game.Shape")
        };
        // Positions are moved, sizes are only scaled.
        let point = |v: &Value| {
            let [x, y] = pair(v)?;
            let at = |i: usize, x: f64| finite(x, x * seen.scale + seen.offset[i]);
            Ok::<Point, String>([at(0, x)?, at(1, y)?])
        };
        let length = |v: &Value| number(v).and_then(|x| finite(x, x * seen.scale));
        let lengths = |v: &Value| {
            let [x, y] = pair(v)?;
            Ok::<Point, String>([finite(x, x * seen.scale)?, finite(y, y * seen.scale)?])
        };
        self.shapes
            .push(match (e.layout.name.as_str(), e.fields.as_slice()) {
                ("Rect", [at, size, c]) => Shape::Rect(point(at)?, lengths(size)?, color(c)),
                ("Circle", [center, radius, c]) => {
                    Shape::Circle(point(center)?, length(radius)?, color(c))
                }
                ("Line", [from, to, width, c]) => {
                    Shape::Line(point(from)?, point(to)?, length(width)?, color(c))
                }
                ("Polygon", [Value::Array(corners), c]) => {
                    let corners = corners.iter().map(|p| point(&p));
                    Shape::Polygon(corners.collect::<Result<_, _>>()?, color(c))
                }
                ("Text", [Value::Str(text), at, size, c]) => {
                    Shape::Text(text.to_string(), point(at)?, length(size)?, color(c))
                }
                ("Sprite", [image, center, scale, angle]) => {
                    let (image, part, [smooth, mirrored]) = picture(image)?;
                    Shape::Sprite(Sprite {
                        image,
                        part,
                        smooth,
                        mirrored,
                        center: point(center)?,
                        scale: length(scale)?,
                        angle: number(angle)?,
                    })
                }
                ("Points", [Value::Array(x), Value::Array(y), diameter, c]) => {
                    if x.len() != y.len() {
                        return Err(format!(
                            "has {} x positions and {} y positions",
                            x.len(),
                            y.len()
                        ));
                    }
                    Shape::Points(Points {
                        x: x.clone(),
                        y: y.clone(),
                        scale: seen.scale as f32,
                        offset: seen.offset.map(|n| n as f32),
                        diameter: length(diameter)?,
                        color: color(c),
                    })
                }
                ("Particles", [effect, place, age]) => Shape::Particles(Particles {
                    effect: self::effect(effect)?,
                    place: point(place)?,
                    scale: seen.scale as f32,
                    age: number(age)?,
                }),
                ("World", [camera, Value::Array(shapes)]) => {
                    return self.shapes(shapes, self.through(camera, seen)?);
                }
                _ => unreachable!("a variant of game.Shape"),
            });
        Ok(())
    }

    /// Through a `game.Camera` inside what's `seen` already.
    fn through(&self, camera: &Value, seen: Seen) -> Result<Seen, String> {
        let [center, zoom] = fields(camera) else {
            unreachable!("a game.Camera has 2 fields")
        };
        let (center, zoom) = (pair(center)?, number(zoom)?);
        if zoom <= 0.0 {
            return Err(format!(
                "has a camera with zoom {zoom:?}: it must be above 0"
            ));
        }
        if seen.depth == MAX_WORLDS {
            return Err(format!("is inside {MAX_WORLDS} others: that's too many"));
        }
        let scale = seen.scale * zoom;
        let offset = [0, 1].map(|i| {
            let middle = self.middle[i] * seen.scale + seen.offset[i];
            middle - center[i] * scale
        });
        if [scale, offset[0], offset[1]]
            .iter()
            .any(|n| !(*n as f32).is_finite())
        {
            return Err("has a camera that is too far away or zooms too much".into());
        }
        Ok(Seen {
            scale,
            offset,
            depth: seen.depth + 1,
        })
    }
}

fn number(v: &Value) -> Result<f64, String> {
    match v {
        Value::Float(x) => finite(*x, *x).map(|_| *x),
        _ => unreachable!("a float"),
    }
}

/// `seen`, which was made from `x`, for the GPU.
fn finite(x: f64, seen: f64) -> Result<f32, String> {
    match seen as f32 {
        seen if seen.is_finite() => Ok(seen),
        _ => Err(format!("has {} as a position or size", Value::Float(x))),
    }
}

/// A `vec.Vec2` or a `(float, float)`.
fn pair(v: &Value) -> Result<[f64; 2], String> {
    match fields(v) {
        [x, y] => Ok([number(x)?, number(y)?]),
        _ => unreachable!("two floats"),
    }
}

/// A `game.Image`: the image, the part of it (left, top, right and bottom),
/// and whether it's smooth and mirrored.
fn picture(v: &Value) -> Result<(Arc<Image>, [u16; 4], [bool; 2]), String> {
    let [Value::Int(id), Value::Int(x), Value::Int(y), Value::Int(w), Value::Int(h), Value::Bool(smooth), Value::Bool(mirrored)] =
        fields(v)
    else {
        unreachable!("a game.Image has 7 fields")
    };
    let image = images::get(*id).ok_or(
        "has an image that wasn't loaded in this process: each isolated pod \
         has to call `load_image` itself",
    )?;
    let side = |from: i64, size: i64, whole: u32| {
        let to = from.checked_add(size).filter(|to| *to <= whole.into())?;
        (from >= 0 && size >= 0).then_some([from as u16, to as u16])
    };
    let (Some([left, right]), Some([top, bottom])) =
        (side(*x, *w, image.size[0]), side(*y, *h, image.size[1]))
    else {
        return Err(format!(
            "has a part of an image that isn't inside it: x {x}, y {y}, {w} x {h} pixels of {} x {}",
            image.size[0], image.size[1]
        ));
    };
    Ok((image, [left, top, right, bottom], [*smooth, *mirrored]))
}

fn effect(v: &Value) -> Result<Effect, String> {
    let [Value::Int(count), Value::Int(seed), Value::Bool(steady), area, speed, direction, spread, gravity, life, size, colors] =
        fields(v)
    else {
        unreachable!("a game.Effect has 11 fields")
    };
    if !(0..=MAX_PARTICLES).contains(count) {
        return Err(format!(
            "has {count} particles: it must be from 0 to {MAX_PARTICLES}"
        ));
    }
    let life = pair(life)?;
    if let Some(short) = life.iter().find(|n| **n <= 0.0) {
        return Err(format!(
            "has a life of {short:?} seconds: it must be above 0"
        ));
    }
    let pair = |v| pair(v).map(|p| p.map(|n| n as f32));
    let [from, to] = fields(colors) else {
        unreachable!("two colors")
    };
    Ok(Effect {
        count: *count as u32,
        seed: *seed as u64,
        steady: *steady,
        area: pair(area)?,
        speed: pair(speed)?,
        angle: [number(direction)? as f32, number(spread)? as f32],
        gravity: pair(gravity)?,
        life,
        size: pair(size)?,
        color: [color(from), color(to)],
    })
}

fn color(v: &Value) -> Color {
    let part = |v: &Value| match v {
        Value::Int(n) => (*n).clamp(0, 255) as u8,
        _ => unreachable!("game.Color has ints"),
    };
    match fields(v) {
        [r, g, b, a] => [part(r), part(g), part(b), part(a)],
        _ => unreachable!("game.Color has 4 fields"),
    }
}
