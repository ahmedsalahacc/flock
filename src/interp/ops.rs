//! What operators and built-ins do with values: arithmetic, comparing,
//! indexing and going through elements. Used by every engine.

use super::*;

/// What a built-in goes through one element at a time.
pub(super) enum Elements {
    Array(Array),
    /// A range's ints, made as they're needed: building the array first
    /// would take 8 bytes for each.
    Range(i64, i64),
}

/// Like [`items`], for code that only goes through the elements in order.
pub(super) fn elements(v: &Value, span: Span) -> R<Elements> {
    match v {
        Value::Range(a, b) => {
            check_range(*a, *b, span)?;
            Ok(Elements::Range(*a, *a.max(b)))
        }
        v => items(v, span).map(Elements::Array),
    }
}

impl Elements {
    pub(super) fn len(&self) -> usize {
        match self {
            Elements::Array(a) => a.len(),
            Elements::Range(a, b) => (b - a) as usize,
        }
    }

    pub(super) fn get(&self, i: usize) -> Value {
        match self {
            Elements::Array(a) => a.get(i),
            Elements::Range(a, _) => Value::Int(a + i as i64),
        }
    }

    pub(super) fn first(&self) -> Option<Value> {
        (self.len() > 0).then(|| self.get(0))
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = Value> + '_ {
        (0..self.len()).map(|i| self.get(i))
    }
}

/// Built-ins only go through ranges up to a size, so a mistake like
/// `map(0..1_000_000_000_000, f)` is an error, not a program that never ends
/// or runs out of memory.
pub(super) fn check_range(a: i64, b: i64, span: Span) -> R<()> {
    let n = range_len(a, b).map_err(|e| rt(e, span))?;
    if n > 100_000_000 {
        return Err(rt(
            format!("this range has {n} numbers; built-ins go through at most 100000000 (a `for` loop has no limit)"),
            span,
        ));
    }
    Ok(())
}

/// The elements of an array (that same array, not a copy), a range, a
/// string, a map or a set, as an array.
pub(super) fn items(v: &Value, span: Span) -> R<Array> {
    match v {
        Value::Array(a) => Ok(a.clone()),
        Value::Range(a, b) => {
            check_range(*a, *b, span)?;
            Ok((*a..*b).map(Value::Int).collect())
        }
        Value::Str(s) => Ok(s.chars().map(|c| Value::str(&c.to_string())).collect()),
        // A map's `(key, value)` pairs and a set's values, in sorted order.
        Value::Map(m) => Ok(m
            .iter()
            .map(|(k, v)| Value::Tuple(Arc::new(vec![k.0.clone(), v.clone()])))
            .collect()),
        Value::Set(set) => Ok(set.iter().map(|k| k.0.clone()).collect()),
        other => Err(rt(
            format!(
                "expected an array, range or string, found {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// How many ints `a..b` holds. Errors when that doesn't fit in an int
/// (`b - a` would overflow).
pub(super) fn range_len(a: i64, b: i64) -> Result<i64, String> {
    match b.checked_sub(a) {
        Some(n) => Ok(n.max(0)),
        None => Err(format!(
            "the range {a}..{b} is too large: its length doesn't fit in an int"
        )),
    }
}

pub(super) fn check_index(i: &Value, len: usize) -> Result<usize, String> {
    match i {
        Value::Int(n) if *n >= 0 && (*n as usize) < len => Ok(*n as usize),
        Value::Int(n) => Err(format!("index {n} is out of bounds (length is {len})")),
        other => Err(format!(
            "an index must be an int, found {}",
            other.type_name()
        )),
    }
}

/// The error for `m[k]` when `k` isn't in `m`.
pub(super) fn missing_key(k: &Value) -> String {
    format!(
        "the key {} isn't in this map (use `get(m, k)` to get an Option instead)",
        k.repr()
    )
}

pub(super) fn index_value(t: &Value, i: &Value) -> Result<Value, String> {
    match t {
        Value::Map(m) => m
            .get(&Key(i.clone()))
            .cloned()
            .ok_or_else(|| missing_key(i)),
        Value::Array(items) => Ok(items.get(check_index(i, items.len())?)),
        Value::Str(s) => {
            let k = check_index(i, s.char_len())?;
            let mut buf = [0u8; 4];
            Ok(Value::str(
                s.char_at(k).expect("checked").encode_utf8(&mut buf),
            ))
        }
        Value::Range(a, b) => {
            let k = check_index(i, range_len(*a, *b)? as usize)?;
            Ok(Value::Int(a + k as i64))
        }
        other => Err(format!("cannot index into a {}", other.type_name())),
    }
}

/// Operators:
/// - int op int -> int for + - * %  (overflow is an error, not a wrap)
/// - `/` always returns a float: 10 / 4 == 2.5
/// - mixing int and float promotes to float
/// - `+` also joins two strings or two arrays
/// - `==`/`!=` work on any values; `<` etc. on numbers or strings
pub(super) fn binary(op: BinOp, a: Value, b: Value) -> Result<Value, String> {
    use Value::*;
    match op {
        BinOp::Eq => return Ok(Bool(a.equals(&b))),
        BinOp::NotEq => return Ok(Bool(!a.equals(&b))),
        BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            let ord = match (&a, &b) {
                (Int(x), Int(y)) => x.partial_cmp(y),
                (Str(x), Str(y)) => x.partial_cmp(y),
                (F32(x), F32(y)) => x.partial_cmp(y),
                (Int(_) | Float(_), Int(_) | Float(_)) => to_f64(&a).partial_cmp(&to_f64(&b)),
                _ => {
                    return Err(format!(
                        "cannot compare {} and {}",
                        a.type_name(),
                        b.type_name()
                    ))
                }
            };
            let Some(ord) = ord else {
                return Ok(Bool(false));
            }; // NaN
            use std::cmp::Ordering::*;
            return Ok(Bool(match op {
                BinOp::Lt => ord == Less,
                BinOp::Le => ord != Greater,
                BinOp::Gt => ord == Greater,
                _ => ord != Less,
            }));
        }
        _ => {}
    }
    match (a, b) {
        (Int(x), Int(y)) => match op {
            BinOp::Add => x
                .checked_add(y)
                .map(Int)
                .ok_or_else(|| "integer overflow".into()),
            BinOp::Sub => x
                .checked_sub(y)
                .map(Int)
                .ok_or_else(|| "integer overflow".into()),
            BinOp::Mul => x
                .checked_mul(y)
                .map(Int)
                .ok_or_else(|| "integer overflow".into()),
            BinOp::Div => {
                if y == 0 {
                    Err("division by zero".into())
                } else {
                    Ok(Float(x as f64 / y as f64))
                }
            }
            BinOp::Rem => {
                if y == 0 {
                    Err("division by zero".into())
                } else {
                    x.checked_rem(y)
                        .map(Int)
                        .ok_or_else(|| "integer overflow".into())
                }
            }
            _ => unreachable!(),
        },
        (Int(x), Float(y)) => float_op(op, x as f64, y),
        (Float(x), Int(y)) => float_op(op, x, y as f64),
        (Float(x), Float(y)) => float_op(op, x, y),
        // Floats follow IEEE 754, as on the GPU: dividing by zero gives
        // inf, -inf or NaN rather than an error.
        (F32(x), F32(y)) => Ok(F32(match op {
            BinOp::Add => x + y,
            BinOp::Sub => x - y,
            BinOp::Mul => x * y,
            BinOp::Div => x / y,
            BinOp::Rem => x % y,
            _ => unreachable!(),
        })),
        (Str(x), Str(y)) if op == BinOp::Add => Ok(Value::str(&format!("{x}{y}"))),
        (Array(mut x), Array(y)) if op == BinOp::Add => {
            x.extend(&y);
            Ok(Array(x))
        }
        (a, b) => Err(format!(
            "cannot apply `{}` to {} and {}",
            op.symbol(),
            a.type_name(),
            b.type_name()
        )),
    }
}

pub(super) fn to_f64(v: &Value) -> f64 {
    match v {
        Value::Int(n) => *n as f64,
        Value::Float(x) => *x,
        _ => f64::NAN,
    }
}

/// Float arithmetic follows IEEE 754 (as the GPU does): `1.0 / 0.0` is inf,
/// `0.0 / 0.0` and `1.0 % 0.0` are NaN. Only int `/` and `%` by zero are errors.
pub(super) fn float_op(op: BinOp, x: f64, y: f64) -> Result<Value, String> {
    Ok(Value::Float(match op {
        BinOp::Add => x + y,
        BinOp::Sub => x - y,
        BinOp::Mul => x * y,
        BinOp::Div => x / y,
        BinOp::Rem => x % y,
        _ => unreachable!(),
    }))
}

/// `len(v)`
pub(super) fn length(v: &Value, span: Span) -> R<Value> {
    match v {
        Value::Array(a) => Ok(Value::Int(a.len() as i64)),
        Value::Str(s) => Ok(Value::Int(s.char_len() as i64)),
        Value::Range(a, b) => Ok(Value::Int(range_len(*a, *b).map_err(|e| rt(e, span))?)),
        Value::Map(m) => Ok(Value::Int(m.len() as i64)),
        Value::Set(s) => Ok(Value::Int(s.len() as i64)),
        other => Err(rt(
            format!("`len` doesn't work on a {}", other.type_name()),
            span,
        )),
    }
}

/// Is this global the standard library's `list.concat`?
pub(super) fn is_concat(global: &Value) -> bool {
    matches!(global, Value::Func(c) if c.def.native == Some(Extern::ListConcat))
}

/// `-v`
pub(super) fn negate(v: &Value, span: Span) -> R<Value> {
    match v {
        Value::Int(n) => n
            .checked_neg()
            .map(Value::Int)
            .ok_or_else(|| rt("integer overflow", span)),
        Value::Float(x) => Ok(Value::Float(-x)),
        Value::F32(x) => Ok(Value::F32(-x)),
        v => Err(rt(format!("cannot negate a {}", v.type_name()), span)),
    }
}

/// A top-level constant that has no value to read.
pub(super) fn global_error(v: &Value, name: &str, span: Span) -> Ctrl {
    rt(
        match v {
            Value::Unsent => format!("`{name}` holds a future or a mailbox, which can't be used inside an isolated pod (pass an awaited value as an argument; for a mailbox, use `pod[thread]`)"),
            Value::NotUsed => format!("internal error: `{name}` wasn't sent to this isolated pod (this is a bug in Flock)"),
            _ => format!("`{name}` is used before `let {name} = ...` has run (move that line above this use)"),
        },
        span,
    )
}
