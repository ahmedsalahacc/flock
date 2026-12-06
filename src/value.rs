//! Runtime values.
//!
//! Values behave as if copied: arrays and strings are shared behind `Rc`
//! and copied only when someone mutates them (copy-on-write). This is the
//! same rule pods will use: a pod always gets a snapshot.

use std::fmt;
use std::rc::Rc;

use crate::ast::{FnDef, StructLayout};

#[derive(Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(Rc<str>),
    Array(Rc<Vec<Value>>),
    /// `start..end`, end excluded. Lazy, so `0..1_000_000_000` costs nothing.
    Range(i64, i64),
    Struct(Rc<StructValue>),
    Func(Rc<Closure>),
    Builtin(&'static str),
    /// The result of something that produces no value, like `show(...)`.
    Unit,
}

/// A function value: a named `fn` or a lambda plus the values it captured.
pub struct Closure {
    pub def: Rc<FnDef>,
    /// Snapshot of the variables a lambda uses from where it was created,
    /// as (slot in the lambda's frame, value). Empty for top-level `fn`s.
    pub captured: Vec<(u32, Value)>,
}

/// A struct value. Fields are stored in declaration order.
#[derive(Clone)]
pub struct StructValue {
    pub layout: Rc<StructLayout>,
    pub fields: Vec<Value>,
}

impl Value {
    /// The name `type_of` returns: a built-in type or the struct's name.
    pub fn type_name(&self) -> String {
        match self {
            Value::Struct(s) => s.layout.name.clone(),
            other => other.kind_name().to_string(),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Value::Struct(_) => "struct",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Bool(_) => "bool",
            Value::Str(_) => "str",
            Value::Array(_) => "array",
            Value::Range(..) => "range",
            Value::Func(_) | Value::Builtin(_) => "function",
            Value::Unit => "unit",
        }
    }

    /// The checker guarantees conditions are bools.
    pub fn as_bool(&self) -> bool {
        matches!(self, Value::Bool(true))
    }

    pub fn str(s: &str) -> Value {
        Value::Str(Rc::from(s))
    }

    pub fn array(items: Vec<Value>) -> Value {
        Value::Array(Rc::new(items))
    }

    /// Deep equality. `1 == 1.0` is true.
    pub fn equals(&self, other: &Value) -> bool {
        use Value::*;
        match (self, other) {
            (Int(a), Int(b)) => a == b,
            (Float(a), Float(b)) => a == b,
            (Int(a), Float(b)) | (Float(b), Int(a)) => (*a as f64) == *b,
            (Bool(a), Bool(b)) => a == b,
            (Str(a), Str(b)) => a == b,
            (Array(a), Array(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.equals(y))
            }
            (Range(a, b), Range(c, d)) => a == c && b == d,
            (Range(..), Array(_)) | (Array(_), Range(..)) => {
                let (r, a) = if let Range(..) = self {
                    (self, other)
                } else {
                    (other, self)
                };
                let Range(s, e) = r else { unreachable!() };
                let Array(items) = a else { unreachable!() };
                let n = (e - s).max(0) as usize;
                items.len() == n
                    && items
                        .iter()
                        .enumerate()
                        .all(|(i, v)| v.equals(&Int(s + i as i64)))
            }
            (Struct(a), Struct(b)) => {
                Rc::ptr_eq(&a.layout, &b.layout)
                    && a.fields
                        .iter()
                        .zip(b.fields.iter())
                        .all(|(x, y)| x.equals(y))
            }
            (Func(a), Func(b)) => Rc::ptr_eq(a, b),
            (Builtin(a), Builtin(b)) => a == b,
            (Unit, Unit) => true,
            _ => false,
        }
    }

    /// How the value looks inside an array or the REPL: strings quoted.
    pub fn repr(&self) -> String {
        match self {
            Value::Str(s) => format!("{:?}", s.as_ref()),
            other => other.to_string(),
        }
    }
}

pub fn fmt_float(x: f64) -> String {
    if x.is_finite() && x.fract() == 0.0 && x.abs() < 1e16 {
        format!("{x:.1}") // 3.0, not 3
    } else {
        format!("{x}")
    }
}

/// How `show` prints a value: strings without quotes.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(x) => write!(f, "{}", fmt_float(*x)),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Str(s) => write!(f, "{s}"),
            Value::Array(items) => {
                let parts: Vec<String> = items.iter().map(Value::repr).collect();
                write!(f, "[{}]", parts.join(", "))
            }
            Value::Range(a, b) => write!(f, "{a}..{b}"),
            Value::Struct(s) => {
                let parts: Vec<String> = s
                    .layout
                    .fields
                    .iter()
                    .zip(s.fields.iter())
                    .map(|(n, v)| format!("{n}: {}", v.repr()))
                    .collect();
                if parts.is_empty() {
                    write!(f, "{} {{}}", s.layout.name)
                } else {
                    write!(f, "{} {{ {} }}", s.layout.name, parts.join(", "))
                }
            }
            Value::Func(c) => match &c.def.name {
                Some(n) => write!(f, "<fn {n}>"),
                None => write!(f, "<lambda>"),
            },
            Value::Builtin(n) => write!(f, "<builtin {n}>"),
            Value::Unit => write!(f, "()"),
        }
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.repr())
    }
}
