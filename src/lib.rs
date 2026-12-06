//! Flock: a small functional language with call-site placement.
//!
//! Pipeline: source → [`lexer`] → [`parser`] → [`check`] (types, scoping,
//! slot resolution) → [`interp`] (runs it).

pub mod ast;
pub mod check;
pub mod error;
pub mod interp;
pub mod lexer;
pub mod parser;
pub mod types;
pub mod value;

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
}

impl Session {
    /// `repl`: top-level expressions may produce values (they get printed),
    /// and `main` is not called automatically. `trace` logs pod activity.
    pub fn new(out: Box<dyn Write + Send>, repl: bool, trace: bool) -> Self {
        Session {
            checker: Checker::new(repl),
            interp: Interpreter::new(Runtime::new(out, trace)),
            repl,
        }
    }

    /// Check and run `source`. Nothing runs if the checker finds an error.
    pub fn run(&mut self, source: &str) -> Result<Option<Value>, FlockError> {
        let mut program = parser::parse(lexer::lex(source)?)?;
        let saved = self.checker.clone();
        let out = match self.checker.check_program(&mut program) {
            Ok(out) => out,
            Err(e) => {
                self.checker = saved; // forget half-checked definitions
                return Err(e);
            }
        };
        let main = if self.repl { None } else { out.main };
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
            }
        } else {
            self.interp.runtime().wait_for_pods();
        }
        result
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

/// Lex, parse and check a program without running it.
pub fn check_source(source: &str) -> Result<(), FlockError> {
    let mut program = parser::parse(lexer::lex(source)?)?;
    Checker::new(false).check_program(&mut program).map(|_| ())
}
