//! The standard library functions written in Rust: each `extern fn` in
//! `std/*.flk` runs the function here with the same (module-prefixed) name.
//! They're Rust for speed (sorting, splitting) or because Flock can't
//! express them (wrapping arithmetic, OS randomness).

use std::sync::Arc;

use super::{items, rt, Interpreter, R};
use crate::array::{Array, View};
use crate::error::Span;
use crate::value::{Key, Value};

/// Every `extern fn` with an implementation here. The checker rejects an
/// `extern fn` that isn't in this list.
const NAMES: &[&str] = &[
    // std.string
    "string.split",
    "string.join",
    "string.trim",
    "string.replace",
    "string.starts_with",
    "string.ends_with",
    "string.upper",
    "string.lower",
    "string.repeat",
    "string.slice",
    "string.find",
    "string.chars",
    "string.parse_int",
    "string.parse_float",
    "string.char_code",
    "string.from_char_code",
    "string.fixed",
    "string.sci",
    "string.full",
    "string.pad_left",
    "string.pad_right",
    // std.list
    "list.sort",
    "list.sort_by",
    "list.reverse",
    "list.slice",
    "list.concat",
    "list.zip",
    "list.enumerate",
    "list.any",
    "list.all",
    "list.find",
    "list.index_of",
    "list.sum",
    "list.product",
    "list.unique",
    "list.flatten",
    "list.take",
    "list.drop",
    "list.chunks",
    "list.set_at",
    "list.repeat",
    // std.map
    "map.entries",
    "map.merge",
    "map.from_entries",
    // std.math
    "math.floor",
    "math.ceil",
    "math.round",
    "math.trunc",
    "math.log",
    "math.log2",
    "math.log10",
    "math.sin",
    "math.cos",
    "math.tan",
    "math.asin",
    "math.acos",
    "math.atan",
    "math.atan2",
    "math.hypot",
    "math.clamp",
    "math.sign",
    "math.is_nan",
    "math.is_inf",
    "math.is_finite",
    "math.div",
    "math.mod",
    // std.bits
    "bits.band",
    "bits.bor",
    "bits.bxor",
    "bits.bnot",
    "bits.shl",
    "bits.shr",
    "bits.ushr",
    "bits.wrapping_add",
    "bits.wrapping_sub",
    "bits.wrapping_mul",
    "bits.count_ones",
    "bits.leading_zeros",
    "bits.trailing_zeros",
    // std.random
    "random.mix",
    "random.random_seed",
    // std.io
    "io.print",
    "io.eprint",
    "io.read_line",
    // std.fs
    "fs.read_file",
    "fs.write_file",
    "fs.append_file",
    "fs.exists",
    "fs.list_dir",
    "fs.remove",
    // std.env
    "env.args",
    "env.env",
    // std.time
    "time.now",
    "time.clock",
    "time.sleep",
    // std.pod
    "pods.await_any",
    "pods.await_timeout",
    "pods.cores",
];

/// The Rust function an `extern fn` stands for: a standard library module's
/// names are stored as `std.<module>.<name>`, and the table below leaves
/// out the `std.`.
pub fn intrinsic_name(stored: &str) -> &str {
    stored.strip_prefix("std.").unwrap_or(stored)
}

pub fn exists(name: &str) -> bool {
    NAMES.contains(&name)
}

/// What a built-in can do besides computing a value (see `Effect`).
pub fn effect(name: &str) -> Effect {
    match name {
        // Reading the clock, the OS's randomness, the program's arguments
        // or which thread runs: a different answer on different runs.
        "time.now" | "time.clock" | "random.random_seed" | "env.args" | "env.env"
        | "pods.cores" | "clock" | "thread_id" | "pod_id" => Effect::Nondet,
        // Which pod finishes first, or in time, depends on timing.
        "pods.await_any" | "pods.await_timeout" => Effect::Nondet,
        _ if name.starts_with("io.") || name.starts_with("fs.") => Effect::Io,
        "time.sleep" | "show" | "exit" => Effect::Io,
        _ => Effect::Pure,
    }
}

/// What a function may do besides computing its result. The checker works
/// out each function's effect from what it calls (design rule 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effect {
    /// Only computes: the same arguments always give the same result.
    Pure,
    /// Reads something that changes between runs (the time, OS randomness).
    Nondet,
    /// Talks to the outside world (the console, files, sleeping).
    Io,
}

impl Effect {
    pub fn word(self) -> &'static str {
        match self {
            Effect::Pure => "pure",
            Effect::Nondet => "nondet",
            Effect::Io => "io",
        }
    }
}

/// `flock run main.flk a b`: the words after the file, for `env.args()`.
static ARGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn set_args(args: Vec<String>) {
    *ARGS.lock().unwrap_or_else(|e| e.into_inner()) = args;
}

pub fn program_args() -> Vec<String> {
    ARGS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Set in `flock __worker`: this process runs one isolated pod, and its
/// stdin is the pipe its request came in on, not the program's input.
static IN_WORKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_in_worker() {
    IN_WORKER.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// A Result for a file operation: `Ok(v)`, or `Err` with a message that
/// doesn't depend on the OS's wording.
fn io_error(e: std::io::Error, path: &str) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => format!("{path}: there is no such file or folder"),
        PermissionDenied => format!("{path}: permission denied"),
        AlreadyExists => format!("{path}: it already exists"),
        _ => format!("{path}: {e}"),
    }
}

/// A shift amount for `bits.shl` / `shr` / `ushr`: 0 to 63. Anything else
/// is an error, as overflow is, rather than a silent wrap or zero.
fn shift_amount(n: i64) -> Result<u32, String> {
    if (0..64).contains(&n) {
        Ok(n as u32)
    } else {
        Err(format!(
            "shift amount {n} is out of range (an int has 64 bits: use 0 to 63)"
        ))
    }
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        _ => 0,
    }
}

fn float(v: &Value) -> f64 {
    match v {
        Value::Int(n) => *n as f64,
        Value::Float(x) => *x,
        Value::F32(x) => *x as f64,
        _ => f64::NAN,
    }
}

fn text(v: &Value) -> &str {
    match v {
        Value::Str(s) => s,
        _ => "",
    }
}

fn strs<'a>(xs: impl IntoIterator<Item = &'a str>) -> Value {
    Value::array(xs.into_iter().map(Value::str).collect())
}

fn pair(a: Value, b: Value) -> Value {
    Value::Tuple(Arc::new(vec![a, b]))
}

/// The sum (or product) of some ints, or `None` if it overflows.
fn add_ints(mut xs: impl Iterator<Item = i64>, sum: bool) -> Option<Value> {
    let total = if sum {
        xs.try_fold(0i64, i64::checked_add)
    } else {
        xs.try_fold(1i64, i64::checked_mul)
    };
    total.map(Value::Int)
}

fn add_floats(xs: impl Iterator<Item = f64>, sum: bool) -> Value {
    Value::Float(if sum { xs.sum() } else { xs.product() })
}

/// The same tree as `reduce(xs, (a, b) => a + b)` and pod[gpu], so all
/// three agree (issue #34).
fn add_f32s(xs: &[f32], sum: bool) -> Value {
    use crate::gpu::{tree_reduce_f32, RedOp};
    Value::F32(tree_reduce_f32(
        xs,
        if sum { RedOp::Sum } else { RedOp::Product },
    ))
}

/// Can `v` be a map key (int, str, bool, or a tuple of those)? An array's
/// elements all have one type, so checking the first is enough.
fn can_be_key(v: &Value) -> bool {
    match v {
        Value::Int(_) | Value::Str(_) | Value::Bool(_) => true,
        Value::Tuple(t) => t.iter().all(can_be_key),
        _ => false,
    }
}

fn is_nan(v: &Value) -> bool {
    float(v).is_nan()
}

/// Orders two values of a `T: ord` type (ints, floats, f32s or strings).
/// Ints compare as ints: as floats, ones above 2^53 that differ can look equal.
///
/// A total order, so sorting never gives an inconsistent result: -inf
/// first, inf after every other number, and every NaN last (whatever its
/// sign bit: `0.0 / 0.0` and `-float("nan")` are negative NaNs, which
/// `total_cmp` alone would put first).
pub(crate) fn compare(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => (**x).cmp(&**y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        _ => {
            let (x, y) = (float(a), float(b));
            match (x.is_nan(), y.is_nan()) {
                (false, false) => x.total_cmp(&y),
                (nx, ny) => nx.cmp(&ny),
            }
        }
    }
}

/// The most elements or characters `repeat` builds, so a huge count is a
/// Flock error instead of running out of memory.
const MAX_REPEAT: usize = 1 << 28;

/// `string.repeat(s, n)`'s count: any count of `""` gives `""`, and the
/// limit counts characters, as the docs say (not bytes: `"é"` is 2).
fn string_repeat_count(s: &str, n: i64, span: Span) -> R<usize> {
    if s.is_empty() && n >= 0 {
        return Ok(0);
    }
    repeat_count(n, s.chars().count(), "a string", span)
}

/// Checks a `repeat` count: `n` copies of something `unit` long.
fn repeat_count(n: i64, unit: usize, what: &str, span: Span) -> R<usize> {
    if n < 0 {
        return Err(rt(format!("can't repeat {what} {n} times"), span));
    }
    match (n as usize).checked_mul(unit.max(1)) {
        Some(total) if total <= MAX_REPEAT => Ok(n as usize),
        _ => Err(rt(
            format!("repeating {what} {n} times would be too large (the limit is {MAX_REPEAT} elements or characters)"),
            span,
        )),
    }
}

/// Keeps a slice's `a..b` inside `0..n`.
fn bounds(a: i64, b: i64, n: usize) -> (usize, usize) {
    let n = n as i64;
    let a = a.clamp(0, n);
    (a as usize, b.clamp(a, n) as usize)
}

impl Interpreter {
    /// Runs the `extern fn` called `name` (module-prefixed).
    pub(super) fn call_intrinsic(&mut self, name: &str, args: Vec<Value>, span: Span) -> R<Value> {
        let a = &args;
        Ok(match name {
            // ---------- std.string ----------
            "string.split" => {
                let (s, sep) = (text(&a[0]), text(&a[1]));
                if sep.is_empty() {
                    // Like `chars`: splitting on nothing gives each character.
                    Value::array(s.chars().map(|c| Value::str(&c.to_string())).collect())
                } else {
                    strs(s.split(sep))
                }
            }
            "string.join" => {
                let parts = items(&a[0], span)?;
                let parts: Vec<String> = match parts.view() {
                    View::Values(v) => v.iter().map(|v| v.to_string()).collect(),
                    _ => parts.iter().map(|v| v.to_string()).collect(),
                };
                Value::str(&parts.join(text(&a[1])))
            }
            "string.trim" => Value::str(text(&a[0]).trim()),
            "string.replace" => Value::str(&text(&a[0]).replace(text(&a[1]), text(&a[2]))),
            "string.starts_with" => Value::Bool(text(&a[0]).starts_with(text(&a[1]))),
            "string.ends_with" => Value::Bool(text(&a[0]).ends_with(text(&a[1]))),
            "string.upper" => Value::str(&text(&a[0]).to_uppercase()),
            "string.lower" => Value::str(&text(&a[0]).to_lowercase()),
            "string.repeat" => {
                let s = text(&a[0]);
                match string_repeat_count(s, int(&a[1]), span)? {
                    0 => Value::str(""),
                    n => Value::str(&s.repeat(n)),
                }
            }
            "string.slice" => {
                // Touches only the characters up to the end of the slice
                // (and only the slice itself for ASCII text).
                let s = text(&a[0]);
                let ascii = matches!(&a[0], Value::Str(f) if f.is_ascii());
                let (from, to) = (int(&a[1]).max(0) as usize, int(&a[2]).max(0) as usize);
                if ascii {
                    let (x, y) = bounds(from as i64, to as i64, s.len());
                    Value::str(&s[x..y])
                } else {
                    let to = to.max(from);
                    Value::str(&s.chars().take(to).skip(from).collect::<String>())
                }
            }
            "string.find" => {
                let (s, part) = (text(&a[0]), text(&a[1]));
                match s.find(part) {
                    // A character position, like indexing.
                    Some(byte) => self.some(Value::Int(s[..byte].chars().count() as i64)),
                    None => self.none(),
                }
            }
            "string.chars" => Value::array(
                text(&a[0])
                    .chars()
                    .map(|c| Value::str(&c.to_string()))
                    .collect(),
            ),
            "string.parse_int" => {
                let s = text(&a[0]).trim();
                match s.replace('_', "").parse::<i64>() {
                    Ok(n) => self.ok(Value::Int(n)),
                    Err(_) => self.err(Value::str(&format!("not an int: {s:?}"))),
                }
            }
            "string.parse_float" => {
                let s = text(&a[0]).trim();
                match s.replace('_', "").parse::<f64>() {
                    Ok(x) => self.ok(Value::Float(x)),
                    Err(_) => self.err(Value::str(&format!("not a number: {s:?}"))),
                }
            }
            "string.char_code" => match text(&a[0]).chars().next() {
                Some(c) => Value::Int(c as i64),
                None => return Err(rt("`char_code` of an empty string", span)),
            },
            "string.from_char_code" => match char::from_u32(int(&a[0]) as u32) {
                Some(c) => Value::str(&c.to_string()),
                None => return Err(rt(format!("{} isn't a character code", int(&a[0])), span)),
            },

            "string.fixed" | "string.sci" | "string.full" => {
                use crate::value::NumFormat;
                let format = match name {
                    "string.sci" => NumFormat::Exp(None),
                    "string.full" => NumFormat::Full,
                    _ => {
                        let d = int(&a[1]);
                        if !(0..=NumFormat::MAX_DIGITS as i64).contains(&d) {
                            return Err(rt(
                                format!(
                                    "`fixed` takes 0 to {} decimals, got {d}",
                                    NumFormat::MAX_DIGITS
                                ),
                                span,
                            ));
                        }
                        NumFormat::Fixed(d as usize)
                    }
                };
                match crate::value::format_number(&a[0], format) {
                    Some(s) => Value::str(&s),
                    None => return Err(rt(format!("`{name}` needs a number"), span)),
                }
            }

            "string.pad_left" | "string.pad_right" => {
                let fill = text(&a[2]);
                let mut fill_chars = fill.chars();
                let c = match (fill_chars.next(), fill_chars.next()) {
                    (Some(c), None) => c,
                    _ => {
                        return Err(rt(
                            format!("the fill must be one character, got {fill:?}"),
                            span,
                        ))
                    }
                };
                let width = int(&a[1]);
                if width > MAX_REPEAT as i64 {
                    return Err(rt(
                        format!("a width of {width} is too large (the limit is {MAX_REPEAT} characters)"),
                        span,
                    ));
                }
                let align = if name == "string.pad_left" {
                    crate::value::Align::Right
                } else {
                    crate::value::Align::Left
                };
                Value::str(&crate::value::pad(
                    text(&a[0]),
                    width.max(0) as usize,
                    c,
                    align,
                ))
            }

            // ---------- std.list ----------
            "list.sort" => Value::Array(items(&a[0], span)?.sorted(compare)),
            "list.sort_by" => {
                let xs = items(&a[0], span)?;
                let mut keyed = Vec::with_capacity(xs.len());
                for x in xs.iter() {
                    let k = self.call_value(a[1].clone(), vec![x.clone()], span)?;
                    keyed.push((k, x));
                }
                // Stable: equal keys keep their order.
                keyed.sort_by(|p, q| compare(&p.0, &q.0));
                Value::Array(keyed.into_iter().map(|(_, x)| x).collect())
            }
            "list.reverse" => Value::Array(items(&a[0], span)?.reversed()),
            "list.slice" => {
                let v = items(&a[0], span)?;
                let (x, y) = bounds(int(&a[1]), int(&a[2]), v.len());
                Value::Array(v.slice(x..y))
            }
            "list.concat" => {
                let mut v = items(&a[0], span)?;
                v.extend(&items(&a[1], span)?);
                Value::Array(v)
            }
            "list.zip" => {
                let (x, y) = (items(&a[0], span)?, items(&a[1], span)?);
                Value::array(x.iter().zip(y.iter()).map(|(p, q)| pair(p, q)).collect())
            }
            "list.enumerate" => Value::array(
                items(&a[0], span)?
                    .iter()
                    .enumerate()
                    .map(|(i, x)| pair(Value::Int(i as i64), x))
                    .collect(),
            ),
            "list.any" | "list.all" | "list.find" | "list.index_of" => {
                // Borrowed, not copied: an answer at element i costs i steps.
                let xs = items(&a[0], span)?;
                let want = name != "list.all";
                for (i, x) in xs.iter().enumerate() {
                    let hit = match self.call_value(a[1].clone(), vec![x.clone()], span)? {
                        Value::Bool(b) => b,
                        _ => false,
                    };
                    if hit == want {
                        return Ok(match name {
                            "list.any" => Value::Bool(true),
                            "list.all" => Value::Bool(false),
                            "list.find" => self.some(x),
                            _ => self.some(Value::Int(i as i64)),
                        });
                    }
                }
                match name {
                    "list.any" => Value::Bool(false),
                    "list.all" => Value::Bool(true),
                    _ => self.none(),
                }
            }
            "list.sum" | "list.product" => {
                let xs = items(&a[0], span)?;
                let sum = name == "list.sum";
                let start = if sum { 0 } else { 1 };
                // An empty array: the checker's hidden last argument names
                // the result type (see `Checker::add_zero_type`).
                if xs.is_empty() {
                    return Ok(match a.get(1) {
                        Some(Value::Str(t)) if &**t == "float" => Value::Float(start as f64),
                        Some(Value::Str(t)) if &**t == "f32" => Value::F32(start as f32),
                        _ => Value::Int(start),
                    });
                }
                let total = match xs.view() {
                    View::Int(v) => add_ints(v.iter().copied(), sum),
                    View::Float(v) => Some(add_floats(v.iter().copied(), sum)),
                    View::F32(v) => Some(add_f32s(v, sum)),
                    View::Values(v) => match v[0] {
                        Value::Int(_) => add_ints(v.iter().map(int), sum),
                        Value::F32(_) => {
                            let v: Vec<f32> = v.iter().map(|x| float(x) as f32).collect();
                            Some(add_f32s(&v, sum))
                        }
                        _ => Some(add_floats(v.iter().map(float), sum)),
                    },
                };
                total.ok_or_else(|| rt("integer overflow", span))?
            }
            "list.unique" => {
                let xs = items(&a[0], span)?;
                if let View::Int(v) = xs.view() {
                    let mut seen = std::collections::HashSet::new();
                    let firsts = v.iter().filter(|x| seen.insert(**x));
                    return Ok(Value::Array(firsts.map(|x| Value::Int(*x)).collect()));
                }
                let mut out: Vec<Value> = Vec::new();
                // Elements that can be map keys (ints, strings, bools,
                // tuples of those) go through a set: O(n log n). Others
                // (floats, structs, ...) compare with each one kept so far.
                if xs.first().is_some_and(|x| can_be_key(&x)) {
                    // Only ints, strings, bools and tuples of those get here
                    // (`can_be_key`), none of which can change inside.
                    #[allow(clippy::mutable_key_type)]
                    let mut seen = std::collections::BTreeSet::new();
                    for x in xs.iter() {
                        if seen.insert(Key(x.clone())) {
                            out.push(x);
                        }
                    }
                } else {
                    for x in xs.iter() {
                        if !out.iter().any(|y| y.equals(&x)) {
                            out.push(x);
                        }
                    }
                }
                Value::array(out)
            }
            "list.flatten" => {
                let mut out = Array::new(Vec::new());
                for x in items(&a[0], span)?.iter() {
                    out.extend(&items(&x, span)?);
                }
                Value::Array(out)
            }
            "list.take" | "list.drop" => {
                let v = items(&a[0], span)?;
                let n = int(&a[1]).clamp(0, v.len() as i64) as usize;
                Value::Array(if name == "list.take" {
                    v.slice(0..n)
                } else {
                    v.slice(n..v.len())
                })
            }
            "list.chunks" => {
                let n = int(&a[1]);
                if n <= 0 {
                    return Err(rt(
                        format!("chunks of size {n}: the size must be at least 1"),
                        span,
                    ));
                }
                let v = items(&a[0], span)?;
                Value::Array(v.chunks(n as usize))
            }
            "list.set_at" => {
                let mut v = items(&a[0], span)?;
                let i = int(&a[1]);
                if i < 0 || i as usize >= v.len() {
                    return Err(rt(
                        format!("index {i} is out of bounds (length is {})", v.len()),
                        span,
                    ));
                }
                v.set(i as usize, a[2].clone());
                Value::Array(v)
            }
            "list.repeat" => {
                let n = repeat_count(int(&a[1]), 1, "a value", span)?;
                Value::Array(Array::repeat(a[0].clone(), n))
            }

            // ---------- std.map ----------
            "map.entries" => Value::Array(items(&a[0], span)?),
            "map.merge" => match (&a[0], &a[1]) {
                // The second map's values win.
                (Value::Map(x), Value::Map(y)) => Value::Map(y.clone().union(x.clone())),
                _ => return Err(rt("`merge` needs two maps", span)),
            },
            "map.from_entries" => {
                let mut m = imbl::OrdMap::new();
                for e in items(&a[0], span)?.iter() {
                    if let Value::Tuple(kv) = e {
                        m.insert(Key(kv[0].clone()), kv[1].clone());
                    }
                }
                Value::Map(m)
            }

            // ---------- std.math ----------
            "math.floor" => Value::Float(float(&a[0]).floor()),
            "math.ceil" => Value::Float(float(&a[0]).ceil()),
            "math.round" => Value::Float(float(&a[0]).round()),
            "math.trunc" => Value::Float(float(&a[0]).trunc()),
            // IEEE 754: the log of 0 is -inf, of a negative number NaN.
            "math.log" | "math.log2" | "math.log10" => {
                let x = float(&a[0]);
                Value::Float(match name {
                    "math.log" => x.ln(),
                    "math.log2" => x.log2(),
                    _ => x.log10(),
                })
            }
            "math.sin" => Value::Float(float(&a[0]).sin()),
            "math.cos" => Value::Float(float(&a[0]).cos()),
            "math.tan" => Value::Float(float(&a[0]).tan()),
            "math.asin" => Value::Float(float(&a[0]).asin()),
            "math.acos" => Value::Float(float(&a[0]).acos()),
            "math.atan" => Value::Float(float(&a[0]).atan()),
            "math.atan2" => Value::Float(float(&a[0]).atan2(float(&a[1]))),
            "math.hypot" => Value::Float(float(&a[0]).hypot(float(&a[1]))),
            "math.clamp" => {
                if compare(&a[1], &a[2]).is_gt() {
                    return Err(rt(
                        format!(
                            "clamp: the low end ({}) is above the high end ({})",
                            a[1], a[2]
                        ),
                        span,
                    ));
                }
                if is_nan(&a[0]) {
                    // Like IEEE's operations: NaN in, NaN out.
                    a[0].clone()
                } else if compare(&a[0], &a[1]).is_lt() {
                    a[1].clone()
                } else if compare(&a[0], &a[2]).is_gt() {
                    a[2].clone()
                } else {
                    a[0].clone()
                }
            }
            "math.is_nan" => Value::Bool(is_nan(&a[0])),
            "math.is_inf" => Value::Bool(float(&a[0]).is_infinite()),
            "math.is_finite" => Value::Bool(float(&a[0]).is_finite()),
            "math.sign" => match &a[0] {
                Value::Int(n) => Value::Int(n.signum()),
                Value::F32(x) => Value::F32(if *x == 0.0 { 0.0 } else { x.signum() }),
                v => {
                    let x = float(v);
                    Value::Float(if x == 0.0 { 0.0 } else { x.signum() })
                }
            },
            "math.div" | "math.mod" => {
                let (x, y) = (int(&a[0]), int(&a[1]));
                if y == 0 {
                    return Err(rt("division by zero", span));
                }
                let r = if name == "math.div" {
                    x.checked_div_euclid(y)
                } else {
                    x.checked_rem_euclid(y)
                };
                Value::Int(r.ok_or_else(|| rt("integer overflow", span))?)
            }

            // ---------- std.bits ----------
            "bits.band" => Value::Int(int(&a[0]) & int(&a[1])),
            "bits.bor" => Value::Int(int(&a[0]) | int(&a[1])),
            "bits.bxor" => Value::Int(int(&a[0]) ^ int(&a[1])),
            "bits.bnot" => Value::Int(!int(&a[0])),
            "bits.shl" | "bits.shr" | "bits.ushr" => {
                let (x, n) = (int(&a[0]), int(&a[1]));
                let n = shift_amount(n).map_err(|m| rt(m, span))?;
                Value::Int(match name {
                    "bits.shl" => x << n,
                    "bits.shr" => x >> n,
                    _ => ((x as u64) >> n) as i64,
                })
            }
            "bits.wrapping_add" => Value::Int(int(&a[0]).wrapping_add(int(&a[1]))),
            "bits.wrapping_sub" => Value::Int(int(&a[0]).wrapping_sub(int(&a[1]))),
            "bits.wrapping_mul" => Value::Int(int(&a[0]).wrapping_mul(int(&a[1]))),
            "bits.count_ones" => Value::Int(int(&a[0]).count_ones() as i64),
            "bits.leading_zeros" => Value::Int(int(&a[0]).leading_zeros() as i64),
            "bits.trailing_zeros" => Value::Int(int(&a[0]).trailing_zeros() as i64),

            // ---------- std.random ----------
            "random.mix" => {
                // SplitMix64: the next number and the next state.
                let state = (int(&a[0]) as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                pair(Value::Int((z >> 1) as i64), Value::Int(state as i64))
            }
            "random.random_seed" => {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                let mut h = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(&(nanos, std::process::id(), self.thread_id), &mut h);
                Value::Int((std::hash::Hasher::finish(&h) >> 1) as i64)
            }
            // ---------- std.io ----------
            "io.print" => {
                self.rt
                    .write_text(text(&a[0]))
                    .map_err(|e| rt(e.to_string(), span))?;
                Value::Unit
            }
            "io.eprint" => {
                self.rt.flush();
                eprintln!("{}", text(&a[0]));
                Value::Unit
            }
            "io.read_line" => {
                if IN_WORKER.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(rt(
                        "an isolated pod has no input to read: read it in the main program and pass it to the pod",
                        span,
                    ));
                }
                self.rt.flush();
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => self.none(),
                    Ok(_) => {
                        let line = line.strip_suffix('\n').unwrap_or(&line);
                        let line = line.strip_suffix('\r').unwrap_or(line);
                        self.some(Value::str(line))
                    }
                }
            }

            // ---------- std.fs ----------
            "fs.read_file" => match std::fs::read_to_string(text(&a[0])) {
                Ok(t) => self.ok(Value::str(&t)),
                Err(e) => self.err(Value::str(&io_error(e, text(&a[0])))),
            },
            "fs.write_file" | "fs.append_file" => {
                use std::io::Write;
                let path = text(&a[0]);
                let r = if name == "fs.write_file" {
                    std::fs::write(path, text(&a[1]))
                } else {
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .and_then(|mut f| f.write_all(text(&a[1]).as_bytes()))
                };
                match r {
                    Ok(()) => self.ok(Value::Unit),
                    Err(e) => self.err(Value::str(&io_error(e, path))),
                }
            }
            "fs.exists" => Value::Bool(std::path::Path::new(text(&a[0])).exists()),
            "fs.list_dir" => match std::fs::read_dir(text(&a[0])) {
                Ok(entries) => {
                    let mut names: Vec<String> = entries
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect();
                    names.sort();
                    self.ok(strs(names.iter().map(String::as_str)))
                }
                Err(e) => self.err(Value::str(&io_error(e, text(&a[0])))),
            },
            "fs.remove" => {
                let path = std::path::Path::new(text(&a[0]));
                // `symlink_metadata`: a link to a folder is removed as a
                // link (the folder stays), not as a folder.
                let is_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
                let r = if is_dir {
                    std::fs::remove_dir(path)
                } else {
                    std::fs::remove_file(path)
                };
                match r {
                    Ok(()) => self.ok(Value::Unit),
                    Err(e) => self.err(Value::str(&io_error(e, text(&a[0])))),
                }
            }

            // ---------- std.env ----------
            "env.args" => {
                let args = program_args();
                strs(args.iter().map(String::as_str))
            }
            "env.env" => match std::env::var(text(&a[0])) {
                Ok(v) => self.some(Value::str(&v)),
                Err(_) => self.none(),
            },

            // ---------- std.time ----------
            "time.now" => Value::Float(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0),
            ),
            "time.clock" => Value::Float(self.rt.start.elapsed().as_secs_f64()),
            "time.sleep" => {
                let s = float(&a[0]);
                if !(0.0..=1e9).contains(&s) {
                    return Err(rt(format!("can't sleep for {s} seconds"), span));
                }
                std::thread::sleep(std::time::Duration::from_secs_f64(s));
                Value::Unit
            }

            // ---------- std.pod ----------
            "pods.await_any" => {
                let cells: Vec<_> = items(&a[0], span)?
                    .iter()
                    .filter_map(|v| match v {
                        Value::Future(c) => Some(c),
                        _ => None,
                    })
                    .collect();
                if cells.is_empty() {
                    return Err(rt("`await_any` needs at least one future", span));
                }
                // Check them all, then wait a little; most pods take far
                // longer than this loop.
                loop {
                    if let Some(i) = cells.iter().position(|c| c.is_done()) {
                        let v = self.await_future(&cells[i], span)?;
                        return Ok(pair(Value::Int(i as i64), v));
                    }
                    cells[0].wait_done_for(std::time::Duration::from_millis(1));
                }
            }
            "pods.await_timeout" => {
                let Value::Future(cell) = &a[0] else {
                    return Err(rt("`await_timeout` needs a future", span));
                };
                let s = float(&a[1]).max(0.0);
                if cell.wait_done_for(std::time::Duration::from_secs_f64(s.min(1e9))) {
                    let v = self.await_future(cell, span)?;
                    self.some(v)
                } else {
                    self.none()
                }
            }
            "pods.cores" => Value::Int(
                std::thread::available_parallelism()
                    .map(|n| n.get() as i64)
                    .unwrap_or(1),
            ),
            other => return Err(rt(format!("no built-in `{other}`"), span)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // QA re-review of #21: the limit counted bytes, so "é" (2 bytes)
    // reached it at half the count the docs give.
    #[test]
    fn string_repeat_limit_counts_characters() {
        let span = Span::new(1, 1, 1);
        let max = MAX_REPEAT as i64;
        assert_eq!(string_repeat_count("é", max, span).ok(), Some(MAX_REPEAT));
        assert!(string_repeat_count("é", max + 1, span).is_err());
        assert_eq!(
            string_repeat_count("ab", max / 2, span).ok(),
            Some(MAX_REPEAT / 2)
        );
        assert!(string_repeat_count("ab", max / 2 + 1, span).is_err());
        assert_eq!(string_repeat_count("", i64::MAX, span).ok(), Some(0));
        assert!(string_repeat_count("", -1, span).is_err());
    }

    // Issue #39: shifts outside 0 to 63 are errors, never taken modulo 64.
    #[test]
    fn shift_amount_range() {
        assert_eq!(shift_amount(0), Ok(0));
        assert_eq!(shift_amount(63), Ok(63));
        assert!(shift_amount(64).is_err());
        assert!(shift_amount(-1).is_err());
        assert!(shift_amount(i64::MIN).is_err());
        assert!(shift_amount(i64::MAX).is_err());
    }
}
