//! Tree-walking interpreter. This is what runs a standalone
//! (same-thread) call; later phases add `pod[...]` placements around it.
//!
//! It only runs programs that passed the checker, so it can trust that
//! names are resolved to slots, types match and scoping rules hold. It still
//! reports the errors only visible at run time: division by zero, overflow,
//! out-of-bounds indexes, bad conversions and runaway recursion.

use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::ast::*;
use crate::error::{FlockError, Span};
use crate::value::{Closure, FutureCell, StructValue, Value};

/// Native stack reserved for each pod thread (reserved, not committed).
pub const POD_STACK_SIZE: usize = 512 * 1024 * 1024;

/// State shared by the main interpreter and every pod it starts.
pub struct Runtime {
    /// Where `show` writes. Locked per line, so lines from pods never mix.
    out: Mutex<Box<dyn Write + Send>>,
    next_pod: AtomicU64,
    /// Pods that have been started, so the program can wait for them at the end.
    running: Mutex<Vec<(Arc<FutureCell>, JoinHandle<()>)>>,
    /// `flock run --trace`: log when pods start, finish and are awaited.
    trace: bool,
    start: Instant,
}

impl Runtime {
    pub fn new(out: Box<dyn Write + Send>, trace: bool) -> Arc<Runtime> {
        Arc::new(Runtime {
            out: Mutex::new(out),
            next_pod: AtomicU64::new(1),
            running: Mutex::new(Vec::new()),
            trace,
            start: Instant::now(),
        })
    }

    fn trace(&self, msg: impl FnOnce() -> String) {
        if self.trace {
            let ms = self.start.elapsed().as_secs_f64() * 1000.0;
            eprintln!("[trace {ms:8.1} ms] {}", msg());
        }
    }

    /// Wait for every pod that is still running (including pods started by
    /// pods). Errors from pods nobody awaited are reported as warnings.
    pub fn wait_for_pods(&self) {
        loop {
            let batch =
                std::mem::take(&mut *self.running.lock().unwrap_or_else(|e| e.into_inner()));
            if batch.is_empty() {
                return;
            }
            for (cell, handle) in batch {
                let _ = handle.join();
                if !cell.was_awaited() {
                    if let Some(e) = cell.error() {
                        eprintln!(
                            "warning: pod[{}] #{} (`{}`, started at line {}) failed and was never awaited: {} (at line {}, column {})",
                            cell.kind.name(),
                            cell.id,
                            cell.what,
                            cell.span.line,
                            e.message,
                            e.span.line,
                            e.span.col
                        );
                    }
                }
            }
        }
    }
}

/// Maximum nested function calls before reporting a stack overflow.
pub const MAX_DEPTH: usize = 10_000;

/// Non-error ways to leave a block.
enum Ctrl {
    // Boxed so `Result<Value, Ctrl>` stays small on the hot path.
    Err(Box<FlockError>),
    Return(Value),
    Break,
    Continue,
}

impl From<FlockError> for Ctrl {
    fn from(e: FlockError) -> Self {
        Ctrl::Err(Box::new(e))
    }
}

type R<T> = Result<T, Ctrl>;

fn rt(msg: impl Into<String>, span: Span) -> Ctrl {
    Ctrl::Err(Box::new(FlockError::runtime(msg, span)))
}

/// One interpreter runs on one thread: the main program, or one pod.
pub struct Interpreter {
    rt: Arc<Runtime>,
    /// Functions and top-level `let` constants. A pod gets a snapshot.
    globals: Vec<Value>,
    /// One frame of local slots per active call; frames[0] is the top level.
    frames: Vec<Vec<Value>>,
    /// Exact type names for `type_of(...)` calls, from the checker.
    type_names: Arc<Vec<Arc<str>>>,
    /// 0 for the main program, the pod number inside a pod.
    thread_id: u64,
}

impl Interpreter {
    pub fn new(rt: Arc<Runtime>) -> Self {
        Interpreter {
            rt,
            globals: Vec::new(),
            frames: vec![Vec::new()],
            type_names: Arc::new(Vec::new()),
            thread_id: 0,
        }
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.rt
    }

    /// Run a checked program. `global_count`, `top_slots` and `type_names`
    /// come from the checker; `main` is the global slot of `fn main`, if it
    /// should be called.
    pub fn run(
        &mut self,
        program: &Program,
        global_count: u32,
        top_slots: u32,
        type_names: Vec<Arc<str>>,
        main: Option<u32>,
    ) -> Result<Option<Value>, FlockError> {
        self.type_names = Arc::new(type_names);
        self.globals.resize(global_count as usize, Value::Unit);
        self.frames.truncate(1);
        self.frames[0].resize(top_slots as usize, Value::Unit);

        // Functions exist before any code runs, so they can be called early.
        for stmt in &program.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                self.globals[def.global as usize] = Value::Func(Arc::new(Closure {
                    def: def.clone(),
                    captured: Vec::new(),
                }));
            }
        }

        let mut last = None;
        for stmt in &program.stmts {
            match self.exec(stmt) {
                Ok(v) => last = Some(v),
                Err(c) => return Err(self.top_level(c)),
            }
        }
        if let Some(slot) = main {
            let f = self.globals[slot as usize].clone();
            if let Err(c) = self.call_value(f, vec![], Span::new(1, 1, 1)) {
                return Err(self.top_level(c));
            }
            last = None;
        }
        Ok(last)
    }

    fn top_level(&mut self, c: Ctrl) -> FlockError {
        self.frames.truncate(1);
        match c {
            Ctrl::Err(e) => *e,
            // The checker rejects these; keep a sensible message anyway.
            _ => FlockError::runtime("`return`/`break` outside its scope", Span::new(1, 1, 1)),
        }
    }

    fn frame(&mut self) -> &mut Vec<Value> {
        self.frames.last_mut().expect("frame")
    }

    // ---------- statements ----------

    fn exec(&mut self, stmt: &Stmt) -> R<Value> {
        match &stmt.kind {
            StmtKind::Let { value, target, .. } => {
                let v = self.eval(value)?;
                match target {
                    Res::Local(s) => self.frame()[*s as usize] = v,
                    Res::Global(g) => self.globals[*g as usize] = v,
                    _ => {} // `let _ = ...`
                }
                Ok(Value::Unit)
            }
            StmtKind::Assign { target, value } => {
                let v = self.eval(value)?;
                self.assign(target, v)?;
                Ok(Value::Unit)
            }
            StmtKind::Fn(_) | StmtKind::Struct(_) => Ok(Value::Unit),
            StmtKind::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e)?,
                    None => Value::Unit,
                };
                Err(Ctrl::Return(v))
            }
            StmtKind::Break => Err(Ctrl::Break),
            StmtKind::Continue => Err(Ctrl::Continue),
            StmtKind::While { cond, body } => {
                loop {
                    if !self.eval(cond)?.as_bool() {
                        break;
                    }
                    match self.block(body) {
                        Ok(_) | Err(Ctrl::Continue) => {}
                        Err(Ctrl::Break) => break,
                        Err(other) => return Err(other),
                    }
                }
                Ok(Value::Unit)
            }
            StmtKind::For {
                iter, body, slot, ..
            } => {
                let it = self.eval(iter)?;
                let slot = *slot as usize;
                match it {
                    Value::Range(a, b) => {
                        for i in a..b {
                            if self.loop_body(slot, Value::Int(i), body)? {
                                break;
                            }
                        }
                    }
                    Value::Array(items) => {
                        // Iterates over a snapshot: changing the array inside
                        // the loop doesn't change what the loop visits.
                        for v in items.iter() {
                            if self.loop_body(slot, v.clone(), body)? {
                                break;
                            }
                        }
                    }
                    Value::Str(s) => {
                        for ch in s.chars() {
                            if self.loop_body(slot, Value::str(&ch.to_string()), body)? {
                                break;
                            }
                        }
                    }
                    other => {
                        return Err(rt(
                            format!("cannot loop over a {}", other.type_name()),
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
    fn loop_body(&mut self, slot: usize, item: Value, body: &Block) -> R<bool> {
        self.frame()[slot] = item;
        match self.block(body) {
            Ok(_) | Err(Ctrl::Continue) => Ok(false),
            Err(Ctrl::Break) => Ok(true),
            Err(other) => Err(other),
        }
    }

    /// A block's value is the value of its last statement if that is an
    /// expression, otherwise `()`.
    fn block(&mut self, block: &Block) -> R<Value> {
        let mut last = Value::Unit;
        for (i, stmt) in block.stmts.iter().enumerate() {
            let v = self.exec(stmt)?;
            if i + 1 == block.stmts.len() && matches!(stmt.kind, StmtKind::Expr(_)) {
                last = v;
            }
        }
        Ok(last)
    }

    fn assign(&mut self, target: &Expr, value: Value) -> R<()> {
        // Flatten `xs[i].field[j]` into the base variable plus a path.
        enum Step {
            Index(Value, Span),
            Field(usize),
        }
        let mut steps = Vec::new();
        let mut cur = target;
        let slot = loop {
            match &cur.kind {
                ExprKind::Var {
                    res: Res::Local(s), ..
                } => break *s as usize,
                ExprKind::Index { target, index } => {
                    let i = self.eval(index)?;
                    steps.push(Step::Index(i, cur.span));
                    cur = target;
                }
                ExprKind::Field { target, index, .. } => {
                    steps.push(Step::Field(*index as usize));
                    cur = target;
                }
                _ => return Err(rt("invalid assignment target", target.span)),
            }
        };
        steps.reverse();

        let mut place = &mut self.frames.last_mut().expect("frame")[slot];
        for step in &steps {
            place = match (step, place) {
                (Step::Index(i, span), Value::Array(rc)) => {
                    let k = check_index(i, rc.len()).map_err(|m| rt(m, *span))?;
                    &mut Arc::make_mut(rc)[k] // copy-on-write
                }
                (Step::Field(k), Value::Struct(rc)) => &mut Arc::make_mut(rc).fields[*k],
                (Step::Index(_, span), other) => {
                    return Err(rt(
                        format!("cannot assign into a {}", other.type_name()),
                        *span,
                    ))
                }
                (Step::Field(_), _) => return Err(rt("cannot assign a field here", target.span)),
            };
        }
        *place = value;
        Ok(())
    }

    // ---------- expressions ----------

    fn eval(&mut self, expr: &Expr) -> R<Value> {
        let span = expr.span;
        match &expr.kind {
            ExprKind::Int(n) => Ok(Value::Int(*n)),
            ExprKind::Float(x) => Ok(Value::Float(*x)),
            ExprKind::Bool(b) => Ok(Value::Bool(*b)),
            ExprKind::Str(s) => Ok(Value::Str(s.clone())),
            ExprKind::Var { res, name } => match res {
                Res::Local(s) => Ok(self.frame()[*s as usize].clone()),
                Res::Global(g) => Ok(self.globals[*g as usize].clone()),
                Res::Builtin(b) => Ok(Value::Builtin(b)),
                Res::Unresolved => Err(rt(format!("unresolved name `{name}`"), span)),
            },
            ExprKind::Pod { kind, callee, args } => {
                // Arguments are evaluated here, so the pod gets a snapshot of them.
                let f = self.eval(callee)?;
                let mut values = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                }
                self.spawn(*kind, f, values, span)
            }
            ExprKind::Await(inner) => match self.eval(inner)? {
                Value::Future(cell) => self.await_future(&cell, span),
                other => Err(rt(
                    format!("`await` needs a future, found a {}", other.type_name()),
                    span,
                )),
            },
            ExprKind::TypeOf { arg, id } => {
                self.eval(arg)?; // still runs any side effects in the argument
                Ok(Value::Str(self.type_names[*id as usize].clone()))
            }
            ExprKind::ToFloat(inner) => match self.eval(inner)? {
                Value::Int(n) => Ok(Value::Float(n as f64)),
                other => Ok(other),
            },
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
            ExprKind::Unary(UnOp::Not, inner) => Ok(Value::Bool(!self.eval(inner)?.as_bool())),
            ExprKind::Binary(op, a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                binary(*op, a, b).map_err(|msg| rt(msg, span))
            }
            ExprKind::Logical(op, a, b) => {
                let left = self.eval(a)?.as_bool();
                Ok(Value::Bool(match op {
                    LogicOp::And => left && self.eval(b)?.as_bool(),
                    LogicOp::Or => left || self.eval(b)?.as_bool(),
                }))
            }
            ExprKind::Range(a, b) => match (self.eval(a)?, self.eval(b)?) {
                (Value::Int(a), Value::Int(b)) => Ok(Value::Range(a, b)),
                _ => Err(rt("a range needs two ints", span)),
            },
            ExprKind::Index { target, index } => {
                let t = self.eval(target)?;
                let i = self.eval(index)?;
                index_value(&t, &i).map_err(|m| rt(m, span))
            }
            ExprKind::Field { target, index, .. } => match self.eval(target)? {
                Value::Struct(s) => Ok(s.fields[*index as usize].clone()),
                other => Err(rt(format!("a {} has no fields", other.type_name()), span)),
            },
            ExprKind::StructLit { fields, layout, .. } => {
                let mut values = Vec::with_capacity(fields.len());
                for (_, e, _) in fields {
                    values.push(self.eval(e)?);
                }
                Ok(Value::Struct(Arc::new(StructValue {
                    layout: layout.clone().expect("checked struct literal"),
                    fields: values,
                })))
            }
            ExprKind::Call { callee, args } => {
                let f = self.eval(callee)?;
                // Fast path: evaluate arguments straight into the new frame.
                if let Value::Func(closure) = &f {
                    let mut frame = Vec::with_capacity(closure.def.frame_size as usize);
                    for a in args {
                        frame.push(self.eval(a)?);
                    }
                    return self.call_with_frame(closure, frame, span);
                }
                let mut values = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                }
                self.call_value(f, values, span)
            }
            ExprKind::Lambda(def) => {
                // Snapshot the captured variables right now.
                let frame = self.frames.last().expect("frame");
                let captured = def
                    .captures
                    .iter()
                    .map(|(src, dest)| (*dest, frame[*src as usize].clone()))
                    .collect();
                Ok(Value::Func(Arc::new(Closure {
                    def: def.clone(),
                    captured,
                })))
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                if self.eval(cond)?.as_bool() {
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

    /// Start `f(args)` on a new thread and return its future.
    fn spawn(&mut self, kind: PodKind, f: Value, args: Vec<Value>, span: Span) -> R<Value> {
        let id = self.rt.next_pod.fetch_add(1, Ordering::Relaxed);
        let what = match &f {
            Value::Func(c) => c.def.name.clone().unwrap_or_else(|| "a lambda".to_string()),
            Value::Builtin(b) => b.to_string(),
            _ => "?".to_string(),
        };
        let cell = Arc::new(FutureCell::new(id, kind, span, what.clone()));
        let mut worker = Interpreter {
            rt: self.rt.clone(),
            globals: self.globals.clone(),
            frames: vec![Vec::new()],
            type_names: self.type_names.clone(),
            thread_id: id,
        };
        let parent = self.thread_id;
        self.rt.trace(|| {
            format!(
                "pod[{}] #{id} started by thread {parent}: `{what}` (line {})",
                kind.name(),
                span.line
            )
        });
        let result_cell = cell.clone();
        let handle = std::thread::Builder::new()
            .name(format!("flock-pod-{id}"))
            .stack_size(POD_STACK_SIZE)
            .spawn(move || {
                let start = Instant::now();
                let r = catch_unwind(AssertUnwindSafe(|| worker.call_value(f, args, span)));
                let r = match r {
                    Ok(Ok(v)) => Ok(v),
                    Ok(Err(c)) => Err(worker.top_level(c)),
                    Err(_) => Err(FlockError::runtime("internal error: the pod crashed", span)),
                };
                worker.rt.trace(|| {
                    let how = if r.is_ok() { "finished" } else { "failed" };
                    format!(
                        "pod #{id} {how} after {:.1} ms",
                        start.elapsed().as_secs_f64() * 1000.0
                    )
                });
                result_cell.complete(r);
            })
            .map_err(|e| rt(format!("could not start a thread for the pod: {e}"), span))?;
        self.rt
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((cell.clone(), handle));
        Ok(Value::Future(cell))
    }

    fn await_future(&mut self, cell: &FutureCell, span: Span) -> R<Value> {
        let start = Instant::now();
        let r = cell.wait();
        let me = self.thread_id;
        self.rt.trace(|| {
            format!(
                "thread {me} awaited pod #{} (line {}): waited {:.1} ms",
                cell.id,
                span.line,
                start.elapsed().as_secs_f64() * 1000.0
            )
        });
        r.map_err(|mut e| {
            e.notes.push(format!(
                "this happened inside `pod[{}]` #{} (`{}`), started at line {} and awaited at line {}",
                cell.kind.name(),
                cell.id,
                cell.what,
                cell.span.line,
                span.line
            ));
            Ctrl::Err(Box::new(e))
        })
    }

    fn call_value(&mut self, f: Value, args: Vec<Value>, span: Span) -> R<Value> {
        match f {
            Value::Func(closure) => self.call_closure(&closure, args, span),
            Value::Builtin(name) => self.call_builtin(name, args, span),
            other => Err(rt(format!("a {} is not callable", other.type_name()), span)),
        }
    }

    fn call_closure(&mut self, closure: &Closure, args: Vec<Value>, span: Span) -> R<Value> {
        self.call_with_frame(closure, args, span)
    }

    /// `frame` starts with the arguments; it's extended to the full frame size.
    fn call_with_frame(
        &mut self,
        closure: &Closure,
        mut frame: Vec<Value>,
        span: Span,
    ) -> R<Value> {
        let def = &closure.def;
        if self.frames.len() >= MAX_DEPTH {
            return Err(rt(
                format!("stack overflow: more than {MAX_DEPTH} nested calls (infinite recursion?)"),
                span,
            ));
        }
        frame.resize(def.frame_size as usize, Value::Unit);
        for (dest, v) in &closure.captured {
            frame[*dest as usize] = v.clone();
        }
        self.frames.push(frame);
        let r = self.block(&def.body);
        self.frames.pop();
        match r {
            Err(Ctrl::Return(v)) => Ok(v),
            // Lambdas return their last expression; named functions only via `return`.
            Ok(v) if def.name.is_none() => Ok(v),
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(e),
        }
    }

    // ---------- built-in functions ----------

    fn call_builtin(&mut self, name: &str, args: Vec<Value>, span: Span) -> R<Value> {
        let num = |v: &Value| -> f64 {
            match v {
                Value::Int(n) => *n as f64,
                Value::Float(x) => *x,
                _ => f64::NAN,
            }
        };
        match name {
            "show" => {
                let parts: Vec<String> = args.iter().map(|v| v.to_string()).collect();
                let mut out = self.rt.out.lock().unwrap_or_else(|e| e.into_inner());
                writeln!(out, "{}", parts.join(" ")).map_err(|e| rt(e.to_string(), span))?;
                Ok(Value::Unit)
            }
            "thread_id" => Ok(Value::Int(self.thread_id as i64)),
            "clock" => Ok(Value::Float(self.rt.start.elapsed().as_secs_f64())),
            "len" => match &args[0] {
                Value::Array(a) => Ok(Value::Int(a.len() as i64)),
                Value::Str(s) => Ok(Value::Int(s.chars().count() as i64)),
                Value::Range(a, b) => Ok(Value::Int((b - a).max(0))),
                other => Err(rt(
                    format!("`len` doesn't work on a {}", other.type_name()),
                    span,
                )),
            },
            "map" => {
                let items = items(&args[0], span)?;
                let mut out = Vec::with_capacity(items.len());
                for v in items {
                    out.push(self.call_value(args[1].clone(), vec![v], span)?);
                }
                Ok(Value::array(out))
            }
            "filter" => {
                let items = items(&args[0], span)?;
                let mut out = Vec::new();
                for v in items {
                    if self
                        .call_value(args[1].clone(), vec![v.clone()], span)?
                        .as_bool()
                    {
                        out.push(v);
                    }
                }
                Ok(Value::array(out))
            }
            "reduce" => {
                let mut it = items(&args[0], span)?.into_iter();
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
                let mut acc = args[1].clone();
                for v in items(&args[0], span)? {
                    acc = self.call_value(args[2].clone(), vec![acc, v], span)?;
                }
                Ok(acc)
            }
            "push" => {
                let mut v = items(&args[0], span)?;
                v.push(args[1].clone());
                Ok(Value::array(v))
            }
            "str" => Ok(Value::str(&args[0].to_string())),
            "int" => match &args[0] {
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
            },
            "float" => match &args[0] {
                Value::Str(s) => s
                    .trim()
                    .parse()
                    .map(Value::Float)
                    .map_err(|_| rt(format!("cannot convert \"{s}\" to float"), span)),
                v => Ok(Value::Float(num(v))),
            },
            "abs" => match &args[0] {
                Value::Int(n) => n
                    .checked_abs()
                    .map(Value::Int)
                    .ok_or_else(|| rt("integer overflow", span)),
                v => Ok(Value::Float(num(v).abs())),
            },
            "sqrt" => {
                let x = num(&args[0]);
                if x < 0.0 {
                    return Err(rt(
                        format!("`sqrt` of a negative number ({})", args[0]),
                        span,
                    ));
                }
                Ok(Value::Float(x.sqrt()))
            }
            "exp" => Ok(Value::Float(num(&args[0]).exp())),
            "pow" => match (&args[0], &args[1]) {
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
                (a, b) => Ok(Value::Float(num(a).powf(num(b)))),
            },
            "min" | "max" => {
                let (a, b) = (&args[0], &args[1]);
                if let (Value::Int(x), Value::Int(y)) = (a, b) {
                    return Ok(Value::Int(if name == "min" {
                        *x.min(y)
                    } else {
                        *x.max(y)
                    }));
                }
                let (x, y) = (num(a), num(b));
                Ok(Value::Float(if name == "min" {
                    x.min(y)
                } else {
                    x.max(y)
                }))
            }
            other => Err(rt(format!("unknown function `{other}`"), span)),
        }
    }
}

/// The elements of an array, range or string, for `map`/`filter`/etc.
fn items(v: &Value, span: Span) -> R<Vec<Value>> {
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
                "expected an array, range or string, found {}",
                other.type_name()
            ),
            span,
        )),
    }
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
        (Str(x), Str(y)) if op == BinOp::Add => Ok(Value::str(&format!("{x}{y}"))),
        (Array(x), Array(y)) if op == BinOp::Add => {
            let mut v = x.as_ref().clone();
            v.extend(y.iter().cloned());
            Ok(Value::array(v))
        }
        (a, b) => Err(format!(
            "cannot apply `{}` to {} and {}",
            op.symbol(),
            a.type_name(),
            b.type_name()
        )),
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
