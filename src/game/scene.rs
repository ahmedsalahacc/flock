//! Reading a frame from Flock values. The checker has checked their types
//! (`std/game.flk`), so only the numbers can be wrong.

use crate::value::Value;

/// A width or height that every GPU can draw.
const MAX_SIZE: i64 = 8192;

pub type Point = [f32; 2];
/// Red, green, blue and alpha.
pub type Color = [u8; 4];

pub struct Scene {
    pub width: u32,
    pub height: u32,
    pub background: Color,
    pub shapes: Vec<Shape>,
}

#[derive(Debug, PartialEq)]
pub enum Shape {
    Rect(Point, Point, Color),
    Circle(Point, f32, Color),
    Line(Point, Point, f32, Color),
    Polygon(Vec<Point>, Color),
    Text(String, Point, f32, Color),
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
        Ok(Scene {
            width: size(width)?,
            height: size(height)?,
            background: color(background),
            shapes: list
                .iter()
                .enumerate()
                .map(|(i, v)| shape(i, &v))
                .collect::<Result<_, _>>()?,
        })
    }
}

fn fields(v: &Value) -> &[Value] {
    match v {
        Value::Struct(s) => &s.fields,
        Value::Enum(e) => &e.fields,
        _ => unreachable!("a struct or an enum"),
    }
}

fn shape(i: usize, v: &Value) -> Result<Shape, String> {
    let Value::Enum(e) = v else {
        unreachable!("a game.Shape")
    };
    let name = e.layout.name.as_str();
    let number = |v: &Value| match v {
        Value::Float(x) if x.is_finite() => Ok(*x as f32),
        other => Err(format!(
            "shape {i}, a `{name}`, has {other} as a position or size"
        )),
    };
    let point = |v: &Value| -> Result<Point, String> {
        match fields(v) {
            [x, y] => Ok([number(x)?, number(y)?]),
            _ => unreachable!("a vec.Vec2"),
        }
    };
    Ok(match (name, e.fields.as_slice()) {
        ("Rect", [at, size, c]) => Shape::Rect(point(at)?, point(size)?, color(c)),
        ("Circle", [center, radius, c]) => Shape::Circle(point(center)?, number(radius)?, color(c)),
        ("Line", [from, to, width, c]) => {
            Shape::Line(point(from)?, point(to)?, number(width)?, color(c))
        }
        ("Polygon", [Value::Array(corners), c]) => {
            let corners = corners.iter().map(|p| point(&p));
            Shape::Polygon(corners.collect::<Result<_, _>>()?, color(c))
        }
        ("Text", [Value::Str(text), at, size, c]) => {
            Shape::Text(text.to_string(), point(at)?, number(size)?, color(c))
        }
        _ => unreachable!("a variant of game.Shape"),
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
