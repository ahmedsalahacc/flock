//! The standard library functions written in Rust: each `extern fn` in
//! `std/*.flk` runs the function here with the same (module-prefixed) name.
//! They're Rust for speed (sorting, splitting) or because Flock can't
//! express them (wrapping arithmetic, OS randomness).

use std::sync::Arc;

use super::pool::blocking;
use super::{check_circle, items, rt, Interpreter, Wait, R};
use crate::array::{Array, View};
use crate::builtins::Extern;
use crate::error::Span;
use crate::game::{self, sound, Scene};
use crate::mailbox::{CantSend, Mailbox};
use crate::shared::Shared;
use crate::value::{FutureCell, Key, Signal, Value};

/// `flock run main.flk a b`: the words after the file, for `env.args()`.
static ARGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn set_args(args: Vec<String>) {
    *ARGS.lock().unwrap_or_else(|e| e.into_inner()) = args;
}

pub fn program_args() -> Vec<String> {
    ARGS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Set in `flock __worker`: this process runs isolated pods, and its stdin
/// is the pipe their requests come in on, not the program's input.
static IN_WORKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_in_worker() {
    IN_WORKER.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// A Result for a file operation: `Ok(v)`, or `Err` with a message that
/// doesn't depend on the OS's wording.
pub(crate) fn io_error(e: std::io::Error, path: &str) -> String {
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

/// The checker allows nothing else there.
fn mailbox(v: &Value) -> &Arc<Mailbox> {
    match v {
        Value::Mailbox(m) => m,
        _ => unreachable!("a {} instead of a mailbox", v.type_name()),
    }
}

fn shared(v: &Value) -> &Shared {
    match v {
        Value::Shared(s) => s,
        _ => unreachable!("a {} instead of a `Shared`", v.type_name()),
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
    /// Takes the oldest message out, once there is one. `None`: the mailbox is
    /// closed and empty.
    pub(super) fn receive(&self, m: &Arc<Mailbox>, span: Span) -> R<Option<Value>> {
        self.not_in_update("use a mailbox", span)?;
        self.note_talk();
        loop {
            match m.try_recv() {
                (Some(message), _) => return Ok(Some(message)),
                (None, true) => return Ok(None),
                (None, false) => {}
            }
            if m.message_soon() {
                continue;
            }
            self.waiter(span).wait(Wait::Message(m.clone()), |stuck| {
                m.sleep_until_message(|| stuck.get().is_some())
            })?;
        }
    }

    /// This pod uses a mailbox or a `Shared`.
    #[inline]
    fn note_talk(&self) {
        match &self.me {
            Some(me) if !me.has_talked() => self.rt.pod_talks(me),
            _ => {}
        }
    }

    /// Changes a `Shared` with `f`, and gives the new value.
    fn update_shared(&mut self, s: &Shared, f: &Value, span: Span) -> R<Value> {
        let turn = s.turn();
        self.updating = Some(span);
        let new = self.call_each(f, [s.read()], span);
        self.updating = None;
        let new = new?;
        s.set(new.clone());
        drop(turn);
        Ok(new)
    }

    /// Runs the `extern fn` called `name` (module-prefixed).
    pub(super) fn call_extern(&mut self, name: Extern, args: Vec<Value>, span: Span) -> R<Value> {
        let a = &args;
        if let (Some(_), Some(what)) = (self.updating, name.not_in_an_update()) {
            self.not_in_update(what, span)?;
        }
        if name.talks() {
            self.note_talk();
        }
        Ok(match name {
            // ---------- std.string ----------
            Extern::StringSplit => {
                let (s, sep) = (text(&a[0]), text(&a[1]));
                if sep.is_empty() {
                    // Like `chars`: splitting on nothing gives each character.
                    Value::array(s.chars().map(|c| Value::str(&c.to_string())).collect())
                } else {
                    strs(s.split(sep))
                }
            }
            Extern::StringJoin => {
                let parts = items(&a[0], span)?;
                let parts: Vec<String> = match parts.view() {
                    View::Values(v) => v.iter().map(|v| v.to_string()).collect(),
                    _ => parts.iter().map(|v| v.to_string()).collect(),
                };
                Value::str(&parts.join(text(&a[1])))
            }
            Extern::StringTrim => Value::str(text(&a[0]).trim()),
            Extern::StringReplace => Value::str(&text(&a[0]).replace(text(&a[1]), text(&a[2]))),
            Extern::StringStartsWith => Value::Bool(text(&a[0]).starts_with(text(&a[1]))),
            Extern::StringEndsWith => Value::Bool(text(&a[0]).ends_with(text(&a[1]))),
            Extern::StringUpper => Value::str(&text(&a[0]).to_uppercase()),
            Extern::StringLower => Value::str(&text(&a[0]).to_lowercase()),
            Extern::StringRepeat => {
                let s = text(&a[0]);
                match string_repeat_count(s, int(&a[1]), span)? {
                    0 => Value::str(""),
                    n => Value::str(&s.repeat(n)),
                }
            }
            Extern::StringSlice => {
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
            Extern::StringFind => {
                let (s, part) = (text(&a[0]), text(&a[1]));
                match s.find(part) {
                    // A character position, like indexing.
                    Some(byte) => self.some(Value::Int(s[..byte].chars().count() as i64)),
                    None => self.none(),
                }
            }
            Extern::StringChars => Value::array(
                text(&a[0])
                    .chars()
                    .map(|c| Value::str(&c.to_string()))
                    .collect(),
            ),
            Extern::StringParseInt => {
                let s = text(&a[0]).trim();
                match s.replace('_', "").parse::<i64>() {
                    Ok(n) => self.ok(Value::Int(n)),
                    Err(_) => self.err(Value::str(&format!("not an int: {s:?}"))),
                }
            }
            Extern::StringParseFloat => {
                let s = text(&a[0]).trim();
                match s.replace('_', "").parse::<f64>() {
                    Ok(x) => self.ok(Value::Float(x)),
                    Err(_) => self.err(Value::str(&format!("not a number: {s:?}"))),
                }
            }
            Extern::StringCharCode => match text(&a[0]).chars().next() {
                Some(c) => Value::Int(c as i64),
                None => return Err(rt("`char_code` of an empty string", span)),
            },
            Extern::StringFromCharCode => match char::from_u32(int(&a[0]) as u32) {
                Some(c) => Value::str(&c.to_string()),
                None => return Err(rt(format!("{} isn't a character code", int(&a[0])), span)),
            },

            Extern::StringFixed | Extern::StringSci | Extern::StringFull => {
                use crate::value::NumFormat;
                let format = match name {
                    Extern::StringSci => NumFormat::Exp(None),
                    Extern::StringFull => NumFormat::Full,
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

            Extern::StringPadLeft | Extern::StringPadRight => {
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
                let align = if name == Extern::StringPadLeft {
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
            Extern::ListSort => Value::Array(items(&a[0], span)?.sorted(compare)),
            Extern::ListSortBy => {
                let xs = items(&a[0], span)?;
                let mut keyed = Vec::with_capacity(xs.len());
                for x in xs.iter() {
                    let k = self.call_each(&a[1], [x.clone()], span)?;
                    keyed.push((k, x));
                }
                // Stable: equal keys keep their order.
                keyed.sort_by(|p, q| compare(&p.0, &q.0));
                Value::Array(keyed.into_iter().map(|(_, x)| x).collect())
            }
            Extern::ListReverse => Value::Array(items(&a[0], span)?.reversed()),
            Extern::ListSlice => {
                let v = items(&a[0], span)?;
                let (x, y) = bounds(int(&a[1]), int(&a[2]), v.len());
                Value::Array(v.slice(x..y))
            }
            Extern::ListConcat => {
                let mut v = items(&a[0], span)?;
                v.extend(&items(&a[1], span)?);
                Value::Array(v)
            }
            Extern::ListZip => {
                let (x, y) = (items(&a[0], span)?, items(&a[1], span)?);
                Value::array(x.iter().zip(y.iter()).map(|(p, q)| pair(p, q)).collect())
            }
            Extern::ListEnumerate => Value::array(
                items(&a[0], span)?
                    .iter()
                    .enumerate()
                    .map(|(i, x)| pair(Value::Int(i as i64), x))
                    .collect(),
            ),
            Extern::ListAny | Extern::ListAll | Extern::ListFind | Extern::ListIndexOf => {
                // Borrowed, not copied: an answer at element i costs i steps.
                let xs = items(&a[0], span)?;
                let want = name != Extern::ListAll;
                for (i, x) in xs.iter().enumerate() {
                    let hit = match self.call_each(&a[1], [x.clone()], span)? {
                        Value::Bool(b) => b,
                        _ => false,
                    };
                    if hit == want {
                        return Ok(match name {
                            Extern::ListAny => Value::Bool(true),
                            Extern::ListAll => Value::Bool(false),
                            Extern::ListFind => self.some(x),
                            _ => self.some(Value::Int(i as i64)),
                        });
                    }
                }
                match name {
                    Extern::ListAny => Value::Bool(false),
                    Extern::ListAll => Value::Bool(true),
                    _ => self.none(),
                }
            }
            Extern::ListSum | Extern::ListProduct => {
                let xs = items(&a[0], span)?;
                let sum = name == Extern::ListSum;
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
            Extern::ListUnique => {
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
            Extern::ListFlatten => Value::Array(items(&a[0], span)?.flattened()),
            Extern::ListTake | Extern::ListDrop => {
                let v = items(&a[0], span)?;
                let n = int(&a[1]).clamp(0, v.len() as i64) as usize;
                Value::Array(if name == Extern::ListTake {
                    v.slice(0..n)
                } else {
                    v.slice(n..v.len())
                })
            }
            Extern::ListChunks => {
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
            Extern::ListSetAt => {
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
            Extern::ListRepeat => {
                let n = repeat_count(int(&a[1]), 1, "a value", span)?;
                Value::Array(Array::repeat(a[0].clone(), n))
            }

            // ---------- std.map ----------
            Extern::MapEntries => Value::Array(items(&a[0], span)?),
            Extern::MapMerge => match (&a[0], &a[1]) {
                // The second map's values win.
                (Value::Map(x), Value::Map(y)) => Value::Map(y.clone().union(x.clone())),
                _ => return Err(rt("`merge` needs two maps", span)),
            },
            Extern::MapFromEntries => {
                let mut m = imbl::OrdMap::new();
                for e in items(&a[0], span)?.iter() {
                    if let Value::Tuple(kv) = e {
                        m.insert(Key(kv[0].clone()), kv[1].clone());
                    }
                }
                Value::Map(m)
            }

            // ---------- std.math ----------
            Extern::MathFloor => Value::Float(float(&a[0]).floor()),
            Extern::MathCeil => Value::Float(float(&a[0]).ceil()),
            Extern::MathRound => Value::Float(float(&a[0]).round()),
            Extern::MathTrunc => Value::Float(float(&a[0]).trunc()),
            // IEEE 754: the log of 0 is -inf, of a negative number NaN.
            Extern::MathLog | Extern::MathLog2 | Extern::MathLog10 => {
                let x = float(&a[0]);
                Value::Float(match name {
                    Extern::MathLog => x.ln(),
                    Extern::MathLog2 => x.log2(),
                    _ => x.log10(),
                })
            }
            Extern::MathSin => Value::Float(float(&a[0]).sin()),
            Extern::MathCos => Value::Float(float(&a[0]).cos()),
            Extern::MathTan => Value::Float(float(&a[0]).tan()),
            Extern::MathAsin => Value::Float(float(&a[0]).asin()),
            Extern::MathAcos => Value::Float(float(&a[0]).acos()),
            Extern::MathAtan => Value::Float(float(&a[0]).atan()),
            Extern::MathAtan2 => Value::Float(float(&a[0]).atan2(float(&a[1]))),
            Extern::MathHypot => Value::Float(float(&a[0]).hypot(float(&a[1]))),
            Extern::MathClamp => {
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
            Extern::MathIsNan => Value::Bool(is_nan(&a[0])),
            Extern::MathIsInf => Value::Bool(float(&a[0]).is_infinite()),
            Extern::MathIsFinite => Value::Bool(float(&a[0]).is_finite()),
            Extern::MathSign => match &a[0] {
                Value::Int(n) => Value::Int(n.signum()),
                Value::F32(x) => Value::F32(if *x == 0.0 { 0.0 } else { x.signum() }),
                v => {
                    let x = float(v);
                    Value::Float(if x == 0.0 { 0.0 } else { x.signum() })
                }
            },
            Extern::MathDiv | Extern::MathMod => {
                let (x, y) = (int(&a[0]), int(&a[1]));
                if y == 0 {
                    return Err(rt("division by zero", span));
                }
                let r = if name == Extern::MathDiv {
                    x.checked_div_euclid(y)
                } else {
                    x.checked_rem_euclid(y)
                };
                Value::Int(r.ok_or_else(|| rt("integer overflow", span))?)
            }

            // ---------- std.bits ----------
            Extern::BitsBand => Value::Int(int(&a[0]) & int(&a[1])),
            Extern::BitsBor => Value::Int(int(&a[0]) | int(&a[1])),
            Extern::BitsBxor => Value::Int(int(&a[0]) ^ int(&a[1])),
            Extern::BitsBnot => Value::Int(!int(&a[0])),
            Extern::BitsShl | Extern::BitsShr | Extern::BitsUshr => {
                let (x, n) = (int(&a[0]), int(&a[1]));
                let n = shift_amount(n).map_err(|m| rt(m, span))?;
                Value::Int(match name {
                    Extern::BitsShl => x << n,
                    Extern::BitsShr => x >> n,
                    _ => ((x as u64) >> n) as i64,
                })
            }
            Extern::BitsWrappingAdd => Value::Int(int(&a[0]).wrapping_add(int(&a[1]))),
            Extern::BitsWrappingSub => Value::Int(int(&a[0]).wrapping_sub(int(&a[1]))),
            Extern::BitsWrappingMul => Value::Int(int(&a[0]).wrapping_mul(int(&a[1]))),
            Extern::BitsCountOnes => Value::Int(int(&a[0]).count_ones() as i64),
            Extern::BitsLeadingZeros => Value::Int(int(&a[0]).leading_zeros() as i64),
            Extern::BitsTrailingZeros => Value::Int(int(&a[0]).trailing_zeros() as i64),

            // ---------- std.random ----------
            Extern::RandomMix => {
                // SplitMix64: the next number and the next state.
                let state = (int(&a[0]) as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                pair(Value::Int((z >> 1) as i64), Value::Int(state as i64))
            }
            Extern::RandomRandomSeed => {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                let mut h = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(&(nanos, std::process::id(), self.thread_id), &mut h);
                let seed = (std::hash::Hasher::finish(&h) >> 1) as i64;
                // Pods run in any order, so only the main program's is recorded.
                Value::Int(match self.thread_id {
                    0 => game::record::seed(seed),
                    _ => seed,
                })
            }
            // ---------- std.io ----------
            Extern::IoPrint => {
                self.rt
                    .write_text(text(&a[0]))
                    .map_err(|e| rt(e.to_string(), span))?;
                Value::Unit
            }
            Extern::IoEprint => {
                self.rt.flush();
                eprintln!("{}", text(&a[0]));
                Value::Unit
            }
            Extern::IoReadLine => {
                if IN_WORKER.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(rt(
                        "an isolated pod has no input to read: read it in the main program and pass it to the pod",
                        span,
                    ));
                }
                self.rt.flush();
                let mut line = String::new();
                match blocking(|| std::io::stdin().read_line(&mut line)) {
                    Ok(0) | Err(_) => self.none(),
                    Ok(_) => {
                        let line = line.strip_suffix('\n').unwrap_or(&line);
                        let line = line.strip_suffix('\r').unwrap_or(line);
                        self.some(Value::str(line))
                    }
                }
            }

            // ---------- std.game ----------
            Extern::GameMeasure => {
                let size = game::text_size(text(&a[0]), float(&a[1]));
                let [width, height] = size.map_err(|e| rt(e, span))?;
                pair(Value::Float(width), Value::Float(height))
            }
            Extern::GameSavePicture => {
                let path = text(&a[0]);
                let saved = Scene::read(&a[1], &a[2])
                    .and_then(|scene| game::picture(&scene))
                    .and_then(|png| {
                        blocking(|| std::fs::write(path, png)).map_err(|e| io_error(e, path))
                    });
                match saved {
                    Ok(()) => self.ok(Value::Unit),
                    Err(e) => self.err(Value::str(&e)),
                }
            }
            Extern::GameOpen => {
                if self.me.is_some() || IN_WORKER.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(rt(super::WINDOW_IN_A_POD, span));
                }
                let Value::Struct(window) = &a[0] else {
                    unreachable!("a game.Window")
                };
                Scene::read(&a[0], &Value::array(Vec::new()))
                    .and_then(|scene| game::window::open(scene, text(&window.fields[0])))
                    .map_err(|e| rt(e, span))?;
                if let Some(warning) = game::record::opened() {
                    eprintln!("warning: {warning}");
                }
                Value::Unit
            }
            Extern::GameShowFrame => {
                Scene::read(&a[0], &a[1])
                    .and_then(game::window::show)
                    .map_err(|e| rt(e, span))?;
                Value::Unit
            }
            Extern::GameNextInput => {
                let input = game::record::input(game::window::next_input());
                let ints = |v: Vec<i64>| Value::array(v.into_iter().map(Value::Int).collect());
                let [x, y] = input.mouse.map(Value::Float);
                Value::Tuple(Arc::new(vec![
                    Value::Int(i64::from(input.updates)),
                    ints(input.keys.held),
                    ints(input.keys.pressed),
                    ints(input.keys.released),
                    pair(x, y),
                    Value::Float(input.scroll),
                ]))
            }
            Extern::GameClose => {
                game::window::close();
                if let Some(warning) = game::record::end(|| a[0].to_string()) {
                    eprintln!("warning: {warning}");
                }
                Value::Unit
            }
            Extern::GameReadImage => {
                let path = text(&a[0]);
                let image = blocking(|| std::fs::File::open(path))
                    .map_err(|e| io_error(e, path))
                    .and_then(|f| {
                        blocking(|| game::read_image(f)).map_err(|e| format!("{path}: {e}"))
                    });
                match image {
                    Ok(numbers) => {
                        self.ok(Value::Tuple(Arc::new(numbers.map(Value::Int).to_vec())))
                    }
                    Err(e) => self.err(Value::str(&e)),
                }
            }
            Extern::GameReadSound => match sound::load(text(&a[0])) {
                Ok((id, seconds)) => self.ok(pair(Value::Int(id), Value::Float(seconds))),
                Err(e) => self.err(Value::str(&e)),
            },
            Extern::GamePlaySound => {
                sound::play_one(&a[0]).map_err(|e| rt(e, span))?;
                Value::Unit
            }
            Extern::GamePlaySounds => {
                sound::play(&a[0]).map_err(|e| rt(e, span))?;
                Value::Unit
            }
            // ---------- std.fs ----------
            Extern::FsReadFile => match blocking(|| std::fs::read_to_string(text(&a[0]))) {
                Ok(t) => self.ok(Value::str(&t)),
                Err(e) => self.err(Value::str(&io_error(e, text(&a[0])))),
            },
            Extern::FsWriteFile | Extern::FsAppendFile => {
                use std::io::Write;
                let path = text(&a[0]);
                let r = blocking(|| {
                    if name == Extern::FsWriteFile {
                        std::fs::write(path, text(&a[1]))
                    } else {
                        std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(path)
                            .and_then(|mut f| f.write_all(text(&a[1]).as_bytes()))
                    }
                });
                match r {
                    Ok(()) => self.ok(Value::Unit),
                    Err(e) => self.err(Value::str(&io_error(e, path))),
                }
            }
            Extern::FsExists => {
                Value::Bool(blocking(|| std::path::Path::new(text(&a[0])).exists()))
            }
            Extern::FsListDir => match blocking(|| {
                std::fs::read_dir(text(&a[0])).map(|entries| {
                    entries
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect::<Vec<String>>()
                })
            }) {
                Ok(mut names) => {
                    names.sort();
                    self.ok(strs(names.iter().map(String::as_str)))
                }
                Err(e) => self.err(Value::str(&io_error(e, text(&a[0])))),
            },
            Extern::FsRemove => {
                let path = std::path::Path::new(text(&a[0]));
                // `symlink_metadata`: a link to a folder is removed as a
                // link (the folder stays), not as a folder.
                let r = blocking(|| {
                    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                        std::fs::remove_dir(path)
                    } else {
                        std::fs::remove_file(path)
                    }
                });
                match r {
                    Ok(()) => self.ok(Value::Unit),
                    Err(e) => self.err(Value::str(&io_error(e, text(&a[0])))),
                }
            }

            // ---------- std.env ----------
            Extern::EnvArgs => {
                let args = program_args();
                strs(args.iter().map(String::as_str))
            }
            Extern::EnvEnv => match std::env::var(text(&a[0])) {
                Ok(v) => self.some(Value::str(&v)),
                Err(_) => self.none(),
            },

            // ---------- std.time ----------
            Extern::TimeNow => Value::Float(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0),
            ),
            Extern::TimeClock => Value::Float(self.rt.start.elapsed().as_secs_f64()),
            Extern::TimeSleep => {
                let s = float(&a[0]);
                if !(0.0..=1e9).contains(&s) {
                    return Err(rt(format!("can't sleep for {s} seconds"), span));
                }
                blocking(|| std::thread::sleep(std::time::Duration::from_secs_f64(s)));
                Value::Unit
            }

            // ---------- std.mailbox ----------
            Extern::MailboxNew => {
                let size = int(&a[0]);
                if size < 1 {
                    let what = format!("a mailbox needs room for at least 1 message, not {size}");
                    return Err(rt(what, span));
                }
                self.rt.mailbox_made(span)?;
                Value::Mailbox(Arc::new(Mailbox::new(size as usize)))
            }
            Extern::MailboxSend => {
                let m = mailbox(&a[0]);
                let mut message = a[1].clone();
                loop {
                    message = match m.try_send(message) {
                        Ok(()) => break,
                        Err((CantSend::Full, message)) => message,
                        Err((CantSend::Closed, _)) => {
                            let what = "this mailbox is closed: nothing can be sent";
                            return Err(rt(what, span));
                        }
                    };
                    if m.room_soon() {
                        continue;
                    }
                    self.waiter(span).wait(Wait::Room(m.clone()), |stuck| {
                        m.sleep_until_room(|| stuck.get().is_some())
                    })?;
                }
                Value::Unit
            }
            Extern::MailboxRecv => match self.receive(mailbox(&a[0]), span)? {
                Some(message) => self.some(message),
                None => self.none(),
            },
            // 0: sent, 1: it's full, 2: it's closed.
            Extern::MailboxOffer => Value::Int(match mailbox(&a[0]).try_send(a[1].clone()) {
                Ok(()) => 0,
                Err((CantSend::Full, _)) => 1,
                Err((CantSend::Closed, _)) => 2,
            }),
            Extern::MailboxPoll => {
                let (message, closed) = mailbox(&a[0]).try_recv();
                let message = match message {
                    Some(message) => self.some(message),
                    None => self.none(),
                };
                pair(message, Value::Bool(closed))
            }
            Extern::MailboxClose => {
                mailbox(&a[0]).close();
                Value::Unit
            }

            // ---------- std.shared ----------
            Extern::SharedNew => {
                self.rt.pods_can_talk();
                Value::Shared(Arc::new(Shared::new(a[0].clone())))
            }
            Extern::SharedUpdate => {
                self.update_shared(shared(&a[0]), &a[1], span)?;
                Value::Unit
            }
            Extern::SharedUpdateGet => self.update_shared(shared(&a[0]), &a[1], span)?,
            Extern::SharedRead => shared(&a[0]).read(),

            // ---------- std.pod ----------
            Extern::PodsAwaitAny => {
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
                // This never runs one of them here, as `await` does:
                // another could be done first.
                let i = match cells.iter().position(|c| c.is_done()) {
                    Some(i) => i,
                    None => {
                        // With mailboxes, they can all wait for this pod.
                        if let (Some(me), true) = (&self.me, self.rt.pool.pods_talk()) {
                            let circle = |c| check_circle(me, c, span).err();
                            let circles: Option<Vec<_>> = cells.iter().map(circle).collect();
                            if let Some(e) = circles.and_then(|all| all.into_iter().next()) {
                                cells.iter().for_each(|c| c.set_awaited());
                                return Err(e.into());
                            }
                        }
                        let signal = Arc::new(Signal::default());
                        let wait = Wait::AnyPod(cells.clone(), signal.clone());
                        self.waiter(span)
                            .wait(wait, |_| FutureCell::sleep_until_any(&cells, &signal))?;
                        let first = cells.iter().position(|c| c.is_done());
                        first.expect("one is done")
                    }
                };
                let v = self.await_future(&cells[i], span)?;
                pair(Value::Int(i as i64), v)
            }
            Extern::PodsAwaitTimeout => {
                let Value::Future(cell) = &a[0] else {
                    return Err(rt("`await_timeout` needs a future", span));
                };
                let s = float(&a[1]).max(0.0);
                // Doesn't run the pod here, which could take longer.
                let limit = std::time::Duration::from_secs_f64(s.min(1e9));
                if cell.is_done() || blocking(|| cell.wait_done_for(limit)) {
                    let v = self.await_future(cell, span)?;
                    self.some(v)
                } else {
                    self.none()
                }
            }
            Extern::PodsCores => Value::Int(
                std::thread::available_parallelism()
                    .map(|n| n.get() as i64)
                    .unwrap_or(1),
            ),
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
