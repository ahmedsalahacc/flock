//! Flock: a small functional language with call-site placement.

pub mod ast;
pub mod error;
pub mod interp;
pub mod lexer;
pub mod parser;

use std::io::Write;

use error::FlockError;
use interp::{Interpreter, Value};

/// Lex, parse and run a whole program, writing `show` output to `out`.
pub fn run_source<W: Write>(source: &str, out: W) -> Result<Option<Value>, FlockError> {
    let tokens = lexer::lex(source)?;
    let program = parser::parse(tokens)?;
    Interpreter::new(out).run(&program)
}
