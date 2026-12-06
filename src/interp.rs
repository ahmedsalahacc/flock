//! Tree-walking interpreter. In later phases this is what runs a
//! standalone (same-thread) call.

use std::fmt;
use std::io::Write;

use crate::ast::{BinOp, Expr, ExprKind, Program, Stmt, UnOp};
use crate::error::FlockError;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Float(f64),
    /// The result of something that produces no value, like `show(...)`.
    Unit,
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(x) => {
                if x.is_finite() && x.fract() == 0.0 && x.abs() < 1e16 {
                    write!(f, "{x:.1}") // 3.0, not 3
                } else {
                    write!(f, "{x}")
                }
            }
            Value::Unit => write!(f, "()"),
        }
    }
}

impl Value {
    fn type_name(&self) -> &'static str {
        match self {
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Unit => "unit",
        }
    }
}

/// Runs programs. Output from `show` goes to `out` so tests and the
/// REPL can capture it.
pub struct Interpreter<W: Write> {
    out: W,
}

impl<W: Write> Interpreter<W> {
    pub fn new(out: W) -> Self {
        Interpreter { out }
    }

    pub fn run(&mut self, program: &Program) -> Result<Option<Value>, FlockError> {
        let mut last = None;
        for stmt in &program.stmts {
            match stmt {
                Stmt::Expr(e) => last = Some(self.eval(e)?),
            }
        }
        Ok(last)
    }

    pub fn eval(&mut self, expr: &Expr) -> Result<Value, FlockError> {
        match &expr.kind {
            ExprKind::Int(n) => Ok(Value::Int(*n)),
            ExprKind::Float(x) => Ok(Value::Float(*x)),
            ExprKind::Unary(UnOp::Neg, inner) => match self.eval(inner)? {
                Value::Int(n) => n
                    .checked_neg()
                    .map(Value::Int)
                    .ok_or_else(|| FlockError::runtime("integer overflow", expr.span)),
                Value::Float(x) => Ok(Value::Float(-x)),
                v => Err(FlockError::runtime(
                    format!("cannot negate a {}", v.type_name()),
                    expr.span,
                )),
            },
            ExprKind::Binary(op, a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                binary(*op, a, b).map_err(|msg| FlockError::runtime(msg, expr.span))
            }
            ExprKind::Call { name, args } => {
                let mut values = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                }
                self.call(name, values)
                    .map_err(|msg| FlockError::runtime(msg, expr.span))
            }
        }
    }

    fn call(&mut self, name: &str, args: Vec<Value>) -> Result<Value, String> {
        match name {
            "show" => {
                let parts: Vec<String> = args.iter().map(|v| v.to_string()).collect();
                writeln!(self.out, "{}", parts.join(" ")).map_err(|e| e.to_string())?;
                Ok(Value::Unit)
            }
            other => Err(format!("unknown function `{other}`")),
        }
    }
}

/// Arithmetic rules (Phase 0):
/// - int op int -> int for + - * %  (overflow is an error, not a wrap)
/// - `/` always returns a float: 10 / 4 == 2.5
/// - mixing int and float promotes to float
fn binary(op: BinOp, a: Value, b: Value) -> Result<Value, String> {
    use Value::*;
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
        },
        (Int(x), Float(y)) => float_op(op, x as f64, y),
        (Float(x), Int(y)) => float_op(op, x, y as f64),
        (Float(x), Float(y)) => float_op(op, x, y),
        (a, b) => Err(format!(
            "cannot apply `{}` to {} and {}",
            op.symbol(),
            a.type_name(),
            b.type_name()
        )),
    }
}

fn float_op(op: BinOp, x: f64, y: f64) -> Result<Value, String> {
    if matches!(op, BinOp::Div | BinOp::Rem) && y == 0.0 {
        return Err("division by zero".into());
    }
    Ok(Value::Float(match op {
        BinOp::Add => x + y,
        BinOp::Sub => x - y,
        BinOp::Mul => x * y,
        BinOp::Div => x / y,
        BinOp::Rem => x % y,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexer::lex, parser::parse};

    fn eval(src: &str) -> Result<Value, FlockError> {
        let prog = parse(lex(src).unwrap()).unwrap();
        Interpreter::new(Vec::new()).run(&prog).map(|v| v.unwrap())
    }

    #[test]
    fn arithmetic() {
        assert_eq!(eval("1 + 2 * 3").unwrap(), Value::Int(7));
        assert_eq!(eval("10 / 4").unwrap(), Value::Float(2.5));
        assert_eq!(eval("7 % 3").unwrap(), Value::Int(1));
        assert_eq!(eval("2 * 1.5").unwrap(), Value::Float(3.0));
        assert_eq!(eval("-(2 + 3)").unwrap(), Value::Int(-5));
    }

    #[test]
    fn errors() {
        assert!(eval("1 / 0").is_err());
        assert!(eval("9223372036854775807 + 1").is_err());
        assert!(eval("nope(1)").is_err());
    }

    #[test]
    fn show_output() {
        let prog = parse(lex("show(1, 2.0, 10 / 4)").unwrap()).unwrap();
        let mut out = Vec::new();
        Interpreter::new(&mut out).run(&prog).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "1 2.0 2.5\n");
    }
}
