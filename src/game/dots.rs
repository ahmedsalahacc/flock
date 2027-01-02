//! Many dots at once: `Points`, where the program says where each is, and
//! `Particles`, where a formula does.
//!
//! The GPU draws one small square for each dot, so 100,000 of them are one
//! draw call. For `Points` the positions are copied to the GPU as they are.
//! For `Particles` nothing is: the vertex shader works out each particle from
//! its number, the seed and the age.

use std::borrow::Cow;

use super::paint::View;
use super::scene::{Color, Point};
use crate::array::{self, Array};
use crate::value::Value;

pub struct Points {
    /// `[f32]`s with the same length. NaN and infinite ones aren't drawn.
    pub x: Array,
    pub y: Array,
    /// In the window: `p * scale + offset`.
    pub scale: f32,
    pub offset: Point,
    /// In the window.
    pub diameter: f32,
    pub color: Color,
}

pub struct Particles {
    pub effect: Effect,
    /// In the window.
    pub place: Point,
    /// What distances in the effect are multiplied with.
    pub scale: f32,
    pub age: f64,
}

/// A `game.Effect`. Pairs are a range, or the start and the end.
pub struct Effect {
    pub count: u32,
    pub seed: u64,
    pub steady: bool,
    pub area: Point,
    pub speed: Point,
    /// Direction and spread.
    pub angle: Point,
    pub gravity: Point,
    pub life: [f64; 2],
    pub size: Point,
    pub color: [Color; 2],
}

/// A life is at most this many ticks: 16 bits, so that the shader can divide
/// an age of up to 48 bits by it with 32-bit numbers.
const TICKS: f64 = 65535.0;

/// The settings of one draw call take this much at most, and each starts at a
/// multiple of it. Every GPU allows that.
pub const SETTINGS: usize = 256;

pub const SHADER: &str = "
struct Dot {
    @builtin(position) at: vec4f,
    @location(0) from_center: vec2f,
    @location(1) @interpolate(flat) radius: f32,
    @location(2) @interpolate(flat) color: vec4f,
}

// One of the 4 corners of a dot's square. All in pixels; the color is times
// its alpha.
fn dot_(corner: u32, center: vec2f, radius: f32, color: vec4f, picture: vec2f) -> Dot {
    let side = vec2f(f32(corner & 1u), f32(corner >> 1u)) * 2.0 - 1.0;
    let from_center = side * (radius + 1.0); // room for the soft edge
    let at = (center + from_center) / picture * 2.0 - 1.0;
    return Dot(vec4f(at.x, -at.y, 0.0, 1.0), from_center, radius, color);
}

// Outside the picture.
fn nothing() -> Dot {
    return Dot(vec4f(2.0, 2.0, 0.0, 1.0), vec2f(), 0.0, vec4f());
}

@fragment
fn pixel(d: Dot) -> @location(0) vec4f {
    return d.color * clamp(d.radius - length(d.from_center) + 0.5, 0.0, 1.0);
}

struct Points {
    color: vec4f,
    picture: vec2f,
    offset: vec2f,
    scale: f32,
    radius: f32,
}
@group(0) @binding(0) var<uniform> points: Points;

// A shader may take it that no number is NaN, so the bits are checked.
fn is_number(bits: u32) -> bool {
    return (bits & 0x7f800000u) != 0x7f800000u;
}

@vertex
fn point(
    @builtin(vertex_index) corner: u32,
    @location(0) x: u32,
    @location(1) y: u32,
) -> Dot {
    if (!is_number(x) || !is_number(y)) {
        return nothing();
    }
    let center = vec2f(bitcast<f32>(x), bitcast<f32>(y)) * points.scale + points.offset;
    return dot_(corner, center, points.radius, points.color, points.picture);
}

struct Effect {
    start_color: vec4f, // not times alpha
    end_color: vec4f,
    picture: vec2f,
    place: vec2f,
    area: vec2f,
    gravity: vec2f,
    speed: vec2f,
    angle: vec2f, // direction and spread
    radius: vec2f,
    seed: vec2u,
    life: vec2u, // in ticks, 1 to 65535
    age: vec2u, // in ticks: above 16 bits, and the lowest 16
    tick: f32, // in seconds
    part: f32, // of a tick, added to the age
    steady: u32,
}
@group(0) @binding(0) var<uniform> effect: Effect;

// pcg4d, from `Hash Functions for GPU Rendering` (Jarzynski and Olano, 2020).
fn random(input: vec4u) -> vec4u {
    var v = input * 1664525u + 1013904223u;
    v.x += v.y * v.w;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    v.w += v.y * v.z;
    v ^= v >> vec4u(16u);
    v.x += v.y * v.w;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    v.w += v.y * v.z;
    return v;
}

// 0 to `n` - 1, for `n` up to 65536.
fn below(n: u32, random: u32) -> u32 {
    return ((random >> 16u) * n) >> 16u;
}

@vertex
fn particle(@builtin(vertex_index) corner: u32, @builtin(instance_index) number: u32) -> Dot {
    let own = random(vec4u(number, 0u, effect.seed));
    let life = effect.life.x + below(effect.life.y - effect.life.x + 1u, own.x);
    // How many ticks ago it started, and which of its lives this is.
    var ticks = effect.age.y;
    var lives = 1u;
    if (effect.steady == 1u) {
        // Its first life starts within the time of one. So this divides
        // `age + life - late` by `life`, 16 bits at a time.
        let low = effect.age.y + life - below(life, own.y);
        let high = effect.age.x + (low >> 16u);
        var left = (high >> 16u) % life;
        left = (left << 16u) | (high & 0xffffu);
        lives = left / life;
        left = ((left % life) << 16u) | (low & 0xffffu);
        lives = (lives << 16u) + left / life;
        ticks = left % life;
        if (lives == 0u) {
            return nothing();
        }
    } else if (effect.age.x > 0u || ticks >= life) {
        return nothing();
    }
    let age = f32(ticks) + effect.part;
    let t = age * effect.tick;
    let done = age / f32(life);
    let radius = mix(effect.radius.x, effect.radius.y, done);
    if (radius <= 0.0) {
        return nothing();
    }
    // Another way to go in each life.
    let r = vec4f(random(vec4u(number, lives, effect.seed)) >> vec4u(8u)) / 16777216.0;
    let angle = effect.angle.x + (r.x - 0.5) * effect.angle.y;
    let speed = vec2f(cos(angle), sin(angle)) * mix(effect.speed.x, effect.speed.y, r.y);
    let start = effect.place + (r.zw - 0.5) * effect.area;
    let center = start + speed * t + effect.gravity * (t * t / 2.0);
    // Mixed before they're multiplied with alpha: fading from yellow to red
    // that can't be seen goes through orange.
    let c = mix(effect.start_color, effect.end_color, done);
    return dot_(corner, center, radius, vec4f(c.rgb * c.a, c.a), effect.picture);
}
";

/// The settings of a draw call, number by number.
#[derive(Default)]
pub struct Settings(Vec<u8>);

impl Settings {
    fn floats(&mut self, numbers: &[f32]) {
        self.0.extend(numbers.iter().flat_map(|n| n.to_le_bytes()));
    }

    fn ints(&mut self, numbers: &[u32]) {
        self.0.extend(numbers.iter().flat_map(|n| n.to_le_bytes()));
    }

    pub fn bytes(mut self) -> [u8; SETTINGS] {
        self.0.resize(SETTINGS, 0);
        self.0.try_into().expect("this many bytes")
    }
}

impl View {
    fn size(&self) -> Point {
        self.picture.map(|n| n as f32)
    }

    fn place(&self, p: Point) -> Point {
        [0, 1].map(|i| p[i] * self.scale + self.offset[i])
    }
}

fn parts(color: Color) -> [f32; 4] {
    color.map(|n| f32::from(n) / 255.0)
}

/// The numbers of a `[f32]`.
pub fn numbers(xs: &Array) -> Cow<'_, [f32]> {
    match xs.view() {
        array::View::F32(xs) => Cow::Borrowed(xs),
        // Empty, or with `FLOCK_ARRAYS=boxed`.
        _ => Cow::Owned(
            xs.iter()
                .map(|v| match v {
                    Value::F32(x) => x,
                    _ => unreachable!("a [f32]"),
                })
                .collect(),
        ),
    }
}

impl Points {
    /// How many dots to draw.
    pub fn count(&self) -> u32 {
        match self.diameter > 0.0 {
            true => self.x.len() as u32,
            false => 0,
        }
    }

    pub fn settings(&self, view: View) -> Settings {
        let mut s = Settings::default();
        let [r, g, b, a] = parts(self.color);
        s.floats(&[r * a, g * a, b * a, a]);
        s.floats(&view.size());
        s.floats(&view.place(self.offset));
        s.floats(&[self.scale * view.scale, self.diameter * view.scale / 2.0]);
        s
    }
}

impl Particles {
    /// How many particles to draw: none before the start, and after the end of
    /// a burst.
    pub fn count(&self) -> u32 {
        let [a, b] = self.effect.life;
        match self.age >= 0.0 && (self.effect.steady || self.age < a.max(b)) {
            true => self.effect.count,
            false => 0,
        }
    }

    pub fn settings(&self, view: View) -> Settings {
        let e = &self.effect;
        let scale = self.scale * view.scale;
        let scaled = |p: Point| p.map(|n| n * scale);
        let (short, long) = (e.life[0].min(e.life[1]), e.life[0].max(e.life[1]));
        let tick = long / TICKS;
        let life = [short, long].map(|n| (n / tick).round().clamp(1.0, TICKS) as u32);
        // A whole number of ticks and the rest: an `f32` with the age in
        // seconds would be too coarse after an hour.
        let ticks = self.age / tick;
        let whole = ticks.floor();
        let mut s = Settings::default();
        s.floats(&parts(e.color[0]));
        s.floats(&parts(e.color[1]));
        s.floats(&view.size());
        s.floats(&view.place(self.place));
        s.floats(&scaled(e.area));
        s.floats(&scaled(e.gravity));
        s.floats(&scaled(e.speed));
        s.floats(&e.angle);
        s.floats(&scaled(e.size).map(|n| n / 2.0));
        s.ints(&[e.seed as u32, (e.seed >> 32) as u32]);
        s.ints(&life);
        s.ints(&[(whole / 65536.0) as u32, (whole % 65536.0) as u32]);
        s.floats(&[tick as f32, (ticks - whole) as f32]);
        s.ints(&[u32::from(e.steady)]);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_read_without_a_value_for_each() {
        let xs = Array::repeat(Value::F32(1.5), 100_000);
        assert!(matches!(numbers(&xs), Cow::Borrowed(xs) if xs.len() == 100_000));
        assert!(numbers(&Array::new(vec![])).is_empty());
    }

    const VIEW: View = View {
        scale: 1.0,
        offset: [0.0; 2],
        picture: [100, 100],
    };

    fn particles(steady: bool, life: [f64; 2], age: f64) -> Particles {
        Particles {
            effect: Effect {
                count: 10,
                seed: 1,
                steady,
                area: [0.0; 2],
                speed: [1.0; 2],
                angle: [0.0; 2],
                gravity: [0.0; 2],
                life,
                size: [1.0; 2],
                color: [[255; 4]; 2],
            },
            place: [0.0; 2],
            scale: 1.0,
            age,
        }
    }

    #[test]
    fn nothing_is_drawn_before_and_after_a_burst() {
        let count = |steady, age| particles(steady, [2.0, 1.0], age).count();
        assert_eq!(
            [-0.1, 0.0, 1.9, 2.0].map(|t| count(false, t)),
            [0, 10, 10, 0]
        );
        assert_eq!(
            [-0.1, 0.0, 2.0, 1e9].map(|t| count(true, t)),
            [0, 10, 10, 10]
        );
    }

    /// What the shader gets: the two lives in ticks, and the age in seconds.
    fn sent(life: [f64; 2], age: f64) -> ([u32; 2], f64) {
        let bytes = particles(true, life, age).settings(VIEW).bytes();
        let int = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let float = |i| f64::from(f32::from_bits(int(i)));
        let ticks = f64::from(int(104)) * 65536.0 + f64::from(int(108)) + float(116);
        // The tick itself is rounded, which makes lives a little longer but
        // doesn't add up: the shader only multiplies what's left of a life.
        let tick = life[0].max(life[1]) / TICKS;
        assert!((float(112) / tick - 1.0).abs() < 1e-7);
        ([int(96), int(100)], ticks * tick)
    }

    #[test]
    fn ages_stay_exact_for_years() {
        for age in [0.0, 0.016, 3.0, 36_000.016, 3.2e7 + 0.016] {
            let (life, seconds) = sent([1.0, 2.0], age);
            assert_eq!(life, [32768, 65535]);
            assert!((seconds - age).abs() < 1e-6, "{seconds} and not {age}");
        }
        // Any numbers give something the shader can divide by.
        assert_eq!(sent([1e-30, 1e30], 1.0).0, [1, 65535]);
        assert_eq!(sent([3.0, 3.0], f64::MAX).0, [65535, 65535]);
    }
}
