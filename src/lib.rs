#![recursion_limit = "256"]
//! Flock: a small functional language with call-site placement.
//!
//! Pipeline: source → [`lexer`] → [`parser`] → [`check`] (types, scoping,
//! slot resolution) → [`interp`] (runs it).

pub mod array;
pub mod ast;
pub mod bench;
pub mod builtins;
pub mod check;
pub mod error;
#[cfg(feature = "game")]
pub mod game;
#[cfg(not(feature = "game"))]
#[path = "game/without.rs"]
pub mod game;
pub mod gpu;
pub mod interp;
pub mod lexer;
pub mod mailbox;
pub mod modules;
pub mod parser;
pub mod place;
pub mod reach;
pub mod shared;
pub mod types;
pub mod value;
pub mod wire;
mod worker;

use std::io::Write;
use std::sync::Arc;

use check::Checker;
use error::FlockError;
use interp::{Interpreter, Runtime, SentProgram};
use value::Value;
pub use worker::run_worker;

/// The most native stack a program or a pod can count on. A tree-walking
/// interpreter uses the native stack for recursion, so give it plenty
/// (reserved, not used).
const CALL_STACK: usize = 1024 * 1024 * 1024;

/// How much of a stack can be used when `await` still runs a pod on it.
const INLINE_STACK: usize = CALL_STACK / 4;

/// Stack size for the threads that run Flock code, the main one and those
/// for pods: a pod that runs on the stack of another one still has
/// `CALL_STACK` left.
pub const STACK_SIZE: usize = CALL_STACK + INLINE_STACK;

/// Checker + interpreter that keep their state between runs (for the REPL).
pub struct Session {
    checker: Checker,
    interp: Interpreter,
    repl: bool,
    /// How many module files the entries that passed the checks have loaded.
    files: usize,
    /// Every function, lambda and struct checked so far.
    defs: Arc<ast::Defs>,
    /// `flock bench`: how to run pod calls.
    bench: Option<interp::BenchMode>,
    /// `flock test`: don't call `main`; collect the `test_*` functions.
    test_mode: bool,
    /// The `test_*` functions found: name, global slot, where.
    tests: Vec<(String, u32, error::Span)>,
}

impl Session {
    /// `repl`: top-level expressions may produce values (they get printed),
    /// and `main` is not called automatically. `trace` logs pod activity.
    pub fn new(out: Box<dyn Write + Send>, repl: bool, trace: bool) -> Self {
        let rt = Runtime::new(out, trace);
        rt.set_program(SentProgram::new(repl), Default::default());
        Session {
            checker: Checker::new(repl),
            interp: Interpreter::new(rt),
            repl,
            files: modules::file_count(),
            defs: Default::default(),
            bench: None,
            test_mode: false,
            tests: Vec::new(),
        }
    }

    /// A session for `flock bench`: every pod call runs as `mode` says.
    pub fn new_bench(out: Box<dyn Write + Send>, mode: interp::BenchMode) -> Self {
        let mut s = Session::new(out, false, false);
        s.bench = Some(mode);
        s
    }

    /// Times per function so far (`flock bench`).
    pub fn bench_stats(&self) -> Vec<(String, interp::BenchStat)> {
        match self.interp.runtime().bench() {
            Some(b) => {
                let s = b.stats.lock().unwrap_or_else(|e| e.into_inner());
                s.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
            None => Vec::new(),
        }
    }

    /// How many threads were started so far to run pods.
    pub fn pod_threads_started(&self) -> usize {
        self.interp.runtime().pool.threads_started()
    }

    /// Check and run `source`. Nothing runs if the checker finds an error.
    pub fn run(&mut self, source: &str) -> Result<Option<Value>, FlockError> {
        // An error in a game leaves its window open.
        self.run_program(source)
            .inspect_err(|_| game::window::close())
    }

    fn run_program(&mut self, source: &str) -> Result<Option<Value>, FlockError> {
        if self.repl {
            modules::forget_files_after(self.files);
        }
        let (mut program, source) = modules::load(source)?;
        let source = source.as_str();
        let saved = self.checker.clone();
        let out = match self.checker.check_program(&mut program) {
            Ok(out) => out,
            Err(e) => {
                self.checker = saved; // forget half-checked definitions
                return Err(e);
            }
        };
        self.files = modules::file_count();
        let main = if self.repl || self.test_mode {
            None
        } else {
            out.main
        };
        if self.test_mode {
            self.tests = program
                .stmts
                .iter()
                .filter_map(|s| match &s.kind {
                    ast::StmtKind::Fn(def)
                        if def.params.is_empty()
                            && def.name.as_deref().is_some_and(|n| n.starts_with("test_")) =>
                    {
                        Some((def.name.clone().unwrap_or_default(), def.global, def.span))
                    }
                    _ => None,
                })
                .collect();
        }
        match self.bench {
            Some(mode) => {
                // Any function a pod runs may be sent to the GPU.
                let (fns, gpu_reasons) = self.checker.gpu_candidates();
                self.interp.set_gpu_fns(fns);
                self.interp.runtime().enable_bench(interp::Bench {
                    mode,
                    gpu_reasons,
                    stats: Default::default(),
                });
            }
            None => self.interp.set_gpu_fns(self.checker.gpu_fns()),
        }
        // Isolated pods get the same program, so record it before running.
        let variants = self.checker.variant_layouts();
        Arc::make_mut(&mut self.defs).add_checked(&program, &self.checker, &variants);
        self.interp.set_variants(&variants);
        self.interp.runtime().add_source(source, self.defs.clone());
        let result = self.interp.run(
            &program,
            self.checker.global_count,
            self.checker.top_slots(),
            self.checker.type_names(),
            main,
        );
        // A program isn't finished until its pods are, even when it failed:
        // their output and warnings must not be lost. The REPL keeps pods
        // running between entries, but frees finished ones.
        if self.repl {
            self.interp.runtime().report_lost_failures();
            // An entry that failed while running defines nothing: forget its
            // names so they can't be used half-set.
            if result.is_err() {
                self.checker.forget_names(saved);
                self.interp.runtime().last_source_failed();
            }
        } else {
            let end = self.interp.runtime().clone().wait_for_pods();
            return result.and_then(|v| end.map(|()| v));
        }
        result
    }
}

/// One `test_*` function's outcome.
pub struct TestResult {
    pub name: String,
    pub span: error::Span,
    pub error: Option<FlockError>,
}

/// The outcome of the tests in one file: the tests that ran, and how many
/// were skipped because their name didn't match the filter.
pub struct TestRun {
    pub results: Vec<TestResult>,
    pub skipped: usize,
}

impl Session {
    /// `flock test`: check and run `source` (its top-level code, not
    /// `main`), then call each `test_*` function that takes no parameters.
    /// A test fails when it stops with an error (like a failed `assert`).
    /// With a `filter`, only the tests whose name contains it are called;
    /// the others are counted as skipped.
    pub fn run_tests(&mut self, source: &str, filter: Option<&str>) -> Result<TestRun, FlockError> {
        self.test_mode = true;
        self.interp.runtime().set_testing();
        self.run(source)?;
        let mut results = Vec::new();
        let mut skipped = 0;
        for (name, slot, span) in std::mem::take(&mut self.tests) {
            if filter.is_some_and(|f| !name.contains(f)) {
                skipped += 1;
                continue;
            }
            let r = self.interp.call_global(slot, span);
            game::window::close(); // if it failed in a game
            let end = self.interp.runtime().clone().wait_for_pods();
            results.push(TestResult {
                name,
                span,
                error: r.err().or(end.err()),
            });
        }
        Ok(TestRun { results, skipped })
    }
}

/// Lex, parse, check and run a whole program, writing `show` output to `out`.
pub fn run_source(
    source: &str,
    out: Box<dyn Write + Send>,
    trace: bool,
) -> Result<Option<Value>, FlockError> {
    Session::new(out, false, trace).run(source)
}

/// `flock gpu-plan`: check a program and describe how each `pod[gpu]`
/// function is split into GPU kernels (with their WGSL code if `wgsl`).
pub fn gpu_plan(source: &str, wgsl: bool) -> Result<String, FlockError> {
    let (mut program, _) = modules::load(source)?;
    let mut checker = Checker::new(false);
    checker.check_program(&mut program)?;
    let mut fns: Vec<_> = checker.gpu_fns().into_values().collect();
    fns.sort_by(|a, b| a.name.cmp(&b.name));
    if fns.is_empty() {
        return Ok("this program has no pod[gpu] calls\n".into());
    }
    let mut out = String::new();
    for gf in fns {
        out.push_str(&gf.describe());
        if wgsl {
            for (i, step) in gf.steps.iter().enumerate() {
                for src in gpu::wgsl::step_kernels(&gf, step) {
                    out.push_str(&format!("\n// kernel {}\n{src}", i + 1));
                }
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// Lex, parse and check a program without running it.
pub fn check_source(source: &str) -> Result<(), FlockError> {
    let (mut program, _) = modules::load(source)?;
    Checker::new(false).check_program(&mut program).map(|_| ())
}
