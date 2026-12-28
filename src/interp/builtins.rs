//! The built-in functions (`show`, `len`, `map`...). The standard library's
//! are in `stdlib.rs`.

use super::*;

impl Interpreter {
    // ---------- built-in functions ----------

    pub(super) fn call_builtin(&mut self, name: Builtin, args: Vec<Value>, span: Span) -> R<Value> {
        let num = |v: &Value| -> f64 {
            match v {
                Value::Int(n) => *n as f64,
                Value::Float(x) => *x,
                Value::F32(x) => *x as f64,
                _ => f64::NAN,
            }
        };
        match name {
            Builtin::Show => {
                let parts: Vec<String> = args.iter().map(|v| v.to_string()).collect();
                self.rt
                    .show_line(&parts.join(" "))
                    .map_err(|e| rt(e.to_string(), span))?;
                Ok(Value::Unit)
            }
            Builtin::PodId => Ok(Value::Int(std::process::id() as i64)),
            Builtin::Exit => {
                let code = match &args[0] {
                    Value::Int(n) => *n,
                    _ => 1,
                };
                // Linux and macOS keep only 8 bits of an exit status, so a
                // larger code could wrap around to 0 and look like success.
                if !(0..=255).contains(&code) {
                    return Err(rt(
                        format!("an exit code must be between 0 and 255, got {code}"),
                        span,
                    ));
                }
                // `flock test` runs every file in one process: ending it would
                // skip the rest and look like success. The test fails instead.
                if self.rt.testing.load(Ordering::Relaxed) {
                    return Err(rt(
                        format!("`exit({code})` was called while testing: a test (or the code a test file runs at the top) can't end the program"),
                        span,
                    ));
                }
                // Ends the process this code runs in: the whole program,
                // or just the pod for `pod[isolated]`.
                self.rt.flush();
                std::process::exit(code as i32)
            }
            Builtin::ThreadId => Ok(Value::Int(self.thread_id as i64)),
            Builtin::Clock => Ok(Value::Float(self.rt.start.elapsed().as_secs_f64())),
            Builtin::Len => match &args[0] {
                Value::Array(a) => Ok(Value::Int(a.len() as i64)),
                Value::Str(s) => Ok(Value::Int(s.char_len() as i64)),
                Value::Range(a, b) => Ok(Value::Int(range_len(*a, *b).map_err(|e| rt(e, span))?)),
                Value::Map(m) => Ok(Value::Int(m.len() as i64)),
                Value::Set(s) => Ok(Value::Int(s.len() as i64)),
                other => Err(rt(
                    format!("`len` doesn't work on a {}", other.type_name()),
                    span,
                )),
            },
            Builtin::Map => {
                let items = elements(&args[0], span)?;
                let mut out = Builder::new(items.len());
                for v in items.iter() {
                    out.push(self.call_value(args[1].clone(), vec![v], span)?);
                }
                Ok(Value::Array(out.finish()))
            }
            Builtin::Filter => {
                let items = elements(&args[0], span)?;
                let mut out = Builder::new(0);
                for v in items.iter() {
                    if self
                        .call_value(args[1].clone(), vec![v.clone()], span)?
                        .as_bool()
                    {
                        out.push(v);
                    }
                }
                Ok(Value::Array(out.finish()))
            }
            Builtin::Reduce => {
                let items = elements(&args[0], span)?;
                let Some(first) = items.first() else {
                    return Err(rt(
                        "`reduce` of an empty array (use `fold` with a starting value)",
                        span,
                    ));
                };
                // An f32 `+` or `*` reduction adds in a tree, the same way
                // pod[gpu] does: more accurate than one by one, and inline
                // and GPU results agree.
                if let (Value::F32(_), Value::Func(f)) = (&first, &args[1]) {
                    use crate::gpu::{lambda_reduction_op, tree_reduce_f32, RedOp};
                    if let Some(op @ (RedOp::Sum | RedOp::Product)) = lambda_reduction_op(&f.def) {
                        let xs = match &items {
                            Elements::Array(a) => crate::gpu::device::to_f32s(a).ok(),
                            Elements::Range(..) => None,
                        };
                        if let Some(xs) = xs {
                            return Ok(Value::F32(tree_reduce_f32(&xs, op)));
                        }
                    }
                }
                let mut acc = first;
                for v in items.iter().skip(1) {
                    acc = self.call_value(args[1].clone(), vec![acc, v], span)?;
                }
                Ok(acc)
            }
            Builtin::Fold => {
                let mut acc = args[1].clone();
                for v in elements(&args[0], span)?.iter() {
                    acc = self.call_value(args[2].clone(), vec![acc, v], span)?;
                }
                Ok(acc)
            }
            Builtin::Push => {
                let mut v = items(&args[0], span)?;
                v.push(args[1].clone());
                Ok(Value::Array(v))
            }
            Builtin::Str => Ok(Value::str(&args[0].to_string())),
            Builtin::Format => {
                let spec = match &args[1] {
                    Value::Str(s) => s.to_string(),
                    _ => String::new(),
                };
                let format = crate::value::Format::parse(&spec).map_err(|m| rt(m, span))?;
                format
                    .apply(&args[0])
                    .map(|s| Value::str(&s))
                    .ok_or_else(|| rt("a number format only works on a number", span))
            }
            Builtin::Int => match &args[0] {
                Value::Int(n) => Ok(Value::Int(*n)),
                Value::F32(x) => {
                    if x.is_finite() && x.abs() < 9.2e18 {
                        Ok(Value::Int(x.trunc() as i64))
                    } else {
                        Err(rt(
                            format!("cannot convert {} to int", crate::value::fmt_f32(*x)),
                            span,
                        ))
                    }
                }
                Value::Float(x) => {
                    if x.is_finite() && x.abs() < 9.2e18 {
                        Ok(Value::Int(x.trunc() as i64))
                    } else {
                        Err(rt(
                            format!("cannot convert {} to int", crate::value::fmt_float(*x)),
                            span,
                        ))
                    }
                }
                Value::Bool(b) => Ok(Value::Int(*b as i64)),
                Value::Str(s) => s
                    .trim()
                    .parse()
                    .map(Value::Int)
                    .map_err(|_| rt(format!("cannot convert \"{s}\" to int"), span)),
                other => Err(rt(
                    format!("cannot convert a {} to int", other.type_name()),
                    span,
                )),
            },
            Builtin::F32 => match &args[0] {
                Value::Str(s) => s
                    .trim()
                    .parse()
                    .map(Value::F32)
                    .map_err(|_| rt(format!("cannot convert \"{s}\" to f32"), span)),
                v => Ok(Value::F32(num(v) as f32)),
            },
            Builtin::Assert => match &args[0] {
                Value::Bool(true) => Ok(Value::Unit),
                _ => Err(rt("assertion failed", span)),
            },
            Builtin::AssertEq => {
                if args[0].equals(&args[1]) {
                    Ok(Value::Unit)
                } else {
                    Err(rt(
                        format!(
                            "assertion failed: {} is not equal to {}",
                            args[0].repr(),
                            args[1].repr()
                        ),
                        span,
                    ))
                }
            }
            Builtin::Set => Ok(Value::Set(
                elements(&args[0], span)?.iter().map(Key).collect(),
            )),
            Builtin::Get => match (&args[0], &args[1]) {
                (Value::Map(m), k) => Ok(match m.get(&Key(k.clone())) {
                    Some(v) => self.some(v.clone()),
                    None => self.none(),
                }),
                (other, _) => Err(rt(
                    format!("`get` needs a map, found a {}", other.type_name()),
                    span,
                )),
            },
            Builtin::Insert => {
                let mut args = args.into_iter();
                match (args.next(), args.next(), args.next()) {
                    (Some(Value::Map(m)), Some(k), Some(v)) => Ok(Value::Map(m.update(Key(k), v))),
                    (Some(Value::Set(s)), Some(x), None) => Ok(Value::Set(s.update(Key(x)))),
                    _ => Err(rt("`insert` needs (map, key, value) or (set, value)", span)),
                }
            }
            Builtin::Remove => match (&args[0], &args[1]) {
                (Value::Map(m), k) => Ok(Value::Map(m.without(&Key(k.clone())))),
                (Value::Set(s), x) => Ok(Value::Set(s.without(&Key(x.clone())))),
                (other, _) => Err(rt(
                    format!("`remove` needs a map or set, found a {}", other.type_name()),
                    span,
                )),
            },
            Builtin::Contains => Ok(Value::Bool(match (&args[0], &args[1]) {
                (Value::Map(m), k) => m.contains_key(&Key(k.clone())),
                (Value::Set(s), x) => s.contains(&Key(x.clone())),
                (Value::Str(s), Value::Str(part)) => s.contains(&**part),
                (Value::Array(a), x) => a.contains(x),
                (other, _) => {
                    return Err(rt(
                        format!("`contains` doesn't work on a {}", other.type_name()),
                        span,
                    ))
                }
            })),
            Builtin::Keys | Builtin::Values => match &args[0] {
                Value::Map(m) => Ok(Value::Array(if name == Builtin::Keys {
                    m.keys().map(|k| k.0.clone()).collect()
                } else {
                    m.values().cloned().collect()
                })),
                other => Err(rt(
                    format!("`{name}` needs a map, found a {}", other.type_name()),
                    span,
                )),
            },
            Builtin::Union | Builtin::Intersect | Builtin::Difference => match (&args[0], &args[1])
            {
                (Value::Set(a), Value::Set(b)) => Ok(Value::Set(match name {
                    Builtin::Union => a.clone().union(b.clone()),
                    Builtin::Intersect => a.clone().intersection(b.clone()),
                    _ => a.clone().relative_complement(b.clone()),
                })),
                _ => Err(rt(format!("`{name}` needs two sets"), span)),
            },
            Builtin::ZipWith => {
                let xs = elements(&args[0], span)?;
                let ys = elements(&args[1], span)?;
                if xs.len() != ys.len() {
                    return Err(rt(
                        format!(
                            "`zip_with` needs two arrays of the same length, got {} and {}",
                            xs.len(),
                            ys.len()
                        ),
                        span,
                    ));
                }
                let mut out = Builder::new(xs.len());
                for (x, y) in xs.iter().zip(ys.iter()) {
                    out.push(self.call_value(args[2].clone(), vec![x, y], span)?);
                }
                Ok(Value::Array(out.finish()))
            }
            Builtin::Float => match &args[0] {
                Value::Str(s) => s
                    .trim()
                    .parse()
                    .map(Value::Float)
                    .map_err(|_| rt(format!("cannot convert \"{s}\" to float"), span)),
                v => Ok(Value::Float(num(v))),
            },
            Builtin::Abs => match &args[0] {
                Value::Int(n) => n
                    .checked_abs()
                    .map(Value::Int)
                    .ok_or_else(|| rt("integer overflow", span)),
                Value::F32(x) => Ok(Value::F32(x.abs())),
                v => Ok(Value::Float(num(v).abs())),
            },
            // IEEE 754, as on the GPU: `sqrt` of a negative number is NaN.
            Builtin::Sqrt | Builtin::Exp if matches!(args[0], Value::F32(_)) => {
                let Value::F32(x) = args[0] else {
                    unreachable!()
                };
                Ok(Value::F32(if name == Builtin::Sqrt {
                    x.sqrt()
                } else {
                    x.exp()
                }))
            }
            Builtin::Sqrt => Ok(Value::Float(num(&args[0]).sqrt())),
            Builtin::Exp => Ok(Value::Float(num(&args[0]).exp())),
            Builtin::Pow => match (&args[0], &args[1]) {
                (Value::Int(b), Value::Int(e)) => {
                    if *e < 0 {
                        return Err(rt(
                            "negative exponent on ints; use floats, e.g. pow(2.0, -1)",
                            span,
                        ));
                    }
                    u32::try_from(*e)
                        .ok()
                        .and_then(|e| b.checked_pow(e))
                        .map(Value::Int)
                        .ok_or_else(|| rt("integer overflow", span))
                }
                (Value::F32(b), Value::F32(e)) => Ok(Value::F32(b.powf(*e))),
                (a, b) => Ok(Value::Float(num(a).powf(num(b)))),
            },
            Builtin::Min | Builtin::Max => {
                let (a, b) = (&args[0], &args[1]);
                if let (Value::Int(x), Value::Int(y)) = (a, b) {
                    return Ok(Value::Int(if name == Builtin::Min {
                        *x.min(y)
                    } else {
                        *x.max(y)
                    }));
                }
                if let (Value::F32(x), Value::F32(y)) = (a, b) {
                    return Ok(Value::F32(if name == Builtin::Min {
                        x.min(*y)
                    } else {
                        x.max(*y)
                    }));
                }
                let (x, y) = (num(a), num(b));
                Ok(Value::Float(if name == Builtin::Min {
                    x.min(y)
                } else {
                    x.max(y)
                }))
            }
            // The checker replaces it with the type's name.
            Builtin::TypeOf => Err(rt("`type_of` can only be called directly", span)),
        }
    }
}
