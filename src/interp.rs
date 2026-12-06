//! Tree-walking interpreter. This is what runs a standalone
//! (same-thread) call; later phases add `pod[...]` placements around it.
//!
//! Scoping rules (designed so functions are pure from the outside):
//! - Function parameters and `let` bindings are immutable; `var` is mutable.
//! - A `fn` sees its parameters, its own locals, other `fn`s and top-level
//!   `let` constants. It can NOT see top-level `var`s; pass them as arguments.
//! - A lambda captures a snapshot of the variables visible where it was
//!   created. It can read them but not assign to them (same rule as pods).

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::rc::Rc;

use crate::ast::*;
use crate::error::{FlockError, Span};
use crate::value::{Closure, Value};

/// Maximum nested function calls before reporting a stack overflow.
pub const MAX_DEPTH: usize = 10_000;

const BUILTINS: &[&str] = &[
    "show", "len", "map", "filter", "reduce", "fold", "push", "str", "int", "float", "abs", "sqrt",
    "exp", "pow", "min", "max", "type_of",
];

/// Non-error ways to leave a block.
enum Ctrl {
    Err(FlockError),
    Return(Value),
    Break(Span),
    Continue(Span),
}

impl From<FlockError> for Ctrl {
    fn from(e: FlockError) -> Self {
        Ctrl::Err(e)
    }
}

type R<T> = Result<T, Ctrl>;

fn rt(msg: impl Into<String>, span: Span) -> Ctrl {
    Ctrl::Err(FlockError::runtime(msg, span))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindKind {
    Let,
    Var,
    Captured,
}

#[derive(Clone)]
struct Binding {
    value: Value,
    kind: BindKind,
}

/// One function call's variables: a stack of block scopes.
struct Frame {
    scopes: Vec<HashMap<String, Binding>>,
}

pub struct Interpreter<W: Write> {
    out: W,
    /// Top-level `fn`s and top-level `let` constants: visible everywhere.
    globals: HashMap<String, Value>,
    /// Names of top-level `var`s, for a helpful error when a `fn` uses one.
    top_vars: HashSet<String>,
    /// frames[0] is the top level of the program.
    frames: Vec<Frame>,
}

impl<W: Write> Interpreter<W> {
    pub fn new(out: W) -> Self {
        Interpreter {
            out,
            globals: HashMap::new(),
            top_vars: HashSet::new(),
            frames: vec![Frame {
                scopes: vec![HashMap::new()],
            }],
        }
    }

    /// Run a whole program: top-level statements in order, then `main()` if
    /// the program defines one. Returns the value of the last statement.
    pub fn run(&mut self, program: &Program) -> Result<Option<Value>, FlockError> {
        self.run_inner(program, true)
    }

    /// Like `run`, but never calls `main` (for the REPL).
    pub fn run_repl(&mut self, program: &Program) -> Result<Option<Value>, FlockError> {
        self.run_inner(program, false)
    }

    fn run_inner(
        &mut self,
        program: &Program,
        call_main: bool,
    ) -> Result<Option<Value>, FlockError> {
        // Hoist functions so they can be called before their definition.
        let mut main_def = None;
        for stmt in &program.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                let name = def.name.clone().unwrap_or_default();
                if name == "main" {
                    main_def = Some(def.clone());
                }
                self.globals.insert(name, function_value(def));
            }
        }

        let mut last = None;
        for stmt in &program.stmts {
            match self.exec(stmt) {
                Ok(v) => last = Some(v),
                Err(c) => return Err(self.top_level_ctrl(c)),
            }
        }

        if let (true, Some(def)) = (call_main, main_def) {
            if !def.params.is_empty() {
                return Err(FlockError::runtime(
                    "`main` must not take parameters",
                    def.span,
                ));
            }
            let f = function_value(&def);
            match self.call_value(f, vec![], def.span) {
                Ok(_) => {}
                Err(c) => return Err(self.top_level_ctrl(c)),
            }
            last = None;
        }
        Ok(last)
    }

    fn top_level_ctrl(&mut self, c: Ctrl) -> FlockError {
        // Leave the interpreter usable (REPL) after an error.
        self.frames.truncate(1);
        self.frames[0].scopes.truncate(1);
        match c {
            Ctrl::Err(e) => e,
            Ctrl::Return(_) => {
                FlockError::runtime("`return` outside a function", Span::new(1, 1, 1))
            }
            Ctrl::Break(s) => FlockError::runtime("`break` outside a loop", s),
            Ctrl::Continue(s) => FlockError::runtime("`continue` outside a loop", s),
        }
    }

    // ---------- variables ----------

    fn frame(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("at least one frame")
    }

    fn in_top_frame(&self) -> bool {
        self.frames.len() == 1
    }

    fn declare(&mut self, name: &str, value: Value, kind: BindKind) {
        let at_top_scope = self.in_top_frame() && self.frames[0].scopes.len() == 1;
        if at_top_scope {
            if kind == BindKind::Var {
                self.globals.remove(name);
                self.top_vars.insert(name.to_string());
            } else {
                self.top_vars.remove(name);
                self.globals.insert(name.to_string(), value.clone());
            }
        }
        self.frame()
            .scopes
            .last_mut()
            .expect("scope")
            .insert(name.to_string(), Binding { value, kind });
    }

    fn lookup(&self, name: &str, span: Span) -> R<Value> {
        let frame = self.frames.last().expect("frame");
        for scope in frame.scopes.iter().rev() {
            if let Some(b) = scope.get(name) {
                return Ok(b.value.clone());
            }
        }
        if let Some(v) = self.globals.get(name) {
            return Ok(v.clone());
        }
        if let Some(b) = BUILTINS.iter().find(|b| **b == name) {
            return Ok(Value::Builtin(b));
        }
        if !self.in_top_frame() && self.top_vars.contains(name) {
            return Err(rt(
                format!("`{name}` is a top-level `var`; functions can only see top-level `let` constants (pass it as an argument)"),
                span,
            ));
        }
        Err(rt(format!("unknown name `{name}`"), span))
    }

    fn find_binding_mut(&mut self, name: &str) -> Option<&mut Binding> {
        let frame = self.frames.last_mut().expect("frame");
        frame.scopes.iter_mut().rev().find_map(|s| s.get_mut(name))
    }

    fn check_assignable(&mut self, name: &str, span: Span) -> R<()> {
        let in_top = self.in_top_frame();
        match self.find_binding_mut(name).map(|b| b.kind) {
            Some(BindKind::Var) => Ok(()),
            Some(BindKind::Let) => Err(rt(
                format!("cannot assign to `{name}`: it was declared with `let` (use `var` to make it mutable)"),
                span,
            )),
            Some(BindKind::Captured) => Err(rt(
                format!("cannot assign to `{name}` inside a lambda: lambdas capture values, not variables (return the new value instead)"),
                span,
            )),
            None if self.globals.contains_key(name) => Err(rt(
                format!("cannot assign to `{name}`: top-level `let` constants and functions are immutable"),
                span,
            )),
            None if !in_top && self.top_vars.contains(name) => Err(rt(
                format!("`{name}` is a top-level `var`; functions can't change it (return a new value instead)"),
                span,
            )),
            None => Err(rt(format!("unknown name `{name}`"), span)),
        }
    }

    fn assign(&mut self, target: &Expr, value: Value) -> R<()> {
        // Flatten `xs[i][j]` into base name + index list.
        let mut indices = Vec::new();
        let mut cur = target;
        let name = loop {
            match &cur.kind {
                ExprKind::Var(n) => break n.clone(),
                ExprKind::Index { target, index } => {
                    indices.push((index.as_ref(), cur.span));
                    cur = target;
                }
                _ => return Err(rt("invalid assignment target", target.span)),
            }
        };
        indices.reverse();
        self.check_assignable(&name, cur.span)?;

        let mut idx_values = Vec::with_capacity(indices.len());
        for (e, span) in indices {
            let i = self.eval(e)?;
            idx_values.push((i, span));
        }

        let binding = self.find_binding_mut(&name).expect("checked above");
        if idx_values.is_empty() {
            binding.value = value;
            return Ok(());
        }
        set_path(&mut binding.value, &idx_values, value)
    }

    // ---------- statements ----------

    fn exec(&mut self, stmt: &Stmt) -> R<Value> {
        match &stmt.kind {
            StmtKind::Let {
                name,
                mutable,
                value,
                ..
            } => {
                let v = self.eval(value)?;
                let kind = if *mutable {
                    BindKind::Var
                } else {
                    BindKind::Let
                };
                self.declare(name, v, kind);
                Ok(Value::Unit)
            }
            StmtKind::Assign { target, value } => {
                let v = self.eval(value)?;
                self.assign(target, v)?;
                Ok(Value::Unit)
            }
            StmtKind::Fn(def) => {
                // Already hoisted; re-register so the REPL can redefine.
                let name = def.name.clone().unwrap_or_default();
                self.globals.insert(name, function_value(def));
                Ok(Value::Unit)
            }
            StmtKind::Return(e) => {
                if self.in_top_frame() {
                    return Err(rt("`return` outside a function", stmt.span));
                }
                let v = match e {
                    Some(e) => self.eval(e)?,
                    None => Value::Unit,
                };
                Err(Ctrl::Return(v))
            }
            StmtKind::Break => Err(Ctrl::Break(stmt.span)),
            StmtKind::Continue => Err(Ctrl::Continue(stmt.span)),
            StmtKind::While { cond, body } => {
                loop {
                    let c = self.eval(cond)?;
                    if !self.truthy(&c, cond.span, "`while` condition")? {
                        break;
                    }
                    match self.block(body) {
                        Ok(_) | Err(Ctrl::Continue(_)) => {}
                        Err(Ctrl::Break(_)) => break,
                        Err(other) => return Err(other),
                    }
                }
                Ok(Value::Unit)
            }
            StmtKind::For { var, iter, body } => {
                let it = self.eval(iter)?;
                match it {
                    Value::Range(a, b) => {
                        for i in a..b {
                            if self.loop_body(var, Value::Int(i), body)? {
                                break;
                            }
                        }
                    }
                    Value::Array(items) => {
                        // Iterates over a snapshot: changing the array inside the loop
                        // doesn't change what the loop visits.
                        for v in items.iter() {
                            if self.loop_body(var, v.clone(), body)? {
                                break;
                            }
                        }
                    }
                    Value::Str(s) => {
                        for ch in s.chars() {
                            if self.loop_body(var, Value::str(&ch.to_string()), body)? {
                                break;
                            }
                        }
                    }
                    other => {
                        return Err(rt(
                            format!(
                                "cannot loop over a {} (use a range, array or string)",
                                other.type_name()
                            ),
                            iter.span,
                        ))
                    }
                }
                Ok(Value::Unit)
            }
            StmtKind::Expr(e) => self.eval(e),
        }
    }

    /// Runs one loop iteration. Returns true on `break`.
    fn loop_body(&mut self, var: &str, item: Value, body: &Block) -> R<bool> {
        self.frame().scopes.push(HashMap::new());
        self.declare(var, item, BindKind::Let);
        let r = self.block_stmts(body);
        self.frame().scopes.pop();
        match r {
            Ok(_) | Err(Ctrl::Continue(_)) => Ok(false),
            Err(Ctrl::Break(_)) => Ok(true),
            Err(other) => Err(other),
        }
    }

    /// Evaluate a block in a new scope. Its value is the value of its last
    /// statement if that is an expression, otherwise `()`.
    fn block(&mut self, block: &Block) -> R<Value> {
        self.frame().scopes.push(HashMap::new());
        let r = self.block_stmts(block);
        self.frame().scopes.pop();
        r
    }

    fn block_stmts(&mut self, block: &Block) -> R<Value> {
        let mut last = Value::Unit;
        for (i, stmt) in block.stmts.iter().enumerate() {
            let v = self.exec(stmt)?;
            let is_last = i + 1 == block.stmts.len();
            last = if is_last && matches!(stmt.kind, StmtKind::Expr(_)) {
                v
            } else {
                Value::Unit
            };
        }
        Ok(last)
    }

    // ---------- expressions ----------

    fn truthy(&self, v: &Value, span: Span, what: &str) -> R<bool> {
        match v {
            Value::Bool(b) => Ok(*b),
            other => Err(rt(
                format!("{what} must be a bool, found {}", other.type_name()),
                span,
            )),
        }
    }

    fn eval(&mut self, expr: &Expr) -> R<Value> {
        let span = expr.span;
        match &expr.kind {
            ExprKind::Int(n) => Ok(Value::Int(*n)),
            ExprKind::Float(x) => Ok(Value::Float(*x)),
            ExprKind::Bool(b) => Ok(Value::Bool(*b)),
            ExprKind::Str(s) => Ok(Value::Str(s.clone())),
            ExprKind::Var(name) => self.lookup(name, span),
            ExprKind::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for e in items {
                    out.push(self.eval(e)?);
                }
                Ok(Value::array(out))
            }
            ExprKind::Unary(UnOp::Neg, inner) => match self.eval(inner)? {
                Value::Int(n) => n
                    .checked_neg()
                    .map(Value::Int)
                    .ok_or_else(|| rt("integer overflow", span)),
                Value::Float(x) => Ok(Value::Float(-x)),
                v => Err(rt(format!("cannot negate a {}", v.type_name()), span)),
            },
            ExprKind::Unary(UnOp::Not, inner) => {
                let v = self.eval(inner)?;
                Ok(Value::Bool(!self.truthy(&v, span, "`not` operand")?))
            }
            ExprKind::Binary(op, a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                binary(*op, a, b).map_err(|msg| rt(msg, span))
            }
            ExprKind::Logical(op, a, b) => {
                let av = self.eval(a)?;
                let left = self.truthy(&av, span, "left side of `and`/`or`")?;
                match (op, left) {
                    (LogicOp::And, false) => Ok(Value::Bool(false)),
                    (LogicOp::Or, true) => Ok(Value::Bool(true)),
                    _ => {
                        let bv = self.eval(b)?;
                        Ok(Value::Bool(self.truthy(
                            &bv,
                            span,
                            "right side of `and`/`or`",
                        )?))
                    }
                }
            }
            ExprKind::Range(a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                match (a, b) {
                    (Value::Int(a), Value::Int(b)) => Ok(Value::Range(a, b)),
                    (a, b) => Err(rt(
                        format!(
                            "a range needs two ints, found {} and {}",
                            a.type_name(),
                            b.type_name()
                        ),
                        span,
                    )),
                }
            }
            ExprKind::Index { target, index } => {
                let t = self.eval(target)?;
                let i = self.eval(index)?;
                index_value(&t, &i).map_err(|m| rt(m, span))
            }
            ExprKind::Call { callee, args } => {
                let f = self.eval(callee)?;
                let mut values = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                }
                self.call_value(f, values, span)
            }
            ExprKind::Lambda(def) => {
                // Snapshot every variable visible right now.
                let mut captured = HashMap::new();
                let frame = self.frames.last().expect("frame");
                for scope in &frame.scopes {
                    for (k, b) in scope {
                        captured.insert(k.clone(), b.value.clone());
                    }
                }
                Ok(Value::Func(Rc::new(Closure {
                    def: def.clone(),
                    captured,
                })))
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                let c = self.eval(cond)?;
                if self.truthy(&c, cond.span, "`if` condition")? {
                    self.block(then)
                } else if let Some(e) = otherwise {
                    self.eval(e)
                } else {
                    Ok(Value::Unit)
                }
            }
            ExprKind::Block(b) => self.block(b),
        }
    }

    fn call_value(&mut self, f: Value, args: Vec<Value>, span: Span) -> R<Value> {
        match f {
            Value::Func(closure) => self.call_closure(&closure, args, span),
            Value::Builtin(name) => self.call_builtin(name, args, span),
            other => Err(rt(format!("a {} is not callable", other.type_name()), span)),
        }
    }

    fn call_closure(&mut self, closure: &Closure, args: Vec<Value>, span: Span) -> R<Value> {
        let def = &closure.def;
        if args.len() != def.params.len() {
            let what = match &def.name {
                Some(n) => format!("`{n}`"),
                None => "this lambda".to_string(),
            };
            return Err(rt(
                format!(
                    "{what} takes {} argument{}, but {} {} given",
                    def.params.len(),
                    if def.params.len() == 1 { "" } else { "s" },
                    args.len(),
                    if args.len() == 1 { "was" } else { "were" }
                ),
                span,
            ));
        }
        if self.frames.len() >= MAX_DEPTH {
            return Err(rt(
                format!("stack overflow: more than {MAX_DEPTH} nested calls (infinite recursion?)"),
                span,
            ));
        }

        let mut base: HashMap<String, Binding> = closure
            .captured
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    Binding {
                        value: v.clone(),
                        kind: BindKind::Captured,
                    },
                )
            })
            .collect();
        for (p, v) in def.params.iter().zip(args) {
            base.insert(
                p.name.clone(),
                Binding {
                    value: v,
                    kind: BindKind::Let,
                },
            );
        }
        self.frames.push(Frame {
            scopes: vec![base, HashMap::new()],
        });
        let r = self.block_stmts(&def.body);
        self.frames.pop();
        match r {
            Err(Ctrl::Return(v)) => Ok(v),
            // Lambdas return their last expression implicitly: `(x) => x * 2`.
            Ok(v) if def.name.is_none() => Ok(v),
            Ok(Value::Unit) => Ok(Value::Unit),
            // A named `fn` must say `return`. Ending on a value is almost
            // certainly a forgotten `return`, so it's an error, not a silent ().
            Ok(_) => {
                let name = def.name.as_deref().unwrap_or("function");
                let span = def.body.stmts.last().map_or(def.span, |s| s.span);
                Err(rt(
                    format!("`{name}` ends with a value but doesn't return it: functions need an explicit `return` (write `return` before this line)"),
                    span,
                ))
            }
            Err(Ctrl::Break(s)) => Err(rt("`break` outside a loop", s)),
            Err(Ctrl::Continue(s)) => Err(rt("`continue` outside a loop", s)),
            Err(e) => Err(e),
        }
    }

    // ---------- built-in functions ----------

    fn call_builtin(&mut self, name: &str, args: Vec<Value>, span: Span) -> R<Value> {
        let arity = |n: usize| -> R<()> {
            if args.len() == n {
                Ok(())
            } else {
                Err(rt(
                    format!(
                        "`{name}` takes {n} argument{}, but {} {} given",
                        if n == 1 { "" } else { "s" },
                        args.len(),
                        if args.len() == 1 { "was" } else { "were" }
                    ),
                    span,
                ))
            }
        };
        let num = |v: &Value, what: &str| -> R<f64> {
            match v {
                Value::Int(n) => Ok(*n as f64),
                Value::Float(x) => Ok(*x),
                other => Err(rt(
                    format!(
                        "`{name}` needs a number for {what}, found {}",
                        other.type_name()
                    ),
                    span,
                )),
            }
        };

        match name {
            "show" => {
                let parts: Vec<String> = args.iter().map(|v| v.to_string()).collect();
                writeln!(self.out, "{}", parts.join(" ")).map_err(|e| rt(e.to_string(), span))?;
                Ok(Value::Unit)
            }
            "len" => {
                arity(1)?;
                match &args[0] {
                    Value::Array(a) => Ok(Value::Int(a.len() as i64)),
                    Value::Str(s) => Ok(Value::Int(s.chars().count() as i64)),
                    Value::Range(a, b) => Ok(Value::Int((b - a).max(0))),
                    other => Err(rt(
                        format!("`len` doesn't work on a {}", other.type_name()),
                        span,
                    )),
                }
            }
            "map" => {
                arity(2)?;
                let items = self.items(&args[0], name, span)?;
                let mut out = Vec::with_capacity(items.len());
                for v in items {
                    out.push(self.call_value(args[1].clone(), vec![v], span)?);
                }
                Ok(Value::array(out))
            }
            "filter" => {
                arity(2)?;
                let items = self.items(&args[0], name, span)?;
                let mut out = Vec::new();
                for v in items {
                    let keep = self.call_value(args[1].clone(), vec![v.clone()], span)?;
                    if self.truthy(&keep, span, "`filter` function result")? {
                        out.push(v);
                    }
                }
                Ok(Value::array(out))
            }
            "reduce" => {
                arity(2)?;
                let items = self.items(&args[0], name, span)?;
                let mut it = items.into_iter();
                let Some(mut acc) = it.next() else {
                    return Err(rt(
                        "`reduce` of an empty array (use `fold` with a starting value)",
                        span,
                    ));
                };
                for v in it {
                    acc = self.call_value(args[1].clone(), vec![acc, v], span)?;
                }
                Ok(acc)
            }
            "fold" => {
                arity(3)?;
                let items = self.items(&args[0], name, span)?;
                let mut acc = args[1].clone();
                for v in items {
                    acc = self.call_value(args[2].clone(), vec![acc, v], span)?;
                }
                Ok(acc)
            }
            "push" => {
                arity(2)?;
                let mut items = self.items(&args[0], name, span)?;
                items.push(args[1].clone());
                Ok(Value::array(items))
            }
            "str" => {
                arity(1)?;
                Ok(Value::str(&args[0].to_string()))
            }
            "int" => {
                arity(1)?;
                match &args[0] {
                    Value::Int(n) => Ok(Value::Int(*n)),
                    Value::Float(x) => {
                        if x.is_finite() && x.abs() < 9.2e18 {
                            Ok(Value::Int(x.trunc() as i64))
                        } else {
                            Err(rt(format!("cannot convert {x} to int"), span))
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
                }
            }
            "float" => {
                arity(1)?;
                match &args[0] {
                    Value::Str(s) => s
                        .trim()
                        .parse()
                        .map(Value::Float)
                        .map_err(|_| rt(format!("cannot convert \"{s}\" to float"), span)),
                    v => Ok(Value::Float(num(v, "its argument")?)),
                }
            }
            "abs" => {
                arity(1)?;
                match &args[0] {
                    Value::Int(n) => n
                        .checked_abs()
                        .map(Value::Int)
                        .ok_or_else(|| rt("integer overflow", span)),
                    v => Ok(Value::Float(num(v, "its argument")?.abs())),
                }
            }
            "sqrt" => {
                arity(1)?;
                let x = num(&args[0], "its argument")?;
                if x < 0.0 {
                    return Err(rt(
                        format!("`sqrt` of a negative number ({})", args[0]),
                        span,
                    ));
                }
                Ok(Value::Float(x.sqrt()))
            }
            "exp" => {
                arity(1)?;
                Ok(Value::Float(num(&args[0], "its argument")?.exp()))
            }
            "pow" => {
                arity(2)?;
                match (&args[0], &args[1]) {
                    (Value::Int(b), Value::Int(e)) if *e >= 0 => u32::try_from(*e)
                        .ok()
                        .and_then(|e| b.checked_pow(e))
                        .map(Value::Int)
                        .ok_or_else(|| rt("integer overflow", span)),
                    (a, b) => Ok(Value::Float(
                        num(a, "the base")?.powf(num(b, "the exponent")?),
                    )),
                }
            }
            "min" | "max" => {
                arity(2)?;
                let (a, b) = (&args[0], &args[1]);
                let less = match (a, b) {
                    (Value::Int(x), Value::Int(y)) => x < y,
                    _ => num(a, "argument 1")? < num(b, "argument 2")?,
                };
                let pick_a = if name == "min" { less } else { !less };
                Ok(if pick_a { a.clone() } else { b.clone() })
            }
            "type_of" => {
                arity(1)?;
                Ok(Value::str(args[0].type_name()))
            }
            other => Err(rt(format!("unknown function `{other}`"), span)),
        }
    }

    /// The elements of an array, range or string, for `map`/`filter`/etc.
    fn items(&self, v: &Value, fname: &str, span: Span) -> R<Vec<Value>> {
        match v {
            Value::Array(a) => Ok(a.as_ref().clone()),
            Value::Range(a, b) => {
                if b - a > 100_000_000 {
                    return Err(rt("range is too large to turn into an array", span));
                }
                Ok((*a..*b).map(Value::Int).collect())
            }
            Value::Str(s) => Ok(s.chars().map(|c| Value::str(&c.to_string())).collect()),
            other => Err(rt(
                format!(
                    "`{fname}` needs an array, range or string, found {}",
                    other.type_name()
                ),
                span,
            )),
        }
    }
}

fn function_value(def: &Rc<FnDef>) -> Value {
    Value::Func(Rc::new(Closure {
        def: def.clone(),
        captured: HashMap::new(),
    }))
}

fn check_index(i: &Value, len: usize) -> Result<usize, String> {
    match i {
        Value::Int(n) if *n >= 0 && (*n as usize) < len => Ok(*n as usize),
        Value::Int(n) => Err(format!("index {n} is out of bounds (length is {len})")),
        other => Err(format!(
            "an index must be an int, found {}",
            other.type_name()
        )),
    }
}

fn index_value(t: &Value, i: &Value) -> Result<Value, String> {
    match t {
        Value::Array(items) => Ok(items[check_index(i, items.len())?].clone()),
        Value::Str(s) => {
            let n = s.chars().count();
            let k = check_index(i, n)?;
            Ok(Value::str(&s.chars().nth(k).expect("checked").to_string()))
        }
        Value::Range(a, b) => {
            let k = check_index(i, (b - a).max(0) as usize)?;
            Ok(Value::Int(a + k as i64))
        }
        other => Err(format!("cannot index into a {}", other.type_name())),
    }
}

/// `xs[i][j] = v`, copying shared arrays only where needed (copy-on-write).
fn set_path(target: &mut Value, path: &[(Value, Span)], value: Value) -> R<()> {
    let (idx, span) = &path[0];
    match target {
        Value::Array(rc) => {
            let k = check_index(idx, rc.len()).map_err(|m| rt(m, *span))?;
            let items = Rc::make_mut(rc);
            if path.len() == 1 {
                items[k] = value;
                Ok(())
            } else {
                set_path(&mut items[k], &path[1..], value)
            }
        }
        other => Err(rt(
            format!(
                "can only assign to elements of an array, not a {}",
                other.type_name()
            ),
            *span,
        )),
    }
}

/// Operators:
/// - int op int -> int for + - * %  (overflow is an error, not a wrap)
/// - `/` always returns a float: 10 / 4 == 2.5
/// - mixing int and float promotes to float
/// - `+` also joins two strings or two arrays
/// - `==`/`!=` work on any values; `<` etc. on numbers or strings
fn binary(op: BinOp, a: Value, b: Value) -> Result<Value, String> {
    use Value::*;
    match op {
        BinOp::Eq => return Ok(Bool(a.equals(&b))),
        BinOp::NotEq => return Ok(Bool(!a.equals(&b))),
        BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            let ord = match (&a, &b) {
                (Int(x), Int(y)) => x.partial_cmp(y),
                (Str(x), Str(y)) => x.partial_cmp(y),
                (Int(_) | Float(_), Int(_) | Float(_)) => to_f64(&a).partial_cmp(&to_f64(&b)),
                _ => {
                    return Err(format!(
                        "cannot compare {} and {} with `{}`",
                        a.type_name(),
                        b.type_name(),
                        op.symbol()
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
        (Str(x), Str(y)) if op == BinOp::Add => Ok(Value::str(&format!("{x}{y}"))),
        (Array(x), Array(y)) if op == BinOp::Add => {
            let mut v = x.as_ref().clone();
            v.extend(y.iter().cloned());
            Ok(Value::array(v))
        }
        (a, b) => {
            let hint = if matches!(a, Str(_)) || matches!(b, Str(_)) {
                " (use str(x) to turn a value into a string)"
            } else {
                ""
            };
            Err(format!(
                "cannot apply `{}` to {} and {}{hint}",
                op.symbol(),
                a.type_name(),
                b.type_name()
            ))
        }
    }
}

fn to_f64(v: &Value) -> f64 {
    match v {
        Value::Int(n) => *n as f64,
        Value::Float(x) => *x,
        _ => f64::NAN,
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
        _ => unreachable!(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexer::lex, parser::parse};

    fn run(src: &str) -> Result<String, FlockError> {
        let prog = parse(lex(src)?)?;
        let mut out = Vec::new();
        Interpreter::new(&mut out).run(&prog)?;
        Ok(String::from_utf8(out).unwrap())
    }

    fn eval(src: &str) -> Value {
        let prog = parse(lex(src).unwrap()).unwrap();
        Interpreter::new(Vec::new()).run(&prog).unwrap().unwrap()
    }

    #[test]
    fn arithmetic() {
        assert!(eval("1 + 2 * 3").equals(&Value::Int(7)));
        assert!(eval("10 / 4").equals(&Value::Float(2.5)));
        assert!(eval("\"a\" + \"b\"").equals(&Value::str("ab")));
        assert!(eval("[1] + [2]").equals(&Value::array(vec![Value::Int(1), Value::Int(2)])));
    }

    #[test]
    fn functions_and_recursion() {
        let src =
            "fn fib(n) { return if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }\nshow(fib(15))";
        assert_eq!(run(src).unwrap(), "610\n");
    }

    #[test]
    fn main_is_called() {
        assert_eq!(run("fn main() { show(\"hi\") }").unwrap(), "hi\n");
    }

    #[test]
    fn lambdas_capture_snapshots() {
        let src = "var k = 1\nlet f = (x) => x + k\nk = 100\nshow(f(1))";
        assert_eq!(run(src).unwrap(), "2\n");
    }

    #[test]
    fn copy_on_write() {
        let src = "var a = [1, 2]\nvar b = a\nb[0] = 9\nshow(a, b)";
        assert_eq!(run(src).unwrap(), "[1, 2] [9, 2]\n");
    }

    #[test]
    fn scoping_errors() {
        assert!(run("let x = 1\nx = 2").is_err());
        assert!(run("var c = 0\nfn f() { c }\nf()").is_err());
        assert!(run("var c = 0\nlet f = () => { c = 1 }\nf()").is_err());
        assert!(run("if true { let y = 1 }\nshow(y)").is_err());
    }

    #[test]
    fn deep_recursion_is_an_error_not_a_crash() {
        let r = std::thread::Builder::new()
            .stack_size(crate::STACK_SIZE)
            .spawn(|| run("fn f(n) { f(n + 1) }\nf(0)").is_err())
            .unwrap()
            .join()
            .unwrap();
        assert!(r);
    }
}
