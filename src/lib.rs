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
pub mod gpu;
pub mod interp;
pub mod lexer;
pub mod modules;
pub mod parser;
pub mod place;
pub mod reach;
pub mod types;
pub mod value;
pub mod wire;

use std::io::Write;

use check::Checker;
use error::FlockError;
use interp::{Interpreter, Runtime};
use value::Value;

/// Stack size for the interpreter thread. A tree-walking interpreter uses
/// the native stack for recursion, so give it plenty (reserved, not used).
pub const STACK_SIZE: usize = 1024 * 1024 * 1024;

/// Checker + interpreter that keep their state between runs (for the REPL).
pub struct Session {
    checker: Checker,
    interp: Interpreter,
    repl: bool,
    /// Every function, lambda and struct checked so far.
    defs: ast::Defs,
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
        Session {
            checker: Checker::new(repl),
            interp: Interpreter::new(Runtime::new(out, trace)),
            repl,
            defs: ast::Defs::default(),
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

    /// Check and run `source`. Nothing runs if the checker finds an error.
    pub fn run(&mut self, source: &str) -> Result<Option<Value>, FlockError> {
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
        self.defs.add_program(&program);
        for l in self.checker.struct_layouts() {
            self.defs.layouts.insert(l.id, l);
        }
        let variants = self.checker.variant_layouts();
        for v in &variants {
            self.defs.variants.insert((v.enum_id, v.index), v.clone());
        }
        self.interp.set_variants(&variants);
        self.interp
            .runtime()
            .add_source(self.repl, source, self.defs.clone());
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
            self.interp.runtime().reap();
            // An entry that failed while running defines nothing: forget its
            // names so they can't be used half-set.
            if result.is_err() {
                self.checker = saved;
                self.interp.runtime().drop_last_source();
            }
        } else {
            self.interp.runtime().wait_for_pods();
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
            self.interp.runtime().wait_for_pods();
            results.push(TestResult {
                name,
                span,
                error: r.err(),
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

/// The `flock __worker` command: run one call for an isolated pod.
///
/// Reads a [`wire::Request`] from stdin, checks the same program the parent
/// checked (so every function, lambda and struct has the same number),
/// runs the call, and writes the output lines and the result as frames to
/// stdout.
pub fn run_worker() -> std::process::ExitCode {
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let send_result_at = |r: &Result<Value, FlockError>, span| {
        let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
        let _ = wire::write_frame(&mut *out, wire::F_RESULT, &wire::encode_result(r, span));
    };
    let send_result = |r: &_| send_result_at(r, error::Span::new(1, 1, 1));
    let fail = |msg: String| Err(FlockError::runtime(msg, error::Span::new(1, 1, 1)));

    // The request is length-prefixed; after it, stdin stays open for as long
    // as the parent is alive.
    let mut stdin = std::io::stdin().lock();
    let mut len = [0u8; 8];
    let read = stdin
        .read_exact(&mut len)
        .and_then(|_| wire::read_message(&mut stdin, u64::from_le_bytes(len)));
    drop(stdin);
    let Ok(input) = read else {
        send_result(&fail("the isolated pod couldn't read its request".into()));
        return std::process::ExitCode::FAILURE;
    };
    // If the parent goes away (killed or crashed), the OS closes our stdin:
    // stop instead of running on with nobody to read the result.
    std::thread::spawn(|| {
        let mut rest = [0u8; 64];
        loop {
            match std::io::stdin().read(&mut rest) {
                Ok(0) | Err(_) => std::process::exit(1),
                Ok(_) => {}
            }
        }
    });
    let req = match wire::Request::decode(&input) {
        Ok(r) => r,
        Err(m) => {
            send_result(&fail(format!("bad isolated pod request: {m}")));
            return std::process::ExitCode::FAILURE;
        }
    };

    interp::stdlib::set_in_worker();
    interp::stdlib::set_args(req.program_args.clone());
    // Check the same program, in the same order, as the parent did.
    let rt = Runtime::new(Box::new(wire::LineFramer::new(stdout.clone())), req.trace);
    let mut checker = Checker::new(req.repl);
    let mut programs = Vec::new();
    let mut defs = ast::Defs::default();
    for src in &req.sources {
        let checked = modules::load(src)
            .map(|(p, _)| p)
            .and_then(|mut p| checker.check_program(&mut p).map(|_| p));
        match checked {
            Ok(p) => {
                defs.add_program(&p);
                rt.add_source(req.repl, src, ast::Defs::default());
                programs.push(p);
            }
            Err(e) => {
                send_result(&Err(e));
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    for l in checker.struct_layouts() {
        defs.layouts.insert(l.id, l);
    }
    let variants = checker.variant_layouts();
    for v in &variants {
        defs.variants.insert((v.enum_id, v.index), v.clone());
    }
    // Nested isolated pods need the definitions too.
    if let Some(last) = req.sources.last() {
        rt.drop_last_source();
        rt.add_source(req.repl, last, defs.clone());
    }

    let mut interp = Interpreter::new(rt.clone());
    interp.set_gpu_fns(checker.gpu_fns());
    interp.set_variants(&variants);
    interp.prepare(
        &programs,
        checker.global_count,
        checker.top_slots(),
        checker.type_names(),
    );
    let decoded = wire::decode_globals(&req.globals, &defs).and_then(|g| {
        let callee = wire::decode_value(&mut wire::Dec::new(&req.callee), &defs)?;
        let args = wire::decode_values(&req.args, &defs)?;
        Ok((g, callee, args))
    });
    // Don't keep the message in memory while the pod runs.
    let (pod_id, span) = (req.pod_id, req.span);
    drop(req);
    drop(input);
    let result = match decoded {
        Ok((globals, callee, args)) => interp.call_as_pod(pod_id, globals, callee, args, span),
        Err(m) => fail(format!("bad isolated pod request: {m}")),
    };
    rt.flush();
    // The pod isn't finished until the pods it started are.
    rt.wait_for_pods();
    send_result_at(&result, span);
    std::process::ExitCode::SUCCESS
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
