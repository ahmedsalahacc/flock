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
use interp::Interpreter;
use value::Value;

/// Stack size for the interpreter thread. A tree-walking interpreter uses
/// the native stack for recursion, so give it plenty (reserved, not used).
pub const STACK_SIZE: usize = 1024 * 1024 * 1024;

/// Checker + interpreter that keep their state between runs (for the REPL).
pub struct Session<W: Write> {
    checker: Checker,
    interp: Interpreter<W>,
    repl: bool,
}

impl<W: Write> Session<W> {
    /// `repl`: top-level expressions may produce values (they get printed),
    /// and `main` is not called automatically.
    pub fn new(out: W, repl: bool) -> Self {
        Session {
            checker: Checker::new(repl),
            interp: Interpreter::new(out),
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
        self.interp.run(
            &program,
            self.checker.global_count,
            self.checker.top_slots(),
            self.checker.type_names(),
            main,
        )
    }
}

/// Lex, parse, check and run a whole program, writing `show` output to `out`.
pub fn run_source<W: Write>(source: &str, out: W) -> Result<Option<Value>, FlockError> {
    Session::new(out, false).run(source)
}

/// Lex, parse and check a program without running it.
pub fn check_source(source: &str) -> Result<(), FlockError> {
    let mut program = parser::parse(lexer::lex(source)?)?;
    Checker::new(false).check_program(&mut program).map(|_| ())
}
