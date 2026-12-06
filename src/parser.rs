//! Recursive-descent parser with Pratt-style operator precedence.
//!
//! Grammar (Phase 0):
//! ```text
//! program  = { stmt (NEWLINE | ';') } EOF
//! stmt     = expr
//! expr     = term { ('+' | '-') term }
//! term     = unary { ('*' | '/' | '%') unary }
//! unary    = '-' unary | call
//! call     = IDENT '(' [ expr { ',' expr } ] ')' | primary
//! primary  = INT | FLOAT | '(' expr ')'
//! ```

use crate::ast::{BinOp, Expr, ExprKind, Program, Stmt, UnOp};
use crate::error::FlockError;
use crate::lexer::{Token, TokenKind};

pub fn parse(tokens: Vec<Token>) -> Result<Program, FlockError> {
    let mut p = Parser { tokens, pos: 0 };
    p.program()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

/// Binding power of infix operators: higher binds tighter.
fn infix(kind: &TokenKind) -> Option<(BinOp, u8)> {
    match kind {
        TokenKind::Plus => Some((BinOp::Add, 10)),
        TokenKind::Minus => Some((BinOp::Sub, 10)),
        TokenKind::Star => Some((BinOp::Mul, 20)),
        TokenKind::Slash => Some((BinOp::Div, 20)),
        TokenKind::Percent => Some((BinOp::Rem, 20)),
        _ => None,
    }
}

const PREFIX_POWER: u8 = 30;

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn advance(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn skip_newlines(&mut self) {
        while self.peek().kind == TokenKind::Newline {
            self.advance();
        }
    }

    fn expect(&mut self, kind: TokenKind, what: &str) -> Result<Token, FlockError> {
        if self.peek().kind == kind {
            Ok(self.advance())
        } else {
            let t = self.peek();
            Err(FlockError::syntax(
                format!("expected {what}, found {}", t.kind.describe()),
                t.span,
            ))
        }
    }

    fn program(&mut self) -> Result<Program, FlockError> {
        let mut stmts = Vec::new();
        self.skip_newlines();
        while self.peek().kind != TokenKind::Eof {
            stmts.push(Stmt::Expr(self.expr(0)?));
            match self.peek().kind {
                TokenKind::Newline => self.skip_newlines(),
                TokenKind::Eof => {}
                _ => {
                    let t = self.peek();
                    return Err(FlockError::syntax(
                        format!("expected end of line, found {}", t.kind.describe()),
                        t.span,
                    ));
                }
            }
        }
        Ok(Program { stmts })
    }

    /// Pratt loop: parse a prefix expression, then fold in infix operators
    /// whose binding power is above `min_power`.
    fn expr(&mut self, min_power: u8) -> Result<Expr, FlockError> {
        let mut lhs = self.prefix()?;
        while let Some((op, power)) = infix(&self.peek().kind) {
            if power <= min_power {
                break;
            }
            let op_tok = self.advance();
            // Allow an operator at the end of a line to continue onto the next.
            self.skip_newlines();
            let rhs = self.expr(power)?;
            lhs = Expr {
                kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)),
                span: op_tok.span,
            };
        }
        Ok(lhs)
    }

    fn prefix(&mut self) -> Result<Expr, FlockError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Int(n) => Ok(Expr {
                kind: ExprKind::Int(n),
                span: tok.span,
            }),
            TokenKind::Float(n) => Ok(Expr {
                kind: ExprKind::Float(n),
                span: tok.span,
            }),
            TokenKind::Minus => {
                let operand = self.expr(PREFIX_POWER)?;
                Ok(Expr {
                    kind: ExprKind::Unary(UnOp::Neg, Box::new(operand)),
                    span: tok.span,
                })
            }
            TokenKind::LParen => {
                self.skip_newlines();
                let inner = self.expr(0)?;
                self.skip_newlines();
                self.expect(TokenKind::RParen, "`)`")?;
                Ok(inner)
            }
            TokenKind::Ident(name) => {
                if self.peek().kind == TokenKind::LParen {
                    self.advance();
                    let args = self.args()?;
                    Ok(Expr {
                        kind: ExprKind::Call { name, args },
                        span: tok.span,
                    })
                } else {
                    Err(FlockError::syntax(
                        format!("unknown name `{name}` (variables arrive in Phase 1)"),
                        tok.span,
                    ))
                }
            }
            other => Err(FlockError::syntax(
                format!("expected an expression, found {}", other.describe()),
                tok.span,
            )),
        }
    }

    /// Arguments after `(`, up to and including `)`.
    fn args(&mut self) -> Result<Vec<Expr>, FlockError> {
        let mut args = Vec::new();
        self.skip_newlines();
        if self.peek().kind == TokenKind::RParen {
            self.advance();
            return Ok(args);
        }
        loop {
            self.skip_newlines();
            args.push(self.expr(0)?);
            self.skip_newlines();
            match self.peek().kind {
                TokenKind::Comma => {
                    self.advance();
                }
                TokenKind::RParen => {
                    self.advance();
                    return Ok(args);
                }
                _ => {
                    let t = self.peek();
                    return Err(FlockError::syntax(
                        format!("expected `,` or `)`, found {}", t.kind.describe()),
                        t.span,
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;

    fn show(src: &str) -> String {
        let prog = parse(lex(src).unwrap()).unwrap();
        let Stmt::Expr(e) = &prog.stmts[0];
        sexpr(e)
    }

    fn sexpr(e: &Expr) -> String {
        match &e.kind {
            ExprKind::Int(n) => n.to_string(),
            ExprKind::Float(n) => format!("{n:?}"),
            ExprKind::Unary(_, x) => format!("(neg {})", sexpr(x)),
            ExprKind::Binary(op, a, b) => format!("({} {} {})", op.symbol(), sexpr(a), sexpr(b)),
            ExprKind::Call { name, args } => {
                let a: Vec<String> = args.iter().map(sexpr).collect();
                format!("({name} {})", a.join(" "))
            }
        }
    }

    #[test]
    fn precedence() {
        assert_eq!(show("1 + 2 * 3"), "(+ 1 (* 2 3))");
        assert_eq!(show("(1 + 2) * 3"), "(* (+ 1 2) 3)");
        assert_eq!(show("10 - 4 - 3"), "(- (- 10 4) 3)");
        assert_eq!(show("-2 * 3"), "(* (neg 2) 3)");
    }

    #[test]
    fn calls() {
        assert_eq!(show("show(1, 2 + 3)"), "(show 1 (+ 2 3))");
        assert_eq!(show("show()"), "(show )");
    }

    #[test]
    fn errors() {
        assert!(parse(lex("1 +").unwrap()).is_err());
        assert!(parse(lex("(1 + 2").unwrap()).is_err());
        assert!(parse(lex("1 2").unwrap()).is_err());
    }
}
