//! Runs a checked program. The parts:
//!
//! - `tree.rs`: the tree-walking interpreter (statements and expressions)
//! - `builtins.rs`, `stdlib.rs`: the functions written in Rust
//! - `ops.rs`: arithmetic, comparing, indexing
//! - `pods.rs`: starting pods and waiting for them
//! - `workers.rs`: the processes that run isolated pods
//! - `pool.rs`: the threads that run pods
//! - `runtime.rs`: what the main program and its pods share
//!
//! Calls go through `call_value`, which is all that the built-ins and the
//! pods know about how Flock code is run.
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
use std::time::Instant;

use crate::array::{Array, Builder};
use crate::ast::*;
use crate::builtins::{Builtin, Extern};
use crate::error::{ErrorKind, FlockError, Span};
use crate::place::{growth, Growth};
use crate::value::{Closure, EnumValue, FStr, FutureCell, Key, StructValue, Value};

/// Maximum nested function calls before reporting a stack overflow.
pub const MAX_DEPTH: usize = 10_000;

mod builtins;
mod ops;
mod pods;
pub mod pool;
mod runtime;
pub mod stdlib;
mod tree;
pub mod vm;
mod waiting;
mod workers;

use ops::*;
pub(crate) use pods::in_update_message;
pub use pool::{Pool, POD_STACK_SIZE};
pub use runtime::*;
use waiting::{check_circle, Awaits, Wait, Waiter};
pub use workers::{SentProgram, Source, Workers};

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

/// For `game.run` in a pod.
pub(crate) const WINDOW_IN_A_POD: &str =
    "a pod can't open a window: only the main program can run a game";

fn rt(msg: impl Into<String>, span: Span) -> Ctrl {
    Ctrl::Err(Box::new(FlockError::runtime(msg, span)))
}

/// One interpreter runs on one thread: the main program, or one pod.
pub struct Interpreter {
    rt: Arc<Runtime>,
    /// Functions and top-level `let` constants. A pod gets a snapshot, so
    /// this is copied when it changes while a pod still has it.
    globals: Arc<Vec<Value>>,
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
    /// The pod's own future; `None` for the main program.
    me: Option<Arc<FutureCell>>,
    /// Is it in an update of a `Shared`? Nothing in there may wait for other
    /// pods: they may be waiting for the update to end.
    updating: Option<Span>,
    /// Nested calls, on either engine (1: the top level).
    depth: usize,
    /// The bytecode engine, if it's on.
    vm_on: bool,
    vm: vm::Vm,
}

impl Interpreter {
    pub fn new(rt: Arc<Runtime>) -> Self {
        Interpreter {
            rt,
            globals: Arc::default(),
            frames: vec![Vec::new()],
            type_names: Arc::new(Vec::new()),
            gpu_fns: Arc::new(HashMap::new()),
            variants: Arc::new(HashMap::new()),
            option: None,
            thread_id: 0,
            me: None,
            updating: None,
            depth: 1,
            vm_on: vm::enabled(),
            vm: vm::Vm::default(),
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
        let code = if self.vm_on {
            vm::top_level(program, top_slots, &self.globals, &self.variants)
        } else {
            None
        };
        if let Some(code) = code {
            match self.run_top_level(code) {
                Ok(v) => last = Some(v),
                Err(c) => return Err(self.top_level(c)),
            }
        } else {
            for stmt in &program.stmts {
                match self.exec(stmt) {
                    Ok(v) => last = Some(v),
                    Err(c) => return Err(self.top_level(c)),
                }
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
        let globals = Arc::make_mut(&mut self.globals);
        globals.resize(global_count as usize, Value::Uninit);
        self.frames.truncate(1);
        self.frames[0].resize(top_slots as usize, Value::Unit);
        // Functions exist before any code runs, so they can be called early.
        for program in programs {
            for stmt in &program.stmts {
                if let StmtKind::Fn(def) = &stmt.kind {
                    globals[def.global as usize] = Value::Func(Arc::new(Closure {
                        def: def.clone(),
                        captured: Vec::new(),
                    }));
                }
            }
        }
    }

    /// In an isolated pod's worker: `prepare` for what was added to the
    /// program. The new constants haven't been sent yet.
    pub fn prepare_worker(
        &mut self,
        programs: &[Program],
        global_count: u32,
        top_slots: u32,
        type_names: Vec<Arc<str>>,
    ) {
        let known = self.globals.len();
        self.prepare(programs, global_count, top_slots, type_names);
        for v in &mut Arc::make_mut(&mut self.globals)[known..] {
            if matches!(v, Value::Uninit) {
                *v = Value::NotUsed;
            }
        }
    }

    /// Run one call as an isolated pod's worker, numbered like the parent's
    /// pod. `globals` are the ones it can use, by slot, that weren't sent
    /// for an earlier call; those stay. Everything else starts afresh, with
    /// `rt` made for this call.
    pub fn call_as_pod(
        &mut self,
        rt: Arc<Runtime>,
        pod_id: u64,
        globals: Vec<(u32, Value)>,
        f: Value,
        args: Vec<Value>,
        span: Span,
    ) -> Result<Value, FlockError> {
        self.rt = rt;
        self.thread_id = pod_id;
        self.frames.truncate(1);
        for (slot, v) in globals {
            if slot as usize >= self.globals.len() {
                return Err(FlockError::runtime(
                    format!("bad isolated pod request: there is no constant {slot}"),
                    span,
                ));
            }
            self.set_global(slot, v);
        }
        self.call_value(f, args, span)
            .map_err(|c| self.top_level(c))
    }

    fn set_global(&mut self, slot: u32, v: Value) {
        Arc::make_mut(&mut self.globals)[slot as usize] = v;
    }

    fn top_level(&mut self, c: Ctrl) -> FlockError {
        self.frames.truncate(1);
        self.depth = 1;
        match c {
            Ctrl::Err(e) => *e,
            // The checker rejects these; keep a sensible message anyway.
            _ => FlockError::runtime("`return`/`break` outside its scope", Span::new(1, 1, 1)),
        }
    }

    fn call_value(&mut self, f: Value, args: Vec<Value>, span: Span) -> R<Value> {
        match f {
            Value::Func(closure) => self.call_closure(&closure, args, span),
            Value::Builtin(name) => self.call_builtin(name, args, span),
            other => Err(rt(format!("a {} is not callable", other.type_name()), span)),
        }
    }

    /// Like `call_value`, for built-ins that call `f` once per element: it
    /// isn't copied, and on the VM the arguments go straight to registers.
    fn call_each<const N: usize>(&mut self, f: &Value, args: [Value; N], span: Span) -> R<Value> {
        if let (true, Value::Func(c)) = (self.vm_on, f) {
            if let Some(code) = vm::code_of(&c.def, &self.globals, &self.variants) {
                return self.run_code(c, code, args, span);
            }
        }
        self.call_value(f.clone(), args.into(), span)
    }

    fn call_closure(&mut self, closure: &Closure, args: Vec<Value>, span: Span) -> R<Value> {
        self.call_with_frame(closure, args, span)
    }

    /// One more nested call, or an error if there are too many.
    #[inline]
    fn enter(&mut self, span: Span) -> R<()> {
        if self.depth >= MAX_DEPTH {
            return Err(rt(
                format!("stack overflow: more than {MAX_DEPTH} nested calls (infinite recursion?)"),
                span,
            ));
        }
        self.depth += 1;
        Ok(())
    }

    /// For calls that use the native stack: a pool thread that used a lot of
    /// it doesn't keep that memory.
    #[inline]
    fn note_deep_stack(&self) {
        if self.depth > 256 {
            pool::note_deep_stack();
        }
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
            let f = def.native.expect("set by the checker");
            return self.call_extern(f, frame, span);
        }
        if self.vm_on {
            if let Some(code) = vm::code_of(def, &self.globals, &self.variants) {
                return self.run_code(closure, code, frame, span);
            }
        }
        self.enter(span)?;
        self.note_deep_stack();
        frame.resize(def.frame_size as usize, Value::Unit);
        for (dest, v) in &closure.captured {
            frame[*dest as usize] = v.clone();
        }
        self.frames.push(frame);
        let r = self.block(&def.body);
        self.frames.pop();
        self.depth -= 1;
        match r {
            Err(Ctrl::Return(v)) => Ok(v),
            // Lambdas return their last expression; named functions only via `return`.
            Ok(v) if def.name.is_none() => Ok(v),
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::pods::CompleteOnDrop;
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
        run_program_with(src, |_| ())
    }

    pub(super) fn run_program_with(src: &str, setup: impl FnOnce(&Runtime)) -> Arc<Runtime> {
        run_and_look(src, setup, |_| ())
    }

    /// `look` sees the interpreter at the end.
    fn run_and_look(
        src: &str,
        setup: impl FnOnce(&Runtime),
        look: impl FnOnce(&Interpreter),
    ) -> Arc<Runtime> {
        let mut program = crate::parser::parse(crate::lexer::lex(src).unwrap()).unwrap();
        let mut checker = crate::check::Checker::new(false);
        let out = checker.check_program(&mut program).unwrap();
        let rt = Runtime::new(Box::new(std::io::sink()), false);
        setup(&rt);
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
        look(&interp);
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
        assert_eq!(rt.pool.queued(), 0, "awaited pods are still tracked");
        assert_eq!(rt.failed().len(), 0);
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
            rt.pool.queued(),
            0,
            "pods used as arguments are still tracked"
        );
    }

    // Review of #89: each failed pod in a chain was listed as one that nobody
    // awaited, because the next one hadn't run yet. That kept all the errors.
    #[test]
    fn a_failing_chain_leaves_nothing_behind() {
        let rt = run_program(
            "fn slow() -> int {\n  var s = 0\n  for i in 0..200_000 { s = s + 1 }\n  return s % 0\n}\nfn inc(x: int) -> int { return x + 1 }\nvar w = pod[thread] slow()\nfor i in 0..200 { w = pod[thread] inc(w) }\nshow(await w else 0)\n",
        );
        assert_eq!(rt.failed().len(), 0);
    }

    // Review of #89: a pod asked all its arguments to tell when they're done.
    // One that failed early was kept by those that take long.
    #[test]
    fn a_pod_that_failed_early_isnt_kept_by_its_other_arguments() {
        let source = "fn bad() -> int { return 1 % 0 }
fn slow() -> int { while clock() < 2.0 { }\n return 0 }
fn add(a: int, b: int) -> int { return a + b }
let s = pod[thread] slow()
for i in 0..100 { let _ = await pod[thread] add(pod[thread] bad(), s) else 0 }
";
        let mut found = 0;
        run_and_look(
            source,
            |_| (),
            |it| {
                for v in it.globals.iter() {
                    if let Value::Future(cell) = v {
                        assert_eq!(cell.waiters(), 0);
                        found += 1;
                    }
                }
            },
        );
        assert_eq!(found, 1);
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
