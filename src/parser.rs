//! Recursive-descent parser with Pratt-style operator precedence.
//!
//! Precedence, loosest to tightest:
//! ```text
//! or  <  and  <  not  <  == != < <= > >=  <  ..  <  + -  <  * / %  <  unary -  <  call() index[]
//! ```
//! Statements end at a newline or `;`. A binary operator at the end of a
//! line continues the expression onto the next line.

use std::sync::Arc;

use crate::ast::*;
use crate::error::{FlockError, Span};
use crate::lexer::{Keyword, Token, TokenKind};

pub fn parse(tokens: Vec<Token>) -> Result<Program, FlockError> {
    let mut p = Parser {
        tokens,
        pos: 0,
        no_struct: false,
    };
    p.program()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// True while parsing an `if`/`while`/`for` header, where `name {`
    /// starts the body, not a struct literal.
    no_struct: bool,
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
                    target: Res::Unresolved,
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
                StmtKind::Fn(Arc::new(def))
            }
            TokenKind::Kw(Keyword::Struct) => {
                if !top_level {
                    return Err(FlockError::syntax(
                        "structs can only be declared at the top level",
                        start,
                    ));
                }
                self.advance();
                StmtKind::Struct(self.struct_def(start)?)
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
                let cond = self.header_expr()?;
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
                let iter = self.header_expr()?;
                let body = self.block()?;
                StmtKind::For {
                    var,
                    iter,
                    body,
                    slot: 0,
                }
            }
            _ => {
                let e = self.expr(0)?;
                if self.at(&TokenKind::Eq) {
                    let eq = self.advance();
                    if !is_assignable(&e) {
                        return Err(FlockError::syntax(
                            "can only assign to a variable, an element like `xs[i]` or a field like `p.x`",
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
            frame_size: 0,
            captures: Vec::new(),
            global: 0,
            lambda_id: 0,
        })
    }

    /// `Name { field: type, ... }` after `struct`.
    fn struct_def(&mut self, span: Span) -> Result<StructDef, FlockError> {
        let (name, _) = self.expect_ident("a struct name")?;
        self.expect(TokenKind::LBrace, "`{`")?;
        let mut fields: Vec<FieldDef> = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            let (fname, fspan) = self.expect_ident("a field name")?;
            if fields.iter().any(|f| f.name == fname) {
                return Err(FlockError::syntax(
                    format!("field `{fname}` appears twice"),
                    fspan,
                ));
            }
            self.expect(TokenKind::Colon, "`:` and a type (e.g. `x: float`)")?;
            let ty = self.type_ann()?;
            fields.push(FieldDef {
                name: fname,
                ty,
                span: fspan,
            });
            if self.at(&TokenKind::Comma) {
                self.advance();
            } else if !self.at(&TokenKind::Newline) && !self.at(&TokenKind::RBrace) {
                return Err(self.error_here("`,`, a new line or `}`"));
            }
            self.skip_newlines();
        }
        self.advance(); // `}`
        Ok(StructDef { name, fields, span })
    }

    /// The condition of `if`/`while` or the iterable of `for`: no struct
    /// literals at the top level, so `if x {` opens the body.
    fn header_expr(&mut self) -> Result<Expr, FlockError> {
        let saved = self.no_struct;
        self.no_struct = true;
        let r = self.expr(0);
        self.no_struct = saved;
        r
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

    /// `int`, `[float]`, `[[int]]`, `fn(int, int) -> bool`, `Point`.
    fn type_ann(&mut self) -> Result<TypeExpr, FlockError> {
        let span = self.peek().span;
        let kind = match self.peek_kind() {
            TokenKind::LBracket => {
                self.advance();
                let inner = self.type_ann()?;
                self.expect(TokenKind::RBracket, "`]`")?;
                TypeExprKind::Array(Box::new(inner))
            }
            TokenKind::Kw(Keyword::Fn) => {
                self.advance();
                self.expect(TokenKind::LParen, "`(`")?;
                let mut params = Vec::new();
                while !self.at(&TokenKind::RParen) {
                    params.push(self.type_ann()?);
                    if self.at(&TokenKind::Comma) {
                        self.advance();
                    } else if !self.at(&TokenKind::RParen) {
                        return Err(self.error_here("`,` or `)`"));
                    }
                }
                self.advance();
                let ret = if self.at(&TokenKind::Arrow) {
                    self.advance();
                    Some(Box::new(self.type_ann()?))
                } else {
                    None
                };
                TypeExprKind::Fn(params, ret)
            }
            _ => {
                let (name, _) = self.expect_ident("a type")?;
                if self.at(&TokenKind::LBracket) {
                    self.advance();
                    let mut args = vec![self.type_ann()?];
                    while self.at(&TokenKind::Comma) {
                        self.advance();
                        args.push(self.type_ann()?);
                    }
                    self.expect(TokenKind::RBracket, "`]`")?;
                    TypeExprKind::Generic(name, args)
                } else {
                    TypeExprKind::Named(name)
                }
            }
        };
        Ok(TypeExpr { kind, span })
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
            TokenKind::Kw(Keyword::Await) => {
                self.advance();
                let operand = self.expr(P_NEG)?;
                // `await f else fallback`: the fallback binds as tightly as
                // the future (use parentheses for a bigger expression).
                let fallback = if self.at_kw(Keyword::Else) {
                    self.advance();
                    Some(Box::new(self.expr(P_NEG)?))
                } else {
                    None
                };
                Ok(Expr {
                    kind: ExprKind::Await {
                        future: Box::new(operand),
                        fallback,
                    },
                    span,
                })
            }
            TokenKind::Kw(Keyword::Pod) => self.pod_expr(),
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

    /// `pod[thread] f(x)`: a placement, then exactly one call.
    fn pod_expr(&mut self) -> Result<Expr, FlockError> {
        let pod_tok = self.advance();
        if !self.at(&TokenKind::LBracket) {
            return Err(self.error_here("`[` and a placement, e.g. `pod[thread] f(x)`"));
        }
        self.advance();
        let (kind_name, kind_span) = match self.peek_kind().clone() {
            TokenKind::Ident(n) => {
                let t = self.advance();
                (n, t.span)
            }
            _ => return Err(self.error_here("a placement: `thread`, `isolated` or `gpu`")),
        };
        let kind = match kind_name.as_str() {
            "thread" => PodKind::Thread,
            "isolated" => PodKind::Isolated,
            "gpu" => PodKind::Gpu,
            other => {
                let hint = if other == "cpu" || other == "process" {
                    " (a separate process is `pod[isolated]`)"
                } else {
                    ""
                };
                return Err(FlockError::syntax(
                    format!("unknown placement `{other}`: use `thread`, `isolated` or `gpu`{hint}"),
                    kind_span,
                ));
            }
        };
        self.expect(TokenKind::RBracket, "`]`")?;
        let call = self.expr(P_NEG)?;
        match call.kind {
            ExprKind::Call { callee, args } => Ok(Expr {
                kind: ExprKind::Pod { kind, callee, args },
                span: pod_tok.span,
            }),
            _ => Err(FlockError::syntax(
                "a pod runs a function call: write `pod[thread] f(x)`",
                call.span,
            )),
        }
    }

    /// Calls `f(x)` and indexing `xs[i]`, which can repeat: `grid[i][j]`, `make()(1)`.
    fn postfix(&mut self, mut e: Expr) -> Result<Expr, FlockError> {
        loop {
            match self.peek_kind() {
                TokenKind::LParen => {
                    let open = self.advance();
                    let args = self.list(TokenKind::RParen, "`)`")?;
                    let span = if let ExprKind::Var { .. } = e.kind {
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
                TokenKind::Dot => {
                    let dot = self.advance();
                    let (name, _) = self.expect_ident("a field name after `.`")?;
                    e = Expr {
                        kind: ExprKind::Field {
                            target: Box::new(e),
                            name,
                            index: 0,
                        },
                        span: dot.span,
                    };
                }
                TokenKind::LBracket => {
                    let open = self.advance();
                    self.skip_newlines();
                    let saved = self.no_struct;
                    self.no_struct = false;
                    let index = self.expr(0);
                    self.no_struct = saved;
                    let index = index?;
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
                ExprKind::Str(crate::value::FStr::new(s))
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
                if !self.no_struct && self.is_struct_lit_ahead() {
                    return self.struct_lit(name, span);
                }
                ExprKind::Var {
                    name,
                    res: Res::Unresolved,
                }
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
                let saved = self.no_struct;
                self.no_struct = false;
                let inner = self.expr(0);
                self.no_struct = saved;
                let inner = inner?;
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
        let saved = self.no_struct;
        self.no_struct = false;
        let r = self.list_inner(close, what);
        self.no_struct = saved;
        r
    }

    fn list_inner(&mut self, close: TokenKind, what: &str) -> Result<Vec<Expr>, FlockError> {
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

    /// After a name: is this `Name { field: ...` or `Name {}`?
    fn is_struct_lit_ahead(&self) -> bool {
        if self.peek_kind() != &TokenKind::LBrace {
            return false;
        }
        let mut i = 1;
        while self.peek_at(i) == &TokenKind::Newline {
            i += 1;
        }
        match self.peek_at(i) {
            TokenKind::RBrace => true,
            TokenKind::Ident(_) => self.peek_at(i + 1) == &TokenKind::Colon,
            _ => false,
        }
    }

    /// `{ field: expr, ... }` after a struct name.
    fn struct_lit(&mut self, name: String, span: Span) -> Result<Expr, FlockError> {
        self.expect(TokenKind::LBrace, "`{`")?;
        let saved = self.no_struct;
        self.no_struct = false;
        let mut fields: Vec<(String, Expr, Span)> = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            let (fname, fspan) = self.expect_ident("a field name")?;
            if fields.iter().any(|(n, _, _)| *n == fname) {
                self.no_struct = saved;
                return Err(FlockError::syntax(
                    format!("field `{fname}` is given twice"),
                    fspan,
                ));
            }
            self.expect(TokenKind::Colon, "`:`")?;
            self.skip_newlines();
            let value = self.expr(0)?;
            fields.push((fname, value, fspan));
            self.skip_newlines();
            if self.at(&TokenKind::Comma) {
                self.advance();
                self.skip_newlines();
            } else if !self.at(&TokenKind::RBrace) {
                self.no_struct = saved;
                return Err(self.error_here("`,` or `}`"));
            }
        }
        self.advance();
        self.no_struct = saved;
        Ok(Expr {
            kind: ExprKind::StructLit {
                name,
                fields,
                positions: Vec::new(),
                layout: None,
            },
            span,
        })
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
            frame_size: 0,
            captures: Vec::new(),
            global: 0,
            lambda_id: 0,
        };
        Ok(Expr {
            kind: ExprKind::Lambda(Arc::new(def)),
            span: open.span,
        })
    }

    /// `if cond { ... } else if cond { ... } else { ... }`
    fn if_expr(&mut self) -> Result<Expr, FlockError> {
        let if_tok = self.advance();
        let cond = self.header_expr()?;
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
        ExprKind::Var { .. } => true,
        ExprKind::Index { target, .. } | ExprKind::Field { target, .. } => is_assignable(target),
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
            ExprKind::Var { name, .. } => name.clone(),
            ExprKind::Field { target, name, .. } => format!("(. {} {name})", sexpr(target)),
            ExprKind::StructLit { name, fields, .. } => format!("({name} {})", fields.len()),
            ExprKind::ToFloat(x) => format!("(float {})", sexpr(x)),
            ExprKind::ToF32(x) => format!("(f32 {})", sexpr(x)),
            ExprKind::PodWait(x) => format!("(wait {})", sexpr(x)),
            ExprKind::TypeOf { arg, .. } => format!("(type_of {})", sexpr(arg)),
            ExprKind::Pod { kind, callee, args } => {
                format!("(pod[{}] {} {})", kind.name(), sexpr(callee), args.len())
            }
            ExprKind::Await { future, fallback } => match fallback {
                Some(f) => format!("(await {} else {})", sexpr(future), sexpr(f)),
                None => format!("(await {})", sexpr(future)),
            },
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
        assert_eq!(e("p.x + ps[0].y"), "(+ (. p x) (. ([] ps 0) y))");
        assert_eq!(e("Point { x: 1, y: 2 }"), "(Point 2)");
        assert_eq!(e("await pod[thread] f(1, 2)"), "(await (pod[thread] f 2))");
        assert_eq!(e("await a + await b"), "(+ (await a) (await b))");
        assert_eq!(e("await f else -1"), "(await f else (neg 1))");
        assert_eq!(e("await f else 0 + 1"), "(+ (await f else 0) 1)");
        assert_eq!(e("pod[isolated] f(1)"), "(pod[isolated] f 1)");
        assert!(parse(lex("pod[thread] x").unwrap()).is_err());
        assert!(parse(lex("pod[cpu] f()").unwrap()).is_err());
    }

    #[test]
    fn struct_literal_vs_block() {
        // In an `if` header, `x {` starts the body.
        assert!(matches!(
            first("if done { show(1) }").kind,
            StmtKind::Expr(_)
        ));
        assert!(matches!(
            first("struct P {\n x: float,\n y: float\n}").kind,
            StmtKind::Struct(_)
        ));
        assert!(matches!(first("p.x = 2").kind, StmtKind::Assign { .. }));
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
