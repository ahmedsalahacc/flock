//! The standard library functions written in Rust: each `extern fn` in
//! `std/*.flk` runs the function here with the same (module-prefixed) name.
//! They're Rust for speed (sorting, splitting) or because Flock can't
//! express them (wrapping arithmetic, OS randomness).

use std::sync::Arc;

use super::{items, rt, Interpreter, R};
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
    "math.div",
    "math.mod",
    // std.random
    "random.mix",
    "random.random_seed",
];

pub fn exists(name: &str) -> bool {
    NAMES.contains(&name)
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

/// Orders two values of a `T: ord` type (ints, floats, f32s or strings).
/// Ints compare as ints: as floats, ones above 2^53 that differ can look equal.
fn compare(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => (**x).cmp(&**y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::F32(x), Value::F32(y)) => x.total_cmp(y),
        _ => float(a).total_cmp(&float(b)),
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
                let parts: Vec<String> = parts.iter().map(|v| v.to_string()).collect();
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

            // ---------- std.list ----------
            "list.sort" => {
                let mut v = items(&a[0], span)?.into_owned();
                v.sort_by(compare);
                Value::array(v)
            }
            "list.sort_by" => {
                let xs = items(&a[0], span)?.into_owned();
                let mut keyed = Vec::with_capacity(xs.len());
                for x in xs {
                    let k = self.call_value(a[1].clone(), vec![x.clone()], span)?;
                    keyed.push((k, x));
                }
                // Stable: equal keys keep their order.
                keyed.sort_by(|p, q| compare(&p.0, &q.0));
                Value::array(keyed.into_iter().map(|(_, x)| x).collect())
            }
            "list.reverse" => {
                let mut v = items(&a[0], span)?.into_owned();
                v.reverse();
                Value::array(v)
            }
            "list.slice" => {
                let v = items(&a[0], span)?;
                let (x, y) = bounds(int(&a[1]), int(&a[2]), v.len());
                Value::array(v[x..y].to_vec())
            }
            "list.concat" => {
                let mut v = items(&a[0], span)?.into_owned();
                v.extend(items(&a[1], span)?.iter().cloned());
                Value::array(v)
            }
            "list.zip" => {
                let (x, y) = (items(&a[0], span)?, items(&a[1], span)?);
                Value::array(
                    x.iter()
                        .zip(y.iter())
                        .map(|(p, q)| pair(p.clone(), q.clone()))
                        .collect(),
                )
            }
            "list.enumerate" => Value::array(
                items(&a[0], span)?
                    .iter()
                    .enumerate()
                    .map(|(i, x)| pair(Value::Int(i as i64), x.clone()))
                    .collect(),
            ),
            "list.any" | "list.all" | "list.find" | "list.index_of" => {
                let xs = items(&a[0], span)?.into_owned();
                let want = name != "list.all";
                for (i, x) in xs.into_iter().enumerate() {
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
                match xs.first() {
                    None | Some(Value::Int(_)) => {
                        let mut acc: i64 = start;
                        for x in xs.iter() {
                            let n = int(x);
                            acc = if sum {
                                acc.checked_add(n)
                            } else {
                                acc.checked_mul(n)
                            }
                            .ok_or_else(|| rt("integer overflow", span))?;
                        }
                        Value::Int(acc)
                    }
                    Some(Value::F32(_)) => {
                        let it = xs.iter().map(|x| float(x) as f32);
                        Value::F32(if sum { it.sum() } else { it.product() })
                    }
                    Some(_) => {
                        let it = xs.iter().map(float);
                        Value::Float(if sum { it.sum() } else { it.product() })
                    }
                }
            }
            "list.unique" => {
                let mut out: Vec<Value> = Vec::new();
                for x in items(&a[0], span)?.iter() {
                    if !out.iter().any(|y| y.equals(x)) {
                        out.push(x.clone());
                    }
                }
                Value::array(out)
            }
            "list.flatten" => {
                let mut out = Vec::new();
                for x in items(&a[0], span)?.iter() {
                    out.extend(items(x, span)?.iter().cloned());
                }
                Value::array(out)
            }
            "list.take" | "list.drop" => {
                let v = items(&a[0], span)?;
                let n = int(&a[1]).clamp(0, v.len() as i64) as usize;
                Value::array(if name == "list.take" {
                    v[..n].to_vec()
                } else {
                    v[n..].to_vec()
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
                Value::array(
                    v.chunks(n as usize)
                        .map(|c| Value::array(c.to_vec()))
                        .collect(),
                )
            }
            "list.set_at" => {
                let mut v = items(&a[0], span)?.into_owned();
                let i = int(&a[1]);
                if i < 0 || i as usize >= v.len() {
                    return Err(rt(
                        format!("index {i} is out of bounds (length is {})", v.len()),
                        span,
                    ));
                }
                v[i as usize] = a[2].clone();
                Value::array(v)
            }
            "list.repeat" => {
                let n = repeat_count(int(&a[1]), 1, "a value", span)?;
                Value::array(vec![a[0].clone(); n])
            }

            // ---------- std.map ----------
            "map.entries" => Value::array(items(&a[0], span)?.into_owned()),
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
            "math.log" | "math.log2" | "math.log10" => {
                let x = float(&a[0]);
                if x <= 0.0 {
                    return Err(rt(
                        format!("the log of {} isn't defined (it must be above 0)", a[0]),
                        span,
                    ));
                }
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
                if compare(&a[0], &a[1]).is_lt() {
                    a[1].clone()
                } else if compare(&a[0], &a[2]).is_gt() {
                    a[2].clone()
                } else {
                    a[0].clone()
                }
            }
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
}
