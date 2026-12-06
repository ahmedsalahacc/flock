//! Recursive-descent parser with Pratt-style operator precedence.
//!
//! Precedence, loosest to tightest:
//! ```text
//! or  <  and  <  not  <  == != < <= > >=  <  ..  <  + -  <  * / %  <  unary -  <  call() index[]
//! ```
//! Statements end at a newline or `;`. A binary operator at the end of a
//! line continues the expression onto the next line.

use std::rc::Rc;

use crate::ast::*;
use crate::error::{FlockError, Span};
use crate::lexer::{Keyword, Token, TokenKind};

pub fn parse(tokens: Vec<Token>) -> Result<Program, FlockError> {
    let mut p = Parser { tokens, pos: 0 };
    p.program()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

// Binding powers.
const P_OR: u8 = 2;
const P_AND: u8 = 4;
const P_NOT: u8 = 5;
const P_CMP: u8 = 6;
const P_RANGE: u8 = 8;
const P_ADD: u8 = 10;
const P_MUL: u8 = 12;
const P_NEG: u8 = 14;

enum Infix {
    Bin(BinOp),
    Logic(LogicOp),
    Range,
}

fn infix(kind: &TokenKind) -> Option<(Infix, u8)> {
    use TokenKind as T;
    Some(match kind {
        T::Kw(Keyword::Or) => (Infix::Logic(LogicOp::Or), P_OR),
        T::Kw(Keyword::And) => (Infix::Logic(LogicOp::And), P_AND),
        T::EqEq => (Infix::Bin(BinOp::Eq), P_CMP),
        T::NotEq => (Infix::Bin(BinOp::NotEq), P_CMP),
        T::Lt => (Infix::Bin(BinOp::Lt), P_CMP),
        T::Le => (Infix::Bin(BinOp::Le), P_CMP),
        T::Gt => (Infix::Bin(BinOp::Gt), P_CMP),
        T::Ge => (Infix::Bin(BinOp::Ge), P_CMP),
        T::DotDot => (Infix::Range, P_RANGE),
        T::Plus => (Infix::Bin(BinOp::Add), P_ADD),
        T::Minus => (Infix::Bin(BinOp::Sub), P_ADD),
        T::Star => (Infix::Bin(BinOp::Mul), P_MUL),
        T::Slash => (Infix::Bin(BinOp::Div), P_MUL),
        T::Percent => (Infix::Bin(BinOp::Rem), P_MUL),
        _ => return None,
    })
}

impl Parser {
    // ---------- token helpers ----------

    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.tokens[self.pos].kind
    }

    fn peek_at(&self, offset: usize) -> &TokenKind {
        let i = (self.pos + offset).min(self.tokens.len() - 1);
        &self.tokens[i].kind
    }

    fn advance(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn at(&self, kind: &TokenKind) -> bool {
        self.peek_kind() == kind
    }

    fn at_kw(&self, kw: Keyword) -> bool {
        self.peek_kind() == &TokenKind::Kw(kw)
    }

    fn skip_newlines(&mut self) {
        while self.at(&TokenKind::Newline) {
            self.advance();
        }
    }

    fn error_here(&self, expected: &str) -> FlockError {
        let t = self.peek();
        FlockError::syntax(
            format!("expected {expected}, found {}", t.kind.describe()),
            t.span,
        )
    }

    fn expect(&mut self, kind: TokenKind, what: &str) -> Result<Token, FlockError> {
        if self.at(&kind) {
            Ok(self.advance())
        } else {
            Err(self.error_here(what))
        }
    }

    fn expect_ident(&mut self, what: &str) -> Result<(String, Span), FlockError> {
        match self.peek_kind().clone() {
            TokenKind::Ident(name) => {
                let t = self.advance();
                Ok((name, t.span))
            }
            TokenKind::Kw(k) => Err(FlockError::syntax(
                format!("`{}` is a keyword and can't be used as a name", k.as_str()),
                self.peek().span,
            )),
            _ => Err(self.error_here(what)),
        }
    }

    // ---------- statements ----------

    fn program(&mut self) -> Result<Program, FlockError> {
        let mut stmts = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::Eof) {
            stmts.push(self.stmt(true)?);
            self.end_of_stmt(&TokenKind::Eof)?;
        }
        Ok(Program { stmts })
    }

    /// After a statement: a newline/`;`, or the closing token of the block.
    fn end_of_stmt(&mut self, closer: &TokenKind) -> Result<(), FlockError> {
        if self.at(&TokenKind::Newline) {
            self.skip_newlines();
            Ok(())
        } else if self.at(closer) || self.at(&TokenKind::Eof) {
            Ok(())
        } else {
            Err(self.error_here("end of line"))
        }
    }

    fn block(&mut self) -> Result<Block, FlockError> {
        let open = self.expect(TokenKind::LBrace, "`{`")?;
        let mut stmts = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            if self.at(&TokenKind::Eof) {
                return Err(FlockError::syntax(
                    "this `{` is never closed (missing `}`)",
                    open.span,
                ));
            }
            stmts.push(self.stmt(false)?);
            self.end_of_stmt(&TokenKind::RBrace)?;
        }
        self.advance(); // `}`
        Ok(Block {
            stmts,
            span: open.span,
        })
    }

    fn stmt(&mut self, top_level: bool) -> Result<Stmt, FlockError> {
        let start = self.peek().span;
        let kind = match self.peek_kind() {
            TokenKind::Kw(Keyword::Let) | TokenKind::Kw(Keyword::Var) => {
                let mutable = self.at_kw(Keyword::Var);
                self.advance();
                let (name, _) = self.expect_ident("a variable name")?;
                let ty = if self.at(&TokenKind::Colon) {
                    self.advance();
                    Some(self.type_ann()?)
                } else {
                    None
                };
                self.expect(TokenKind::Eq, "`=`")?;
                self.skip_newlines();
                let value = self.expr(0)?;
                StmtKind::Let {
                    name,
                    mutable,
                    ty,
                    value,
                }
            }
            TokenKind::Kw(Keyword::Fn) => {
                if !top_level {
                    return Err(FlockError::syntax(
                        "functions can only be declared at the top level (use a lambda `(x) => ...` inside a function)",
                        start,
                    ));
                }
                self.advance();
                let (name, _) = self.expect_ident("a function name")?;
                let def = self.fn_rest(Some(name), start)?;
                StmtKind::Fn(Rc::new(def))
            }
            TokenKind::Kw(Keyword::Return) => {
                self.advance();
                let value = if matches!(
                    self.peek_kind(),
                    TokenKind::Newline | TokenKind::RBrace | TokenKind::Eof
                ) {
                    None
                } else {
                    Some(self.expr(0)?)
                };
                StmtKind::Return(value)
            }
            TokenKind::Kw(Keyword::Break) => {
                self.advance();
                StmtKind::Break
            }
            TokenKind::Kw(Keyword::Continue) => {
                self.advance();
                StmtKind::Continue
            }
            TokenKind::Kw(Keyword::While) => {
                self.advance();
                let cond = self.expr(0)?;
                let body = self.block()?;
                StmtKind::While { cond, body }
            }
            TokenKind::Kw(Keyword::For) => {
                self.advance();
                let (var, _) = self.expect_ident("a loop variable name")?;
                if !self.at_kw(Keyword::In) {
                    return Err(self.error_here("`in`"));
                }
                self.advance();
                let iter = self.expr(0)?;
                let body = self.block()?;
                StmtKind::For { var, iter, body }
            }
            _ => {
                let e = self.expr(0)?;
                if self.at(&TokenKind::Eq) {
                    let eq = self.advance();
                    if !is_assignable(&e) {
                        return Err(FlockError::syntax(
                            "can only assign to a variable or an element like `xs[i]`",
                            eq.span,
                        ));
                    }
                    self.skip_newlines();
                    let value = self.expr(0)?;
                    StmtKind::Assign { target: e, value }
                } else {
                    StmtKind::Expr(e)
                }
            }
        };
        Ok(Stmt { kind, span: start })
    }

    /// Parameters, optional `-> type`, and body, after `fn name`.
    fn fn_rest(&mut self, name: Option<String>, span: Span) -> Result<FnDef, FlockError> {
        self.expect(TokenKind::LParen, "`(`")?;
        let params = self.params()?;
        let ret = if self.at(&TokenKind::Arrow) {
            self.advance();
            Some(self.type_ann()?)
        } else {
            None
        };
        let body = self.block()?;
        Ok(FnDef {
            name,
            params,
            ret,
            body,
            span,
        })
    }

    /// Parameter list after `(`, through `)`.
    fn params(&mut self) -> Result<Vec<Param>, FlockError> {
        let mut params: Vec<Param> = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RParen) {
            let (name, span) = self.expect_ident("a parameter name")?;
            if params.iter().any(|p| p.name == name) {
                return Err(FlockError::syntax(
                    format!("parameter `{name}` appears twice"),
                    span,
                ));
            }
            let ty = if self.at(&TokenKind::Colon) {
                self.advance();
                Some(self.type_ann()?)
            } else {
                None
            };
            params.push(Param { name, ty, span });
            self.skip_newlines();
            if self.at(&TokenKind::Comma) {
                self.advance();
                self.skip_newlines();
            } else if !self.at(&TokenKind::RParen) {
                return Err(self.error_here("`,` or `)`"));
            }
        }
        self.advance(); // `)`
        Ok(params)
    }

    /// `int`, `float`, `[int]`, `[[float]]`, `Future[int]`.
    fn type_ann(&mut self) -> Result<TypeAnn, FlockError> {
        let span = self.peek().span;
        let text = self.type_text()?;
        Ok(TypeAnn { text, span })
    }

    fn type_text(&mut self) -> Result<String, FlockError> {
        if self.at(&TokenKind::LBracket) {
            self.advance();
            let inner = self.type_text()?;
            self.expect(TokenKind::RBracket, "`]`")?;
            return Ok(format!("[{inner}]"));
        }
        let (name, _) = self.expect_ident("a type")?;
        if self.at(&TokenKind::LBracket) {
            self.advance();
            let inner = self.type_text()?;
            self.expect(TokenKind::RBracket, "`]`")?;
            return Ok(format!("{name}[{inner}]"));
        }
        Ok(name)
    }

    // ---------- expressions ----------

    /// Pratt loop: parse a prefix expression, then fold in infix operators
    /// whose binding power is above `min_power`.
    fn expr(&mut self, min_power: u8) -> Result<Expr, FlockError> {
        let mut lhs = self.prefix()?;
        while let Some((op, power)) = infix(self.peek_kind()) {
            if power <= min_power {
                break;
            }
            let op_tok = self.advance();
            self.skip_newlines(); // operator at line end continues
                                  // Comparisons and ranges don't chain: `a < b < c` is an error.
            let rhs_power = if power == P_CMP || power == P_RANGE {
                power + 1
            } else {
                power
            };
            let rhs = self.expr(rhs_power)?;
            if (power == P_CMP || power == P_RANGE)
                && infix(self.peek_kind()).is_some_and(|(_, p)| p == power)
            {
                return Err(FlockError::syntax(
                    "comparisons can't be chained; use `and` (e.g. `a < b and b < c`)",
                    self.peek().span,
                ));
            }
            let kind = match op {
                Infix::Bin(b) => ExprKind::Binary(b, Box::new(lhs), Box::new(rhs)),
                Infix::Logic(l) => ExprKind::Logical(l, Box::new(lhs), Box::new(rhs)),
                Infix::Range => ExprKind::Range(Box::new(lhs), Box::new(rhs)),
            };
            lhs = Expr {
                kind,
                span: op_tok.span,
            };
        }
        Ok(lhs)
    }

    fn prefix(&mut self) -> Result<Expr, FlockError> {
        let span = self.peek().span;
        match self.peek_kind().clone() {
            TokenKind::Minus => {
                self.advance();
                let operand = self.expr(P_NEG)?;
                Ok(Expr {
                    kind: ExprKind::Unary(UnOp::Neg, Box::new(operand)),
                    span,
                })
            }
            TokenKind::Kw(Keyword::Not) => {
                self.advance();
                let operand = self.expr(P_NOT)?;
                Ok(Expr {
                    kind: ExprKind::Unary(UnOp::Not, Box::new(operand)),
                    span,
                })
            }
            _ => {
                let e = self.primary()?;
                self.postfix(e)
            }
        }
    }

    /// Calls `f(x)` and indexing `xs[i]`, which can repeat: `grid[i][j]`, `make()(1)`.
    fn postfix(&mut self, mut e: Expr) -> Result<Expr, FlockError> {
        loop {
            match self.peek_kind() {
                TokenKind::LParen => {
                    let open = self.advance();
                    let args = self.list(TokenKind::RParen, "`)`")?;
                    let span = if let ExprKind::Var(_) = e.kind {
                        e.span
                    } else {
                        open.span
                    };
                    e = Expr {
                        kind: ExprKind::Call {
                            callee: Box::new(e),
                            args,
                        },
                        span,
                    };
                }
                TokenKind::LBracket => {
                    let open = self.advance();
                    self.skip_newlines();
                    let index = self.expr(0)?;
                    self.skip_newlines();
                    self.expect(TokenKind::RBracket, "`]`")?;
                    e = Expr {
                        kind: ExprKind::Index {
                            target: Box::new(e),
                            index: Box::new(index),
                        },
                        span: open.span,
                    };
                }
                _ => return Ok(e),
            }
        }
    }

    fn primary(&mut self) -> Result<Expr, FlockError> {
        let tok = self.peek().clone();
        let span = tok.span;
        let kind = match tok.kind {
            TokenKind::Int(n) => {
                self.advance();
                ExprKind::Int(n)
            }
            TokenKind::Float(x) => {
                self.advance();
                ExprKind::Float(x)
            }
            TokenKind::Str(s) => {
                self.advance();
                ExprKind::Str(s)
            }
            TokenKind::Kw(Keyword::True) => {
                self.advance();
                ExprKind::Bool(true)
            }
            TokenKind::Kw(Keyword::False) => {
                self.advance();
                ExprKind::Bool(false)
            }
            TokenKind::Ident(name) => {
                self.advance();
                ExprKind::Var(name)
            }
            TokenKind::LBracket => {
                self.advance();
                ExprKind::Array(self.list(TokenKind::RBracket, "`]`")?)
            }
            TokenKind::LParen => {
                if self.is_lambda_ahead() {
                    return self.lambda();
                }
                self.advance();
                self.skip_newlines();
                let inner = self.expr(0)?;
                self.skip_newlines();
                self.expect(TokenKind::RParen, "`)`")?;
                return Ok(inner);
            }
            TokenKind::Kw(Keyword::If) => return self.if_expr(),
            TokenKind::LBrace => {
                let block = self.block()?;
                ExprKind::Block(block)
            }
            TokenKind::Kw(Keyword::Fn) => return Err(FlockError::syntax(
                "functions can only be declared at the top level (use a lambda `(x) => ...` here)",
                span,
            )),
            other => {
                return Err(FlockError::syntax(
                    format!("expected an expression, found {}", other.describe()),
                    span,
                ))
            }
        };
        Ok(Expr { kind, span })
    }

    /// Comma-separated expressions up to `close` (newlines allowed, trailing comma allowed).
    fn list(&mut self, close: TokenKind, what: &str) -> Result<Vec<Expr>, FlockError> {
        let mut items = Vec::new();
        self.skip_newlines();
        while !self.at(&close) {
            items.push(self.expr(0)?);
            self.skip_newlines();
            if self.at(&TokenKind::Comma) {
                self.advance();
                self.skip_newlines();
            } else if !self.at(&close) {
                return Err(self.error_here(&format!("`,` or {what}")));
            }
        }
        self.advance();
        Ok(items)
    }

    /// At `(`: is this `( ... ) =>`?
    fn is_lambda_ahead(&self) -> bool {
        let mut depth = 0usize;
        let mut i = 0;
        loop {
            match self.peek_at(i) {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return self.peek_at(i + 1) == &TokenKind::FatArrow;
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
    }

    /// `(a, b) => a + b` or `(x) => { ... }`
    fn lambda(&mut self) -> Result<Expr, FlockError> {
        let open = self.expect(TokenKind::LParen, "`(`")?;
        let params = self.params()?;
        self.expect(TokenKind::FatArrow, "`=>`")?;
        self.skip_newlines();
        let body = if self.at(&TokenKind::LBrace) {
            self.block()?
        } else {
            let e = self.expr(0)?;
            let span = e.span;
            Block {
                stmts: vec![Stmt {
                    kind: StmtKind::Expr(e),
                    span,
                }],
                span,
            }
        };
        let def = FnDef {
            name: None,
            params,
            ret: None,
            body,
            span: open.span,
        };
        Ok(Expr {
            kind: ExprKind::Lambda(Rc::new(def)),
            span: open.span,
        })
    }

    /// `if cond { ... } else if cond { ... } else { ... }`
    fn if_expr(&mut self) -> Result<Expr, FlockError> {
        let if_tok = self.advance();
        let cond = self.expr(0)?;
        let then = self.block()?;
        // `else` may sit on the next line after `}`.
        let save = self.pos;
        self.skip_newlines();
        let otherwise = if self.at_kw(Keyword::Else) {
            self.advance();
            if self.at_kw(Keyword::If) {
                Some(Box::new(self.if_expr()?))
            } else {
                let b = self.block()?;
                let span = b.span;
                Some(Box::new(Expr {
                    kind: ExprKind::Block(b),
                    span,
                }))
            }
        } else {
            self.pos = save;
            None
        };
        Ok(Expr {
            kind: ExprKind::If {
                cond: Box::new(cond),
                then,
                otherwise,
            },
            span: if_tok.span,
        })
    }
}

fn is_assignable(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Var(_) => true,
        ExprKind::Index { target, .. } => is_assignable(target),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;

    fn first(src: &str) -> Stmt {
        parse(lex(src).unwrap()).unwrap().stmts.remove(0)
    }

    fn sexpr(e: &Expr) -> String {
        match &e.kind {
            ExprKind::Int(n) => n.to_string(),
            ExprKind::Float(n) => format!("{n:?}"),
            ExprKind::Bool(b) => b.to_string(),
            ExprKind::Str(s) => format!("{s:?}"),
            ExprKind::Var(v) => v.clone(),
            ExprKind::Unary(UnOp::Neg, x) => format!("(neg {})", sexpr(x)),
            ExprKind::Unary(UnOp::Not, x) => format!("(not {})", sexpr(x)),
            ExprKind::Binary(op, a, b) => format!("({} {} {})", op.symbol(), sexpr(a), sexpr(b)),
            ExprKind::Logical(LogicOp::And, a, b) => format!("(and {} {})", sexpr(a), sexpr(b)),
            ExprKind::Logical(LogicOp::Or, a, b) => format!("(or {} {})", sexpr(a), sexpr(b)),
            ExprKind::Range(a, b) => format!("(.. {} {})", sexpr(a), sexpr(b)),
            ExprKind::Call { callee, args } => {
                let a: Vec<String> = args.iter().map(sexpr).collect();
                format!("(call {} {})", sexpr(callee), a.join(" "))
            }
            ExprKind::Index { target, index } => format!("([] {} {})", sexpr(target), sexpr(index)),
            ExprKind::Array(xs) => {
                let a: Vec<String> = xs.iter().map(sexpr).collect();
                format!("[{}]", a.join(" "))
            }
            ExprKind::Lambda(d) => format!("(lambda {})", d.params.len()),
            ExprKind::If { .. } => "(if)".into(),
            ExprKind::Block(_) => "(block)".into(),
        }
    }

    fn e(src: &str) -> String {
        match first(src).kind {
            StmtKind::Expr(e) => sexpr(&e),
            other => panic!("not an expression: {other:?}"),
        }
    }

    #[test]
    fn precedence() {
        assert_eq!(e("1 + 2 * 3"), "(+ 1 (* 2 3))");
        assert_eq!(e("(1 + 2) * 3"), "(* (+ 1 2) 3)");
        assert_eq!(e("10 - 4 - 3"), "(- (- 10 4) 3)");
        assert_eq!(e("-2 * 3"), "(* (neg 2) 3)");
        assert_eq!(
            e("a < b + 1 and not c or d"),
            "(or (and (< a (+ b 1)) (not c)) d)"
        );
        assert_eq!(e("0..n - 1"), "(.. 0 (- n 1))");
    }

    #[test]
    fn postfix_and_lambdas() {
        assert_eq!(e("show(1, 2 + 3)"), "(call show 1 (+ 2 3))");
        assert_eq!(e("grid[i][j]"), "([] ([] grid i) j)");
        assert_eq!(e("map(xs, (x) => x * 2)"), "(call map xs (lambda 1))");
        assert_eq!(e("(a, b) => a + b"), "(lambda 2)");
        assert_eq!(e("(1 + 2)"), "(+ 1 2)");
    }

    #[test]
    fn statements() {
        assert!(matches!(
            first("let x: int = 5").kind,
            StmtKind::Let { mutable: false, .. }
        ));
        assert!(matches!(
            first("var x = 5").kind,
            StmtKind::Let { mutable: true, .. }
        ));
        assert!(matches!(first("xs[0] = 5").kind, StmtKind::Assign { .. }));
        assert!(matches!(
            first("fn add(a: int, b: int) -> int { a + b }").kind,
            StmtKind::Fn(_)
        ));
        assert!(matches!(
            first("for i in 0..10 { show(i) }").kind,
            StmtKind::For { .. }
        ));
        assert!(matches!(
            first("if a {\n 1\n}\nelse {\n 2\n}").kind,
            StmtKind::Expr(_)
        ));
    }

    #[test]
    fn errors() {
        let bad = [
            "1 +",
            "(1 + 2",
            "1 2",
            "a < b < c",
            "1 = 2",
            "fn f() { fn g() {} }",
            "let let = 1",
            "{ 1",
        ];
        for src in bad {
            assert!(parse(lex(src).unwrap()).is_err(), "should fail: {src}");
        }
    }
}
