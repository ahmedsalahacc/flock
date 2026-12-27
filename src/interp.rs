//! Tree-walking interpreter. This is what runs a standalone
//! (same-thread) call; later phases add `pod[...]` placements around it.
//!
//! It only runs programs that passed the checker, so it can trust that
//! names are resolved to slots, types match and scoping rules hold. It still
//! reports the errors only visible at run time: division by zero, overflow,
//! out-of-bounds indexes, bad conversions and runaway recursion.

use std::collections::HashMap;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::array::{Array, Builder};
use crate::ast::*;
use crate::error::{FlockError, Span};
use crate::value::{Closure, EnumValue, FStr, FutureCell, Key, StructValue, Value};

/// Native stack reserved for each pod thread: the same as the main
/// interpreter thread, so the same recursion depth works inline and in a pod.
pub const POD_STACK_SIZE: usize = crate::STACK_SIZE;

/// A started pod, as tracked by the runtime.
struct PodEntry {
    cell: Arc<FutureCell>,
    /// `None` once the thread has been joined.
    handle: Option<JoinHandle<()>>,
}

/// State shared by the main interpreter and every pod it starts.
pub struct Runtime {
    /// Where `show` writes. Locked per line, so lines from pods never mix.
    out: Mutex<Box<dyn Write + Send>>,
    next_pod: AtomicU64,
    /// Pods whose thread hasn't been joined yet, plus failed pods that
    /// nobody has awaited (yet). Awaited pods are removed right away.
    pods: Mutex<Vec<PodEntry>>,
    /// `flock run --trace`: log when pods start, finish and are awaited.
    trace: bool,
    start: Instant,
    /// The program's source(s), to send to isolated pods: one for a file,
    /// every accepted entry for the REPL (`true` = REPL).
    program: Mutex<(bool, Vec<String>)>,
    /// Functions, lambdas and structs by number, to rebuild values that
    /// come back from isolated pods.
    defs: Mutex<Arc<Defs>>,
    /// `flock bench`: run every pod call one way, and time it.
    bench: OnceLock<Bench>,
    /// Pods whose thread is running (or waiting for its arguments), and
    /// the most there have been at once.
    live: Mutex<usize>,
    live_changed: std::sync::Condvar,
    peak_live: AtomicU64,
    /// `flock test`: `exit()` fails the test instead of ending the run.
    testing: std::sync::atomic::AtomicBool,
}

/// The most pods the main program keeps running at once: starting another
/// waits for one to finish. A loop like `w = pod[gpu] step(w)` can queue
/// work much faster than it runs; this keeps it from using up threads and
/// memory. Pods started by pods don't wait (a pod waiting for a slot that
/// its own children hold would never finish).
pub const MAX_LIVE_PODS: usize = 256;

/// Counts a pod as live until its thread ends.
struct LivePod(Arc<Runtime>);

impl Drop for LivePod {
    fn drop(&mut self) {
        let mut live = self.0.live.lock().unwrap_or_else(|e| e.into_inner());
        *live -= 1;
        self.0.live_changed.notify_all();
    }
}

/// How `flock bench` runs every `pod[...]` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    /// As written (just timed).
    AsWritten,
    /// As a plain call, on the caller's thread.
    Inline,
    /// As this kind of pod (falling back to the call's own kind when the
    /// function can't run that way).
    Pod(PodKind),
}

/// Times per function for `flock bench`.
pub struct Bench {
    pub mode: BenchMode,
    /// Why some functions can't run on the GPU, by name.
    pub gpu_reasons: HashMap<String, String>,
    /// By function name: (calls, total time, reason it ran its own way).
    pub stats: Mutex<std::collections::BTreeMap<String, BenchStat>>,
}

#[derive(Debug, Default, Clone)]
pub struct BenchStat {
    pub calls: u64,
    pub time: std::time::Duration,
    /// Set when the function couldn't run the bench's way.
    pub fallback: Option<String>,
}

impl Bench {
    fn record(&self, what: &str, calls: u64, time: std::time::Duration) {
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let e = s.entry(what.to_string()).or_default();
        e.calls += calls;
        e.time += time;
    }

    fn fallback(&self, what: &str, why: String) {
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        s.entry(what.to_string())
            .or_default()
            .fallback
            .get_or_insert(why);
    }
}

impl Runtime {
    pub fn new(out: Box<dyn Write + Send>, trace: bool) -> Arc<Runtime> {
        Arc::new(Runtime {
            out: Mutex::new(out),
            next_pod: AtomicU64::new(1),
            pods: Mutex::new(Vec::new()),
            trace,
            start: Instant::now(),
            program: Mutex::new((false, Vec::new())),
            defs: Mutex::new(Arc::new(Defs::default())),
            bench: OnceLock::new(),
            live: Mutex::new(0),
            live_changed: std::sync::Condvar::new(),
            peak_live: AtomicU64::new(0),
            testing: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// `flock test` is running this program's tests.
    pub fn set_testing(&self) {
        self.testing.store(true, Ordering::Relaxed);
    }

    /// A slot for a new pod; the main program waits while
    /// [`MAX_LIVE_PODS`] are running.
    fn start_pod(self: &Arc<Self>, from_main: bool) -> LivePod {
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        while from_main && *live >= MAX_LIVE_PODS {
            live = self
                .live_changed
                .wait(live)
                .unwrap_or_else(|e| e.into_inner());
        }
        *live += 1;
        self.peak_live.fetch_max(*live as u64, Ordering::Relaxed);
        LivePod(self.clone())
    }

    /// The most pods that were running at once.
    pub fn peak_live_pods(&self) -> u64 {
        self.peak_live.load(Ordering::Relaxed)
    }

    /// Turn on `flock bench` mode (before running anything).
    pub fn enable_bench(&self, bench: Bench) {
        let _ = self.bench.set(bench);
    }

    pub fn bench(&self) -> Option<&Bench> {
        self.bench.get()
    }

    /// Record a checked source (and its definitions) so isolated pods can
    /// be given the same program.
    pub fn add_source(&self, repl: bool, source: &str, defs: Defs) {
        let mut p = self.program.lock().unwrap_or_else(|e| e.into_inner());
        p.0 = repl;
        p.1.push(source.to_string());
        *self.defs.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(defs);
    }

    /// Forget the last source (a REPL entry that failed while running).
    pub fn drop_last_source(&self) {
        self.program
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .pop();
    }

    fn program(&self) -> (bool, Vec<String>) {
        self.program
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn defs(&self) -> Arc<Defs> {
        self.defs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// `io.print`: program output without a newline.
    fn write_text(&self, text: &str) -> std::io::Result<()> {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        write!(out, "{text}")
    }

    /// Write one line of program output.
    fn show_line(&self, line: &str) -> std::io::Result<()> {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        writeln!(out, "{line}")
    }

    /// Flush program output (before the process exits).
    pub fn flush(&self) {
        let _ = self.out.lock().unwrap_or_else(|e| e.into_inner()).flush();
    }

    fn pods(&self) -> std::sync::MutexGuard<'_, Vec<PodEntry>> {
        self.pods.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Never panics, even if stderr can't be written.
    fn trace(&self, msg: impl FnOnce() -> String) {
        if self.trace {
            let ms = self.start.elapsed().as_secs_f64() * 1000.0;
            let _ = writeln!(std::io::stderr(), "[trace {ms:8.1} ms] {}", msg());
        }
    }

    fn warn_unawaited(cell: &FutureCell) {
        if let Some(e) = cell.error() {
            let _ = writeln!(
                std::io::stderr(),
                "warning: pod[{}] #{} (`{}`, started at line {}) failed and was never awaited: {} (at line {}, column {})",
                cell.kind.name(),
                cell.id,
                cell.what,
                crate::modules::line_text(cell.span),
                e.message,
                crate::modules::line_text(e.span),
                e.span.col
            );
        }
    }

    /// A pod was awaited: join its thread and stop tracking it.
    fn forget(&self, id: u64) {
        let entry = {
            let mut pods = self.pods();
            pods.iter()
                .position(|p| p.cell.id == id)
                .map(|i| pods.swap_remove(i))
        };
        if let Some(PodEntry {
            handle: Some(h), ..
        }) = entry
        {
            let _ = h.join(); // the thread is already finishing
        }
    }

    /// Join the threads of pods that have finished, so their resources are
    /// freed. A failed pod that nobody can await any more (no future left)
    /// is reported right away; other failed pods are kept for later.
    pub fn reap(&self) {
        let mut pods = self.pods();
        let mut i = 0;
        while i < pods.len() {
            let finished = pods[i].handle.as_ref().is_none_or(|h| h.is_finished());
            if !finished {
                i += 1;
                continue;
            }
            if let Some(h) = pods[i].handle.take() {
                let _ = h.join();
            }
            let cell = &pods[i].cell;
            let keep = !cell.was_awaited() && cell.error().is_some();
            if keep && Arc::strong_count(cell) == 1 {
                Self::warn_unawaited(cell);
                pods.swap_remove(i);
            } else if keep {
                i += 1;
            } else {
                pods.swap_remove(i);
            }
        }
    }

    /// Wait for every pod that is still running (including pods started by
    /// pods). Only after all of them have finished are errors from pods that
    /// nobody awaited reported as warnings, so a pod that is awaited late by
    /// another pod isn't reported by mistake.
    pub fn wait_for_pods(&self) {
        loop {
            let handles: Vec<JoinHandle<()>> = self
                .pods()
                .iter_mut()
                .filter_map(|p| p.handle.take())
                .collect();
            if handles.is_empty() {
                break;
            }
            for h in handles {
                let _ = h.join();
            }
        }
        let mut pods = std::mem::take(&mut *self.pods());
        pods.sort_by_key(|p| p.cell.id);
        for p in pods {
            if !p.cell.was_awaited() {
                Self::warn_unawaited(&p.cell);
            }
        }
    }
}

/// A pod's future argument, once ready. For a pod[gpu], an earlier
/// pod[gpu]'s result stays on the GPU; otherwise it's read back.
fn wait_argument(
    cell: &FutureCell,
    to_gpu: bool,
    span: Span,
) -> Result<crate::gpu::device::GpuArg, FlockError> {
    use crate::gpu::device::GpuArg;
    let r = match cell.wait_ready() {
        crate::value::Ready::Gpu(g) if to_gpu => return Ok(GpuArg::Gpu(g)),
        crate::value::Ready::Gpu(_) => cell.wait(),
        crate::value::Ready::Value(r) => r,
    };
    r.map(GpuArg::Value).map_err(|mut e| {
        e.notes.push(format!(
            "this happened inside `pod[{}]` #{} (`{}`, line {}), whose result this pod (line {}) was waiting for",
            cell.kind.name(),
            cell.id,
            cell.what,
            crate::modules::line_text(cell.span),
            crate::modules::line_text(span)
        ));
        e
    })
}

/// An argument as a CPU value (thread and isolated pods never get GPU ones).
fn cpu_value(a: crate::gpu::device::GpuArg) -> Value {
    match a {
        crate::gpu::device::GpuArg::Value(v) => v,
        crate::gpu::device::GpuArg::Gpu(_) => unreachable!("waited for on the CPU"),
    }
}

/// Makes sure a pod's future is always completed, even if the pod's thread
/// panics somewhere unexpected, so `await` can never hang.
struct CompleteOnDrop {
    cell: Arc<FutureCell>,
    span: Span,
}

impl Drop for CompleteOnDrop {
    fn drop(&mut self) {
        self.cell.complete_if_empty(Err(FlockError::runtime(
            "internal error: the pod crashed",
            self.span,
        )));
    }
}

/// Maximum nested function calls before reporting a stack overflow.
pub const MAX_DEPTH: usize = 10_000;

pub mod stdlib;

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
    /// Functions compiled for `pod[gpu]`, by global slot.
    gpu_fns: Arc<HashMap<u32, Arc<crate::gpu::GpuFn>>>,
    /// Enum variants by (enum id, variant index), from the checker.
    variants: Arc<HashMap<(u32, u32), Arc<VariantLayout>>>,
    /// The prelude's `Option`: `Some` and `None`, found once in
    /// `set_variants` so `get(m, k)` doesn't search every variant.
    option: Option<[Arc<VariantLayout>; 2]>,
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
            gpu_fns: Arc::new(HashMap::new()),
            variants: Arc::new(HashMap::new()),
            option: None,
            thread_id: 0,
        }
    }

    /// Set the enum variants (from the checker).
    pub fn set_variants(&mut self, layouts: &[Arc<VariantLayout>]) {
        self.variants = Arc::new(
            layouts
                .iter()
                .map(|l| ((l.enum_id, l.index), l.clone()))
                .collect(),
        );
        let find = |index: u32| {
            layouts
                .iter()
                .find(|l| l.enum_name == "Option" && l.index == index)
                .cloned()
        };
        self.option = find(0).zip(find(1)).map(|(some, none)| [some, none]);
    }

    fn variant(&self, e: u32, v: u32) -> Arc<VariantLayout> {
        self.variants[&(e, v)].clone()
    }

    /// The prelude's `Option`: `Some` is variant 0, `None` variant 1.
    fn option_variant(&self, index: u32) -> Arc<VariantLayout> {
        self.option.as_ref().expect("the prelude declares Option")[index as usize].clone()
    }

    fn some(&self, v: Value) -> Value {
        Value::Enum(Arc::new(EnumValue {
            layout: self.option_variant(0),
            fields: vec![v],
        }))
    }

    fn none(&self) -> Value {
        Value::Enum(Arc::new(EnumValue {
            layout: self.option_variant(1),
            fields: Vec::new(),
        }))
    }

    /// The prelude's `Result`: `Ok(v)` is variant 0, `Err(e)` variant 1.
    fn result_value(&self, index: u32, v: Value) -> Value {
        let layout = self
            .variants
            .values()
            .find(|l| l.enum_name == "Result" && l.index == index)
            .expect("the prelude declares Result")
            .clone();
        Value::Enum(Arc::new(EnumValue {
            layout,
            fields: vec![v],
        }))
    }

    fn ok(&self, v: Value) -> Value {
        self.result_value(0, v)
    }

    fn err(&self, e: Value) -> Value {
        self.result_value(1, e)
    }

    /// Set the functions compiled for `pod[gpu]` (from the checker).
    pub fn set_gpu_fns(&mut self, fns: HashMap<u32, Arc<crate::gpu::GpuFn>>) {
        self.gpu_fns = Arc::new(fns);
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
        self.prepare(
            std::slice::from_ref(program),
            global_count,
            top_slots,
            type_names,
        );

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

    /// `flock test`: call the function in global `slot` with no arguments.
    pub fn call_global(&mut self, slot: u32, span: Span) -> Result<(), FlockError> {
        let f = self.globals[slot as usize].clone();
        self.call_value(f, vec![], span)
            .map(|_| ())
            .map_err(|c| self.top_level(c))
    }

    /// Size the globals and frames for checked `programs` and create their
    /// functions, without running any statement.
    pub fn prepare(
        &mut self,
        programs: &[Program],
        global_count: u32,
        top_slots: u32,
        type_names: Vec<Arc<str>>,
    ) {
        self.type_names = Arc::new(type_names);
        // Top-level constants don't exist until their `let` runs.
        self.globals.resize(global_count as usize, Value::Uninit);
        self.frames.truncate(1);
        self.frames[0].resize(top_slots as usize, Value::Unit);
        // Functions exist before any code runs, so they can be called early.
        for program in programs {
            for stmt in &program.stmts {
                if let StmtKind::Fn(def) = &stmt.kind {
                    self.globals[def.global as usize] = Value::Func(Arc::new(Closure {
                        def: def.clone(),
                        captured: Vec::new(),
                    }));
                }
            }
        }
    }

    /// Run one call as an isolated pod's worker: with the parent's globals,
    /// numbered like the parent's pod.
    pub fn call_as_pod(
        &mut self,
        pod_id: u64,
        globals: Vec<Value>,
        f: Value,
        args: Vec<Value>,
        span: Span,
    ) -> Result<Value, FlockError> {
        self.thread_id = pod_id;
        for (slot, v) in self.globals.iter_mut().zip(globals) {
            if !matches!(slot, Value::Func(_)) {
                *slot = v;
            }
        }
        self.call_value(f, args, span)
            .map_err(|c| self.top_level(c))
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
            StmtKind::Let {
                value,
                target,
                write_back,
                ..
            } => {
                let v = self.eval(value)?;
                if let Some(place) = write_back {
                    self.move_out(place, &v);
                }
                match target {
                    Res::Local(s) => self.frame()[*s as usize] = v,
                    Res::Global(g) => self.globals[*g as usize] = v,
                    _ => {} // `let _ = ...`
                }
                Ok(Value::Unit)
            }
            StmtKind::LetTuple { pattern, value, .. } => {
                let v = self.eval(value)?;
                self.unpack(pattern, v);
                Ok(Value::Unit)
            }
            StmtKind::Assign { target, value } => {
                if let Some((xs, item)) = push_in_place(target, value) {
                    return self.push_into(target, xs, item);
                }
                let v = self.eval(value)?;
                self.assign(target, v)?;
                Ok(Value::Unit)
            }
            StmtKind::Fn(_)
            | StmtKind::Struct(_)
            | StmtKind::Enum(_)
            | StmtKind::Import(_)
            | StmtKind::Module { .. } => Ok(Value::Unit),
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
                            if self.loop_body(slot, v, body)? {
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
                    Value::Map(m) => {
                        // A snapshot, in key order: `(key, value)` pairs.
                        for (k, v) in m.iter() {
                            let pair = Value::Tuple(Arc::new(vec![k.0.clone(), v.clone()]));
                            if self.loop_body(slot, pair, body)? {
                                break;
                            }
                        }
                    }
                    Value::Set(set) => {
                        for k in set.iter() {
                            if self.loop_body(slot, k.0.clone(), body)? {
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

    /// `let (a, (b, _)) = v`: the checker has made sure `v` has this shape.
    fn unpack(&mut self, pattern: &LetPattern, v: Value) {
        match pattern {
            LetPattern::Skip => {}
            LetPattern::Name { target, .. } => match target {
                Res::Local(s) => self.frame()[*s as usize] = v,
                Res::Global(g) => self.globals[*g as usize] = v,
                _ => {}
            },
            LetPattern::Tuple(parts, _) => {
                let Value::Tuple(items) = v else {
                    unreachable!("the checker only allows tuples here")
                };
                for (p, item) in parts.iter().zip(items.iter()) {
                    self.unpack(p, item.clone());
                }
            }
        }
    }

    /// Does `v` fit pattern `p`? Stores the names it binds in their slots.
    fn bind_pattern(&mut self, p: &Pattern, v: &Value) -> bool {
        match (&p.kind, v) {
            (PatternKind::Wildcard, _) => true,
            (PatternKind::Bind { slot, .. }, v) => {
                self.frame()[*slot as usize] = v.clone();
                true
            }
            (PatternKind::Int(a), Value::Int(b)) => a == b,
            (PatternKind::Range(a, b), Value::Int(n)) => a <= n && n < b,
            (PatternKind::Str(a), Value::Str(b)) => **a == **b,
            (PatternKind::Bool(a), Value::Bool(b)) => a == b,
            (PatternKind::Or(alts), v) => alts.iter().any(|a| self.bind_pattern(a, v)),
            (PatternKind::Tuple(ps), Value::Tuple(items)) => ps
                .iter()
                .zip(items.iter())
                .all(|(p, item)| self.bind_pattern(p, item)),
            (
                PatternKind::Variant {
                    resolved: (_, idx),
                    args,
                    ..
                },
                Value::Enum(e),
            ) => {
                if e.layout.index != *idx {
                    return false;
                }
                match args {
                    VariantPats::Unit => true,
                    VariantPats::Positional(ps) => ps
                        .iter()
                        .zip(e.fields.iter())
                        .all(|(p, f)| self.bind_pattern(p, f)),
                    VariantPats::Named { fields, .. } => fields
                        .iter()
                        .all(|(_, p, i)| self.bind_pattern(p, &e.fields[*i as usize])),
                }
            }
            _ => false,
        }
    }

    /// `xs = push(xs, item)`, where `xs` is a local variable or a field,
    /// index or map value of one (`p.items`, `grid[i]`, `m["k"]`): append
    /// to that array without copying it when this is its only reference.
    /// (The array is moved out of its place first, so `Arc::make_mut`
    /// doesn't see the place's own reference.) Otherwise it's copied, as
    /// `push` always does.
    fn push_into(&mut self, target: &Expr, xs: &Expr, item: &Expr) -> R<Value> {
        // Like a normal call, `xs` is read before the item, so keep that
        // value. The item may read the array (`push(xs, len(xs))`) or even
        // assign to it (`push(xs, { xs = ...; 3 })`).
        let before = self.eval(xs)?;
        let v = self.eval(item)?;
        // A plain variable: its slot directly (assignment's hot path).
        if let ExprKind::Var {
            res: Res::Local(s), ..
        } = &target.kind
        {
            let place = &mut self.frame()[*s as usize];
            if matches!((&before, &*place), (Value::Array(a), Value::Array(b)) if a.same(b)) {
                drop(before);
                if let Value::Array(items) = place {
                    items.push(v);
                }
                return Ok(Value::Unit);
            }
            let mut items = items(&before, item.span)?;
            items.push(v);
            self.frame()[*s as usize] = Value::Array(items);
            return Ok(Value::Unit);
        }
        let (slot, steps) = self.place_path(target)?;
        // If the place can't be reached any more (the item replaced the map
        // or shortened the array), it has changed: the general path below
        // assigns like a normal `=`, adding a map key if needed.
        if let Ok(Place::Value(Value::Array(items))) =
            self.place_mut(slot, &steps, false, target.span)
        {
            if matches!(&before, Value::Array(b) if b.same(items)) {
                // The place still holds the array that was read: drop our
                // extra reference so the push can happen in place.
                drop(before);
                items.push(v);
                return Ok(Value::Unit);
            }
        }
        // The item changed the place (or it isn't an array): push onto the
        // value `xs` had, as a normal call would, and assign the result.
        let mut items = items(&before, item.span)?;
        items.push(v);
        self.place_mut(slot, &steps, true, target.span)?
            .set(Value::Array(items));
        Ok(Value::Unit)
    }

    /// `var s = ...` that will be written back with `place = s` (see
    /// `place::mark_write_backs`): if `place` holds this very value (the
    /// same reference, as after `var s = m[k]`), leave a placeholder there
    /// until the write-back, so `s` holds the only reference and changing
    /// it (`s.xs = push(s.xs, v)`) doesn't copy it. Nothing reads `place`
    /// before the write-back. If the place can't be reached (a missing key)
    /// this does nothing: the write-back reports or adds it as usual.
    fn move_out(&mut self, place: &Expr, v: &Value) {
        let Some(id) = heap_id(v) else { return };
        let Ok((slot, steps)) = self.place_path(place) else {
            return;
        };
        if let Ok(Place::Value(p)) = self.place_mut(slot, &steps, false, place.span) {
            if heap_id(p) == Some(id) {
                *p = Value::Unit;
            }
        }
    }

    fn assign(&mut self, target: &Expr, value: Value) -> R<()> {
        // A plain variable, the common case: no path to walk.
        if let ExprKind::Var {
            res: Res::Local(s), ..
        } = &target.kind
        {
            self.frame()[*s as usize] = value;
            return Ok(());
        }
        let (slot, steps) = self.place_path(target)?;
        self.place_mut(slot, &steps, true, target.span)?.set(value);
        Ok(())
    }

    /// Flattens an assignment target like `xs[i].field[j]` into its base
    /// variable's slot plus the path to it, evaluating the indexes.
    fn place_path(&mut self, target: &Expr) -> R<(usize, Vec<Step>)> {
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
        Ok((slot, steps))
    }

    /// The value at `steps` from local `slot`, ready to change: each array,
    /// struct or tuple on the way is made this place's own first
    /// (copy-on-write). With `add_key`, `m[k]` as the last step adds `k`.
    fn place_mut(
        &mut self,
        slot: usize,
        steps: &[Step],
        add_key: bool,
        span: Span,
    ) -> R<Place<'_>> {
        let mut place = &mut self.frames.last_mut().expect("frame")[slot];
        let last = steps.len().saturating_sub(1);
        for (n, step) in steps.iter().enumerate() {
            place = match (step, place) {
                (Step::Index(k, span), Value::Map(m)) => {
                    let key = Key(k.clone());
                    if !m.contains_key(&key) {
                        if n != last || !add_key {
                            return Err(rt(missing_key(k), *span));
                        }
                        // `m[k] = v` adds a new key.
                        m.insert(key.clone(), Value::Unit);
                    }
                    m.get_mut(&key).expect("just checked")
                }
                (Step::Index(i, span), Value::Array(a)) => {
                    let k = check_index(i, a.len()).map_err(|m| rt(m, *span))?;
                    if n == last && a.value_mut(k).is_none() {
                        return Ok(Place::Number(a, k));
                    }
                    match a.value_mut(k) {
                        Some(v) => v, // copy-on-write
                        None => return Err(rt("cannot assign inside a number", *span)),
                    }
                }
                (Step::Field(k), Value::Struct(rc)) => &mut Arc::make_mut(rc).fields[*k],
                (Step::Field(k), Value::Tuple(rc)) => &mut Arc::make_mut(rc)[*k],
                (Step::Index(_, span), other) => {
                    return Err(rt(
                        format!("cannot assign into a {}", other.type_name()),
                        *span,
                    ))
                }
                (Step::Field(_), _) => return Err(rt("cannot assign a field here", span)),
            };
        }
        Ok(Place::Value(place))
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
                Res::Global(g) => match &self.globals[*g as usize] {
                    Value::Unsent => Err(rt(
                        format!("`{name}` holds a future, which can't be used inside an isolated pod (pass the awaited value as an argument)"),
                        span,
                    )),
                    Value::Uninit => Err(rt(
                        format!("`{name}` is used before `let {name} = ...` has run (move that line above this use)"),
                        span,
                    )),
                    v => Ok(v.clone()),
                },
                Res::Builtin(b) => Ok(Value::Builtin(b)),
                Res::Variant(e, v) => Ok(Value::Enum(Arc::new(EnumValue {
                    layout: self.variant(*e, *v),
                    fields: Vec::new(),
                }))),
                Res::Unresolved => Err(rt(format!("unresolved name `{name}`"), span)),
            },
            ExprKind::Pod { kind, callee, args } => {
                // Arguments are evaluated here, so the pod gets a snapshot of them.
                let f = self.eval(callee)?;
                let mut values = Vec::with_capacity(args.len());
                let mut waits = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                    waits.push(matches!(a.kind, ExprKind::PodWait(_)));
                }
                self.spawn(*kind, f, values, waits, span)
            }
            ExprKind::Await { future, fallback } => match self.eval(future)? {
                Value::Future(cell) => match (self.await_future(&cell, span), fallback) {
                    // The pod failed or crashed: use the fallback instead.
                    (Err(Ctrl::Err(e)), Some(f)) => {
                        let id = cell.id;
                        self.rt.trace(|| {
                            format!("pod #{id} failed ({}); using the `else` value", e.message)
                        });
                        self.eval(f)
                    }
                    (r, _) => r,
                },
                other => Err(rt(
                    format!("`await` needs a future, found a {}", other.type_name()),
                    span,
                )),
            },
            ExprKind::TypeOf { arg, id } => {
                self.eval(arg)?; // still runs any side effects in the argument
                Ok(Value::Str(FStr::new(self.type_names[*id as usize].clone())))
            }
            ExprKind::ToFloat(inner) => match self.eval(inner)? {
                Value::Int(n) => Ok(Value::Float(n as f64)),
                other => Ok(other),
            },
            // The future itself: the pod waits for it (see `spawn`).
            ExprKind::PodWait(inner) => self.eval(inner),
            ExprKind::ToF32(inner) => match self.eval(inner)? {
                Value::Int(n) => Ok(Value::F32(n as f32)),
                Value::Float(x) => Ok(Value::F32(x as f32)),
                other => Ok(other),
            },
            ExprKind::Array(items) => {
                let mut out = Builder::new(items.len());
                for e in items {
                    out.push(self.eval(e)?);
                }
                Ok(Value::Array(out.finish()))
            }
            ExprKind::Unary(UnOp::Neg, inner) => match self.eval(inner)? {
                Value::Int(n) => n
                    .checked_neg()
                    .map(Value::Int)
                    .ok_or_else(|| rt("integer overflow", span)),
                Value::Float(x) => Ok(Value::Float(-x)),
                Value::F32(x) => Ok(Value::F32(-x)),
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
            ExprKind::Interp(pieces) => {
                let mut out = String::new();
                for p in pieces {
                    out.push_str(&self.eval(p)?.to_string());
                }
                Ok(Value::str(&out))
            }
            ExprKind::MapLit(entries) => {
                let mut m = imbl::OrdMap::new();
                for (k, v) in entries {
                    let k = self.eval(k)?;
                    m.insert(Key(k), self.eval(v)?);
                }
                Ok(Value::Map(m))
            }
            ExprKind::Tuple(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.eval(item)?);
                }
                Ok(Value::Tuple(Arc::new(values)))
            }
            ExprKind::Field { target, index, .. } => match self.eval(target)? {
                Value::Struct(s) => Ok(s.fields[*index as usize].clone()),
                Value::Tuple(items) => Ok(items[*index as usize].clone()),
                other => Err(rt(format!("a {} has no fields", other.type_name()), span)),
            },
            ExprKind::StructLit {
                fields,
                positions,
                layout,
                variant,
                ..
            } => {
                // Evaluate in the order written, store in declaration order.
                let mut values = vec![Value::Unit; fields.len()];
                for ((_, e, _), pos) in fields.iter().zip(positions) {
                    values[*pos as usize] = self.eval(e)?;
                }
                if let Some(v) = variant {
                    return Ok(Value::Enum(Arc::new(EnumValue {
                        layout: v.clone(),
                        fields: values,
                    })));
                }
                Ok(Value::Struct(Arc::new(StructValue {
                    layout: layout.clone().expect("checked struct literal"),
                    fields: values,
                })))
            }
            ExprKind::Call { callee, args } => {
                // `Circle(1.0)`: build an enum value.
                if let ExprKind::Var {
                    res: Res::Variant(e, v),
                    ..
                } = &callee.kind
                {
                    let mut fields = Vec::with_capacity(args.len());
                    for a in args {
                        fields.push(self.eval(a)?);
                    }
                    return Ok(Value::Enum(Arc::new(EnumValue {
                        layout: self.variant(*e, *v),
                        fields,
                    })));
                }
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
            ExprKind::Match { value, arms } => {
                let v = self.eval(value)?;
                for arm in arms {
                    if !self.bind_pattern(&arm.pattern, &v) {
                        continue;
                    }
                    if let Some(g) = &arm.guard {
                        if !self.eval(g)?.as_bool() {
                            continue;
                        }
                    }
                    return self.eval(&arm.body);
                }
                // The checker makes sure some arm always matches.
                Err(rt("no arm of this `match` fits the value", span))
            }
            ExprKind::Try(inner) => match self.eval(inner)? {
                // `Some(x)` / `Ok(x)` are variant 0 of `Option` / `Result`.
                Value::Enum(e) if e.layout.index == 0 => Ok(e.fields[0].clone()),
                other => Err(Ctrl::Return(other)),
            },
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
    /// Start a pod. `waits[i]`: argument `i` is a future whose value the
    /// function takes; the pod waits for it (the caller doesn't).
    fn spawn(
        &mut self,
        kind: PodKind,
        f: Value,
        args: Vec<Value>,
        waits: Vec<bool>,
        span: Span,
    ) -> R<Value> {
        let id = self.rt.next_pod.fetch_add(1, Ordering::Relaxed);
        let what = match &f {
            Value::Func(c) => c.def.name.clone().unwrap_or_else(|| "a lambda".to_string()),
            Value::Builtin(b) => b.to_string(),
            _ => "?".to_string(),
        };
        // `flock bench`: run this call the bench's way when the function can.
        let mut kind = kind;
        if let Some(b) = self.rt.bench() {
            match b.mode {
                BenchMode::AsWritten => {}
                BenchMode::Inline => {
                    let cell = Arc::new(FutureCell::new(id, kind, span, what));
                    return self.run_inline(cell, f, args, &waits, span);
                }
                BenchMode::Pod(PodKind::Gpu) => match &f {
                    // Only named functions: a lambda's `global` is 0, the
                    // first named function's slot.
                    Value::Func(c)
                        if c.def.name.is_some() && self.gpu_fns.contains_key(&c.def.global) =>
                    {
                        kind = PodKind::Gpu
                    }
                    _ => b.fallback(
                        &what,
                        b.gpu_reasons.get(&what).cloned().unwrap_or_else(|| {
                            "it isn't a named function that can run on the GPU".into()
                        }),
                    ),
                },
                BenchMode::Pod(PodKind::Isolated) => {
                    // Future arguments are sent once they're ready.
                    let now: Vec<Value> = args
                        .iter()
                        .zip(&waits)
                        .filter(|(_, w)| !**w)
                        .map(|(v, _)| v.clone())
                        .collect();
                    let sendable = crate::wire::encode_values(&now, false)
                        .and_then(|_| crate::wire::encode_values(std::slice::from_ref(&f), false));
                    match sendable {
                        Ok(_) => kind = PodKind::Isolated,
                        Err(m) => b.fallback(&what, m),
                    }
                }
                BenchMode::Pod(k) => kind = k,
            }
        }
        let cell = Arc::new(FutureCell::new(id, kind, span, what.clone()));
        let mut worker = Interpreter {
            rt: self.rt.clone(),
            globals: self.globals.clone(),
            frames: vec![Vec::new()],
            type_names: self.type_names.clone(),
            gpu_fns: self.gpu_fns.clone(),
            variants: self.variants.clone(),
            option: self.option.clone(),
            thread_id: id,
        };
        let parent = self.thread_id;
        self.rt.trace(|| {
            format!(
                "pod[{}] #{id} started by thread {parent}: `{what}` (line {})",
                kind.name(),
                crate::modules::line_text(span)
            )
        });
        // Free the threads of pods that have already finished.
        self.rt.reap();
        let guard = CompleteOnDrop {
            cell: cell.clone(),
            span,
        };
        // An isolated pod gets everything it needs as bytes, encoded here so
        // a value that can't be sent (a future) is reported right away. With
        // future arguments, the arguments are encoded once they're ready.
        let request = if kind == PodKind::Isolated {
            let (repl, sources) = self.rt.program();
            let encode_one = |v: &Value| {
                let mut e = crate::wire::Enc::default();
                crate::wire::encode_value(&mut e, v).map(|_| e.buf)
            };
            let args = if waits.contains(&true) {
                Vec::new()
            } else {
                crate::wire::encode_values(&args, false).map_err(|m| rt(m, span))?
            };
            Some(crate::wire::Request {
                pod_id: id,
                trace: self.rt.trace,
                repl,
                sources,
                globals: crate::wire::encode_values(&self.globals, true)
                    .map_err(|m| rt(m, span))?,
                callee: encode_one(&f).map_err(|m| rt(m, span))?,
                args,
                span,
                program_args: crate::interp::stdlib::program_args(),
            })
        } else {
            None
        };
        // A GPU pod runs the function's compiled kernels.
        let gpu_fn = if kind == PodKind::Gpu {
            let Value::Func(c) = &f else {
                return Err(rt("pod[gpu] needs a function", span));
            };
            Some(
                self.gpu_fns
                    .get(&c.def.global)
                    .cloned()
                    .ok_or_else(|| rt("this function wasn't compiled for the GPU", span))?,
            )
        } else {
            None
        };
        let what_for_bench = what.clone();
        let live = self.rt.start_pod(self.thread_id == 0);
        let handle = std::thread::Builder::new()
            .name(format!("flock-pod-{id}"))
            .stack_size(POD_STACK_SIZE)
            .spawn(move || {
                let _live = live;
                let start = Instant::now();
                // `flock bench` times the pod from when its arguments are ready.
                let mut running_since = start;
                let r = catch_unwind(AssertUnwindSafe(|| {
                    // Wait for future arguments; a pod[gpu] result stays on
                    // the GPU when it goes to another pod[gpu].
                    let mut ready = Vec::with_capacity(args.len());
                    for (v, wait) in args.into_iter().zip(&waits) {
                        ready.push(match (v, wait) {
                            (Value::Future(cell), true) => {
                                let arg = wait_argument(&cell, gpu_fn.is_some(), span);
                                // Like `await`: stop tracking it, so its result
                                // is freed once nothing else uses it.
                                worker.rt.forget(cell.id);
                                match arg {
                                    Ok(a) => a,
                                    Err(e) => return Err(e),
                                }
                            }
                            (v, _) => crate::gpu::device::GpuArg::Value(v),
                        });
                    }
                    running_since = Instant::now();
                    match (&request, &gpu_fn) {
                        (Some(req), _) => {
                            if waits.contains(&true) {
                                let values: Vec<Value> = ready.into_iter().map(cpu_value).collect();
                                let mut req = req.clone();
                                req.args = crate::wire::encode_values(&values, false)
                                    .map_err(|m| FlockError::runtime(m, span))?;
                                run_isolated(&worker.rt, &req, id)
                            } else {
                                run_isolated(&worker.rt, req, id)
                            }
                        }
                        (None, Some(gf)) => {
                            let (r, moved) = crate::gpu::device::run(gf, &ready)
                                .map_err(|m| FlockError::runtime(m, span))?;
                            worker.rt.trace(|| {
                                format!(
                                    "pod #{id} submitted to the GPU: {} array(s) uploaded, {} already on the GPU, {} result(s) of earlier pod[gpu]s used on the GPU",
                                    moved.uploaded, moved.reused, moved.chained
                                )
                            });
                            guard.cell.complete_on_gpu(Arc::new(r));
                            Ok(Value::Unit) // ignored: the cell has its result
                        }
                        (None, None) => {
                            let values = ready.into_iter().map(cpu_value).collect();
                            match worker.call_value(f, values, span) {
                                Ok(v) => Ok(v),
                                Err(c) => Err(worker.top_level(c)),
                            }
                        }
                    }
                }));
                let r = r.unwrap_or_else(|_| {
                    Err(FlockError::runtime("internal error: the pod crashed", span))
                });
                if let Some(b) = worker.rt.bench() {
                    b.record(&what_for_bench, 1, running_since.elapsed());
                }
                worker.rt.trace(|| {
                    let how = if r.is_ok() { "finished" } else { "failed" };
                    format!(
                        "pod #{id} {how} after {:.1} ms",
                        start.elapsed().as_secs_f64() * 1000.0
                    )
                });
                guard.cell.complete_if_empty(r);
            })
            .map_err(|e| rt(format!("could not start a thread for the pod: {e}"), span))?;
        self.rt.pods().push(PodEntry {
            cell: cell.clone(),
            handle: Some(handle),
        });
        Ok(Value::Future(cell))
    }

    /// `flock bench` inline mode: run a pod call as a plain call, now.
    fn run_inline(
        &mut self,
        cell: Arc<FutureCell>,
        f: Value,
        args: Vec<Value>,
        waits: &[bool],
        span: Span,
    ) -> R<Value> {
        let start = Instant::now();
        let mut values = Vec::with_capacity(args.len());
        let mut failed = None;
        for (v, wait) in args.into_iter().zip(waits) {
            match v {
                Value::Future(c) if *wait => match c.wait() {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                },
                v => values.push(v),
            }
        }
        let r = match failed {
            Some(e) => Err(e),
            None => match self.call_value(f, values, span) {
                Ok(v) => Ok(v),
                Err(Ctrl::Err(e)) => Err(*e),
                Err(c) => Err(self.top_level(c)),
            },
        };
        if let Some(b) = self.rt.bench() {
            b.record(&cell.what, 1, start.elapsed());
        }
        cell.complete_if_empty(r);
        Ok(Value::Future(cell))
    }

    fn await_future(&mut self, cell: &FutureCell, span: Span) -> R<Value> {
        let start = Instant::now();
        // `flock bench`: once a pod[gpu] has submitted its work (its own
        // thread times that), waiting for the GPU and reading back is GPU time.
        let r = match self.rt.bench() {
            Some(b) if cell.kind == PodKind::Gpu => {
                let _ = cell.wait_ready();
                let gpu_wait = Instant::now();
                let r = cell.wait();
                b.record(&cell.what, 0, gpu_wait.elapsed());
                r
            }
            _ => cell.wait(),
        };
        self.rt.forget(cell.id);
        let me = self.thread_id;
        self.rt.trace(|| {
            format!(
                "thread {me} awaited pod #{} (line {}): waited {:.1} ms",
                cell.id,
                crate::modules::line_text(span),
                start.elapsed().as_secs_f64() * 1000.0
            )
        });
        r.map_err(|mut e| {
            e.notes.push(format!(
                "this happened inside `pod[{}]` #{} (`{}`), started at line {} and awaited at line {}",
                cell.kind.name(),
                cell.id,
                cell.what,
                crate::modules::line_text(cell.span),
                crate::modules::line_text(span)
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
        if def.intrinsic {
            let name = def.name.clone().unwrap_or_default();
            return self.call_intrinsic(stdlib::intrinsic_name(&name), frame, span);
        }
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
                Value::F32(x) => *x as f64,
                _ => f64::NAN,
            }
        };
        match name {
            "show" => {
                let parts: Vec<String> = args.iter().map(|v| v.to_string()).collect();
                self.rt
                    .show_line(&parts.join(" "))
                    .map_err(|e| rt(e.to_string(), span))?;
                Ok(Value::Unit)
            }
            "pod_id" => Ok(Value::Int(std::process::id() as i64)),
            "exit" => {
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
            "thread_id" => Ok(Value::Int(self.thread_id as i64)),
            "clock" => Ok(Value::Float(self.rt.start.elapsed().as_secs_f64())),
            "len" => match &args[0] {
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
            "map" => {
                let items = elements(&args[0], span)?;
                let mut out = Builder::new(items.len());
                for v in items.iter() {
                    out.push(self.call_value(args[1].clone(), vec![v], span)?);
                }
                Ok(Value::Array(out.finish()))
            }
            "filter" => {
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
            "reduce" => {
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
                        let xs: Option<Vec<f32>> = items
                            .iter()
                            .map(|v| match v {
                                Value::F32(x) => Some(x),
                                _ => None,
                            })
                            .collect();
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
            "fold" => {
                let mut acc = args[1].clone();
                for v in elements(&args[0], span)?.iter() {
                    acc = self.call_value(args[2].clone(), vec![acc, v], span)?;
                }
                Ok(acc)
            }
            "push" => {
                let mut v = items(&args[0], span)?;
                v.push(args[1].clone());
                Ok(Value::Array(v))
            }
            "str" => Ok(Value::str(&args[0].to_string())),
            "#format" => {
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
            "int" => match &args[0] {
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
            "f32" => match &args[0] {
                Value::Str(s) => s
                    .trim()
                    .parse()
                    .map(Value::F32)
                    .map_err(|_| rt(format!("cannot convert \"{s}\" to f32"), span)),
                v => Ok(Value::F32(num(v) as f32)),
            },
            "assert" => match &args[0] {
                Value::Bool(true) => Ok(Value::Unit),
                _ => Err(rt("assertion failed", span)),
            },
            "assert_eq" => {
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
            "set" => Ok(Value::Set(
                elements(&args[0], span)?.iter().map(Key).collect(),
            )),
            "get" => match (&args[0], &args[1]) {
                (Value::Map(m), k) => Ok(match m.get(&Key(k.clone())) {
                    Some(v) => self.some(v.clone()),
                    None => self.none(),
                }),
                (other, _) => Err(rt(
                    format!("`get` needs a map, found a {}", other.type_name()),
                    span,
                )),
            },
            "insert" => {
                let mut args = args.into_iter();
                match (args.next(), args.next(), args.next()) {
                    (Some(Value::Map(m)), Some(k), Some(v)) => Ok(Value::Map(m.update(Key(k), v))),
                    (Some(Value::Set(s)), Some(x), None) => Ok(Value::Set(s.update(Key(x)))),
                    _ => Err(rt("`insert` needs (map, key, value) or (set, value)", span)),
                }
            }
            "remove" => match (&args[0], &args[1]) {
                (Value::Map(m), k) => Ok(Value::Map(m.without(&Key(k.clone())))),
                (Value::Set(s), x) => Ok(Value::Set(s.without(&Key(x.clone())))),
                (other, _) => Err(rt(
                    format!("`remove` needs a map or set, found a {}", other.type_name()),
                    span,
                )),
            },
            "contains" => Ok(Value::Bool(match (&args[0], &args[1]) {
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
            "keys" | "values" => match &args[0] {
                Value::Map(m) => Ok(Value::Array(if name == "keys" {
                    m.keys().map(|k| k.0.clone()).collect()
                } else {
                    m.values().cloned().collect()
                })),
                other => Err(rt(
                    format!("`{name}` needs a map, found a {}", other.type_name()),
                    span,
                )),
            },
            "union" | "intersect" | "difference" => match (&args[0], &args[1]) {
                (Value::Set(a), Value::Set(b)) => Ok(Value::Set(match name {
                    "union" => a.clone().union(b.clone()),
                    "intersect" => a.clone().intersection(b.clone()),
                    _ => a.clone().relative_complement(b.clone()),
                })),
                _ => Err(rt(format!("`{name}` needs two sets"), span)),
            },
            "zip_with" => {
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
                Value::F32(x) => Ok(Value::F32(x.abs())),
                v => Ok(Value::Float(num(v).abs())),
            },
            // IEEE 754, as on the GPU: `sqrt` of a negative number is NaN.
            "sqrt" | "exp" if matches!(args[0], Value::F32(_)) => {
                let Value::F32(x) = args[0] else {
                    unreachable!()
                };
                Ok(Value::F32(if name == "sqrt" { x.sqrt() } else { x.exp() }))
            }
            "sqrt" => Ok(Value::Float(num(&args[0]).sqrt())),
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
                (Value::F32(b), Value::F32(e)) => Ok(Value::F32(b.powf(*e))),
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
                if let (Value::F32(x), Value::F32(y)) = (a, b) {
                    return Ok(Value::F32(if name == "min" {
                        x.min(*y)
                    } else {
                        x.max(*y)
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

/// Run an isolated pod: start `flock __worker`, send it the request, pass
/// its output lines through, and return its result. If the process ends
/// without a result (it crashed, called `exit`, or was killed), that's an
/// error for whoever awaits the pod, not a crash of this program.
fn run_isolated(rt: &Runtime, req: &crate::wire::Request, id: u64) -> Result<Value, FlockError> {
    use crate::wire::{decode_result, read_frame, F_OUTPUT, F_PARTIAL, F_RESULT};
    use std::process::{Command, Stdio};
    let fail = |msg: String| FlockError::runtime(msg, req.span);

    let exe = std::env::current_exe().map_err(|e| {
        fail(format!(
            "can't find the flock program to start an isolated pod: {e}"
        ))
    })?;
    let mut child = Command::new(exe)
        .arg("__worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| {
            fail(format!(
                "could not start a process for the isolated pod: {e}"
            ))
        })?;
    rt.trace(|| format!("pod #{id} runs in process {}", child.id()));

    // The request is length-prefixed. The pipe then stays open while the pod
    // runs: if this process dies, the OS closes it, and the worker stops.
    let mut stdin = child.stdin.take().expect("piped");
    let bytes = req.encode();
    let written = stdin
        .write_all(&(bytes.len() as u64).to_le_bytes())
        .and_then(|_| stdin.write_all(&bytes))
        .and_then(|_| stdin.flush());
    let mut stdout = child.stdout.take().expect("piped");

    let mut result = None;
    if written.is_ok() {
        while let Ok(Some((tag, payload))) = read_frame(&mut stdout) {
            match tag {
                F_OUTPUT => {
                    let _ = rt.show_line(&String::from_utf8_lossy(&payload));
                }
                F_PARTIAL => {
                    let _ = rt.write_text(&String::from_utf8_lossy(&payload));
                }
                F_RESULT => {
                    result = Some(decode_result(&payload, &rt.defs()).map_err(|m| {
                        fail(format!("couldn't read the isolated pod's result: {m}"))
                    })?);
                    break;
                }
                _ => break,
            }
        }
    }
    drop(stdin); // tells the worker we're done with it
    let status = child.wait();
    match result {
        Some(r) => r,
        None => {
            let how = match status {
                Ok(s) => match s.code() {
                    Some(c) => format!("it exited with code {c}"),
                    None => "it was stopped by the operating system".to_string(),
                },
                Err(e) => format!("its status is unknown ({e})"),
            };
            Err(fail(format!(
                "the isolated pod's process ended without a result: {how}"
            )))
        }
    }
}

/// One step of an assignment target's path (see `Interpreter::place_path`).
enum Step {
    Index(Value, Span),
    Field(usize),
}

/// `xs = push(xs, item)`, where both sides name the same place: a local
/// variable, or a field, index or map value of one. Returns (`xs`, the item).
fn push_in_place<'a>(target: &Expr, value: &'a Expr) -> Option<(&'a Expr, &'a Expr)> {
    let ExprKind::Call { callee, args } = &value.kind else {
        return None;
    };
    let ExprKind::Var {
        res: Res::Builtin("push"),
        ..
    } = &callee.kind
    else {
        return None;
    };
    match &args[..] {
        [xs, item] if same_place(target, xs) => Some((xs, item)),
        _ => None,
    }
}

/// Do `a` and `b` name the same place, rooted in a local variable? An index
/// must be the same pure expression on both sides (a variable, a literal,
/// or fields, indexes and arithmetic on those, like `m[e.key]`), so reading
/// it twice gives the same answer (unless the pushed item changes it, which
/// `push_into` checks).
fn same_place(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (
            ExprKind::Var {
                res: Res::Local(x), ..
            },
            ExprKind::Var {
                res: Res::Local(y), ..
            },
        ) => x == y,
        (
            ExprKind::Field {
                target: ta,
                index: ia,
                ..
            },
            ExprKind::Field {
                target: tb,
                index: ib,
                ..
            },
        ) => ia == ib && same_place(ta, tb),
        (
            ExprKind::Index {
                target: ta,
                index: ia,
            },
            ExprKind::Index {
                target: tb,
                index: ib,
            },
        ) => crate::place::same_index(ia, ib) && same_place(ta, tb),
        _ => false,
    }
}

/// Where an assignment goes (see `Interpreter::place_mut`).
enum Place<'a> {
    Value(&'a mut Value),
    /// An element of an array that stores plain numbers, which has no
    /// `Value` to point at.
    Number(&'a mut Array, usize),
}

impl Place<'_> {
    fn set(self, v: Value) {
        match self {
            Place::Value(p) => *p = v,
            Place::Number(a, i) => a.set(i, v),
        }
    }
}

/// Which shared value `v` is, for values that are a reference to one: two
/// values with the same id are the same value, not just equal ones.
fn heap_id(v: &Value) -> Option<*const ()> {
    match v {
        Value::Array(a) => Some(a.id()),
        Value::Tuple(a) => Some(Arc::as_ptr(a) as *const ()),
        Value::Struct(s) => Some(Arc::as_ptr(s) as *const ()),
        Value::Enum(e) => Some(Arc::as_ptr(e) as *const ()),
        _ => None,
    }
}

/// What a built-in goes through one element at a time.
enum Elements {
    Array(Array),
    /// A range's ints, made as they're needed: building the array first
    /// would take 8 bytes for each.
    Range(i64, i64),
}

/// Like [`items`], for code that only goes through the elements in order.
fn elements(v: &Value, span: Span) -> R<Elements> {
    match v {
        Value::Range(a, b) => {
            check_range(*a, *b, span)?;
            Ok(Elements::Range(*a, *a.max(b)))
        }
        v => items(v, span).map(Elements::Array),
    }
}

impl Elements {
    fn len(&self) -> usize {
        match self {
            Elements::Array(a) => a.len(),
            Elements::Range(a, b) => (b - a) as usize,
        }
    }

    fn get(&self, i: usize) -> Value {
        match self {
            Elements::Array(a) => a.get(i),
            Elements::Range(a, _) => Value::Int(a + i as i64),
        }
    }

    fn first(&self) -> Option<Value> {
        (self.len() > 0).then(|| self.get(0))
    }

    fn iter(&self) -> impl ExactSizeIterator<Item = Value> + '_ {
        (0..self.len()).map(|i| self.get(i))
    }
}

/// Built-ins only go through ranges up to a size, so a mistake like
/// `map(0..1_000_000_000_000, f)` is an error, not a program that never ends
/// or runs out of memory.
fn check_range(a: i64, b: i64, span: Span) -> R<()> {
    if range_len(a, b).map_err(|e| rt(e, span))? > 100_000_000 {
        return Err(rt("range is too large to turn into an array", span));
    }
    Ok(())
}

/// The elements of an array (that same array, not a copy), a range, a
/// string, a map or a set, as an array.
fn items(v: &Value, span: Span) -> R<Array> {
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
fn range_len(a: i64, b: i64) -> Result<i64, String> {
    match b.checked_sub(a) {
        Some(n) => Ok(n.max(0)),
        None => Err(format!(
            "the range {a}..{b} is too large: its length doesn't fit in an int"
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

/// The error for `m[k]` when `k` isn't in `m`.
fn missing_key(k: &Value) -> String {
    format!(
        "the key {} isn't in this map (use `get(m, k)` to get an Option instead)",
        k.repr()
    )
}

fn index_value(t: &Value, i: &Value) -> Result<Value, String> {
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
fn binary(op: BinOp, a: Value, b: Value) -> Result<Value, String> {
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

fn to_f64(v: &Value) -> f64 {
    match v {
        Value::Int(n) => *n as f64,
        Value::Float(x) => *x,
        _ => f64::NAN,
    }
}

/// Float arithmetic follows IEEE 754 (as the GPU does): `1.0 / 0.0` is inf,
/// `0.0 / 0.0` and `1.0 % 0.0` are NaN. Only int `/` and `%` by zero are errors.
fn float_op(op: BinOp, x: f64, y: f64) -> Result<Value, String> {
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

    // QA on #18: `get(m, k)` searched every variant for `Some` / `None`;
    // `set_variants` now finds them once.
    #[test]
    fn option_layouts_are_found_once() {
        let layout = |enum_id: u32, enum_name: &str, index: u32, name: &str| {
            Arc::new(VariantLayout {
                enum_id,
                enum_name: enum_name.into(),
                index,
                name: name.into(),
                field_names: None,
                arity: 0,
            })
        };
        let mut it = Interpreter::new(Runtime::new(Box::new(std::io::sink()), false));
        assert!(it.option.is_none());
        it.set_variants(&[
            layout(1, "Color", 0, "Red"),
            layout(0, "Option", 1, "None"),
            layout(0, "Option", 0, "Some"),
        ]);
        let [some, none] = it.option.clone().expect("found");
        assert_eq!((some.name.as_str(), none.name.as_str()), ("Some", "None"));
        assert!(Arc::ptr_eq(&it.option_variant(0), &some));
        assert!(Arc::ptr_eq(&it.option_variant(1), &none));
    }

    // Review #5: if a pod's thread dies before completing its future,
    // `await` must get an error instead of waiting forever.
    #[test]
    fn crashed_pod_still_completes_its_future() {
        let cell = Arc::new(FutureCell::new(
            1,
            PodKind::Thread,
            Span::new(1, 1, 1),
            "f".into(),
        ));
        let guard = CompleteOnDrop {
            cell: cell.clone(),
            span: Span::new(1, 1, 1),
        };
        let t = std::thread::spawn(move || {
            let _guard = guard;
            panic!("simulated crash outside the interpreter");
        });
        assert!(t.join().is_err());
        let r = cell.wait(); // would block forever without the guard
        assert!(r.unwrap_err().message.contains("the pod crashed"));
    }

    /// Check and run `src` on a fresh interpreter (without waiting for pods
    /// at the end), returning the runtime so tests can inspect it.
    fn run_program(src: &str) -> Arc<Runtime> {
        let mut program = crate::parser::parse(crate::lexer::lex(src).unwrap()).unwrap();
        let mut checker = crate::check::Checker::new(false);
        let out = checker.check_program(&mut program).unwrap();
        let rt = Runtime::new(Box::new(std::io::sink()), false);
        let mut interp = Interpreter::new(rt.clone());
        interp
            .run(
                &program,
                checker.global_count,
                checker.top_slots(),
                checker.type_names(),
                out.main,
            )
            .unwrap();
        rt
    }

    // Review #5 (re-review): the runtime must stop tracking a pod once it has
    // been awaited, so its thread is joined and freed right away instead of
    // piling up until the program exits. Deterministic on every OS, unlike
    // running out of threads.
    #[test]
    fn awaited_pods_are_not_kept_around() {
        let rt = run_program(
            "fn sq(x: int) -> int { return x * x }\nvar t = 0\nfor i in 0..200 { t = t + await pod[thread] sq(i) }\n",
        );
        assert_eq!(rt.pods().len(), 0, "awaited pods are still tracked");
    }

    // Review of PR #10: a loop that queues pods much faster than they run
    // (each waits for a slow one) must not start them all at once.
    #[test]
    fn main_program_waits_for_a_pod_slot() {
        let rt = run_program(
            "fn slow() -> int {\n  var s = 0\n  for i in 0..200_000 { s = s + 1 }\n  return s\n}\nfn inc(x: int) -> int { return x + 1 }\nlet first = pod[thread] slow()\nlet rest = map(0..600, (i) => pod[thread] inc(first))\nshow(fold(rest, 0, (acc, f) => acc + await f))\n",
        );
        let peak = rt.peak_live_pods();
        assert!(
            peak as usize <= MAX_LIVE_PODS,
            "{peak} pods were running at once"
        );
    }

    // Review of PR #10: a pod that has waited for its future argument must
    // stop tracking it, like `await` does. Otherwise a chain of pod[gpu]s
    // keeps up to MAX_LIVE_PODS results in GPU memory until the program ends.
    #[test]
    fn chained_pods_are_not_kept() {
        let rt = run_program(
            "fn slow() -> int {\n  var s = 0\n  for i in 0..200_000 { s = s + 1 }\n  return s\n}\nfn inc(x: int) -> int { return x + 1 }\nvar w = pod[thread] slow()\nfor i in 0..100 { w = pod[thread] inc(w) }\nshow(await w)\n",
        );
        assert_eq!(
            rt.pods().len(),
            0,
            "pods used as arguments are still tracked"
        );
    }

    // Phase 7 step 0: array built-ins iterate the array in place; they used
    // to copy the whole array before every map / filter / fold.
    #[test]
    fn array_builtins_borrow_their_input() {
        let arr = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let Value::Array(inner) = &arr else {
            unreachable!()
        };
        let Ok(got) = items(&arr, Span::new(1, 1, 1)) else {
            panic!("items failed")
        };
        assert!(got.same(inner));
    }

    // Review #5 (re-review): a pod must get the same native stack as the main
    // program, so recursion that works inline also works in a pod.
    #[test]
    fn pod_stack_matches_main_thread() {
        assert_eq!(POD_STACK_SIZE, crate::STACK_SIZE);
    }

    #[test]
    fn first_result_wins() {
        let cell = FutureCell::new(1, PodKind::Thread, Span::new(1, 1, 1), "f".into());
        cell.complete_if_empty(Ok(Value::Int(1)));
        cell.complete_if_empty(Ok(Value::Int(2)));
        assert!(cell.wait().unwrap().equals(&Value::Int(1)));
    }
}
