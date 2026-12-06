//! Flock: a small functional language with call-site placement.

pub mod ast;
pub mod error;
pub mod interp;
pub mod lexer;
pub mod parser;
pub mod value;

use std::io::Write;

use error::FlockError;
use interp::Interpreter;
use value::Value;

/// Stack size for the interpreter thread. A tree-walking interpreter uses
/// the native stack for recursion, so give it plenty (reserved, not used).
pub const STACK_SIZE: usize = 1024 * 1024 * 1024;

/// Lex, parse and run a whole program, writing `show` output to `out`.
pub fn run_source<W: Write>(source: &str, out: W) -> Result<Option<Value>, FlockError> {
    let tokens = lexer::lex(source)?;
    let program = parser::parse(tokens)?;
    Interpreter::new(out).run(&program)
}
