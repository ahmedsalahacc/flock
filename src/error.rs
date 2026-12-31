//! Errors with source locations, rendered with a snippet and a caret.

use std::fmt;

/// A position in the source: 1-based line and column, plus byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    pub line: usize,
    pub col: usize,
    pub len: usize,
}

impl Span {
    pub fn new(line: usize, col: usize, len: usize) -> Self {
        Span {
            line,
            col,
            len: len.max(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Syntax,
    /// Found by the checker before the program runs (types, scoping, unused values).
    Check,
    Runtime,
    /// A runtime error: the program is stuck (see `interp/waiting.rs`). Not
    /// for `await f else v`: the whole program ends.
    Stuck,
}

#[derive(Debug, Clone)]
pub struct FlockError {
    pub kind: ErrorKind,
    pub message: String,
    pub span: Span,
    /// Extra context, e.g. which pod an error came from.
    pub notes: Vec<String>,
}

impl FlockError {
    pub fn syntax(message: impl Into<String>, span: Span) -> Self {
        FlockError {
            kind: ErrorKind::Syntax,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }
    pub fn check(message: impl Into<String>, span: Span) -> Self {
        FlockError {
            kind: ErrorKind::Check,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }
    pub fn runtime(message: impl Into<String>, span: Span) -> Self {
        FlockError {
            kind: ErrorKind::Runtime,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }

    pub fn stuck(message: impl Into<String>, span: Span) -> Self {
        FlockError {
            kind: ErrorKind::Stuck,
            ..FlockError::runtime(message, span)
        }
    }

    /// Render like:
    /// ```text
    /// error[runtime]: division by zero
    ///  --> examples/bad.flk:3:9
    ///   |
    /// 3 | show(1 / 0)
    ///   |        ^
    /// ```
    pub fn render(&self, file: &str, source: &str) -> String {
        // An error in an imported module: show that module's file and line.
        if let Some((file, text, span)) = crate::modules::locate(self.span) {
            let mut e = self.clone();
            e.span = span;
            return e.render(&file, &text);
        }
        let kind = match self.kind {
            ErrorKind::Syntax => "syntax",
            ErrorKind::Check => "check",
            ErrorKind::Runtime | ErrorKind::Stuck => "runtime",
        };
        let line_text = source
            .lines()
            .nth(self.span.line.saturating_sub(1))
            .unwrap_or("");
        let line_text = line_text.trim_end_matches('\r');
        let num = self.span.line.to_string();
        let pad = " ".repeat(num.len());
        let caret_pad = " ".repeat(self.span.col.saturating_sub(1));
        let carets = "^".repeat(self.span.len);
        let mut out = format!(
            "error[{kind}]: {msg}\n{pad}--> {file}:{line}:{col}\n{pad} |\n{num} | {line_text}\n{pad} | {caret_pad}{carets}\n",
            msg = self.message,
            line = self.span.line,
            col = self.span.col,
        );
        for note in &self.notes {
            out.push_str(&format!("{pad} = note: {note}\n"));
        }
        out
    }
}

impl fmt::Display for FlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match crate::modules::locate(self.span) {
            Some((file, _, real)) => {
                write!(f, "{} at {file}:{}:{}", self.message, real.line, real.col)
            }
            None => write!(
                f,
                "{} at {}:{}",
                self.message, self.span.line, self.span.col
            ),
        }
    }
}
