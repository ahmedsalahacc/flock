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
use crate::lexer::{Keyword, StrPart, Token, TokenKind};

pub fn parse(tokens: Vec<Token>) -> Result<Program, FlockError> {
    let mut p = Parser {
        tokens,
        pos: 0,
        no_struct: false,
        no_lambda: false,
        pubs: Vec::new(),
        in_pattern: false,
    };
    p.program()
}

/// An import path, like Go's: `geometry` or `game/enemies`, from the
/// project root. Each part is a name (so it can be used in code).
fn check_import_path(path: &str, span: Span) -> Result<String, FlockError> {
    let bad = |why: &str, fix: String| {
        Err(FlockError::syntax(
            format!(
                "{why}: write `import \"{fix}\"` (paths start at the project root, without `.flk`)"
            ),
            span,
        ))
    };
    let trimmed = path.trim_start_matches("./");
    let no_ext = trimmed.strip_suffix(".flk").unwrap_or(trimmed);
    if path.starts_with("../")
        || path.contains("/../")
        || path.starts_with('/')
        || path.contains('\\')
    {
        return Err(FlockError::syntax(
            "an import path starts at the project root and can't go up or be absolute: move the module into the project, or put a `flock.mod` file in a folder above both",
            span,
        ));
    }
    if path.starts_with("./") || path.ends_with(".flk") {
        return bad("an import names a module, not a file", no_ext.to_string());
    }
    if path == "std" || path.starts_with("std/") {
        return Err(FlockError::syntax(
            format!("`{path}`: `std` is the standard library's name, so a project folder can't use it: write `import std.<module>`, or rename the folder"),
            span,
        ));
    }
    for part in path.split('/') {
        let ok = part
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && part.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !ok {
            return Err(FlockError::syntax(
                format!("`{path}`: each part of an import path must be a name (letters, digits and `_`), like `game/enemies`"),
                span,
            ));
        }
    }
    Ok(path.to_string())
}

/// Parses the code inside `{...}` in a string, which starts at `line`,
/// `col` of the file, as one expression.
fn interp_expr(source: &str, line: usize, col: usize) -> Result<Expr, FlockError> {
    let shift = |mut span: Span| {
        if span.line == 1 {
            span.col += col - 1;
        }
        span.line += line - 1;
        span
    };
    let mut tokens = crate::lexer::lex(source).map_err(|mut e| {
        e.span = shift(e.span);
        e
    })?;
    for t in &mut tokens {
        t.span = shift(t.span);
        // A string inside this code has `{...}` parts of its own, whose
        // positions are relative to this code too. (Each level of nesting
        // shifts its own parts when it's parsed, so this goes one level.)
        if let TokenKind::InterpStr(parts) = &mut t.kind {
            for part in parts {
                if let crate::lexer::StrPart::Code {
                    line: l, col: c, ..
                } = part
                {
                    let moved = shift(Span::new(*l, *c, 0));
                    (*l, *c) = (moved.line, moved.col);
                }
            }
        }
    }
    let mut p = Parser {
        tokens,
        pos: 0,
        no_struct: false,
        no_lambda: false,
        pubs: Vec::new(),
        in_pattern: false,
    };
    let e = p.expr(0).map_err(|mut e| {
        // The end of this code is the `}` that closes it.
        e.message = e
            .message
            .replace("found end of file", "found the closing `}`");
        e
    })?;
    if !p.at(&TokenKind::Eof) {
        return Err(p.error_here("`}` (the end of the value in the string)"));
    }
    Ok(e)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// True while parsing an `if`/`while`/`for` header, where `name {`
    /// starts the body, not a struct literal.
    no_struct: bool,
    /// True at the top level of a `match` guard, where `(...) =>` is the
    /// end of the guard and the arm's `=>`, not a lambda.
    no_lambda: bool,
    /// Top-level names marked `pub`.
    pubs: Vec<String>,
    /// Parsing a `match` pattern, where `|` means "or" already.
    in_pattern: bool,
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
        // `|` only separates `match` alternatives: `a | b` elsewhere is
        // most likely meant as "or".
        let hint = if t.kind == TokenKind::Pipe && !self.in_pattern {
            " (Flock uses `and` / `or`; `|` only separates alternatives in a `match` arm)"
        } else {
            ""
        };
        FlockError::syntax(
            format!("expected {expected}, found {}{hint}", t.kind.describe()),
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
        Ok(Program {
            stmts,
            pubs: std::mem::take(&mut self.pubs),
        })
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
        self.nested(|p| p.block_inner())
    }

    fn block_inner(&mut self) -> Result<Block, FlockError> {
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
            TokenKind::Kw(Keyword::Pub) => {
                if !top_level {
                    return Err(FlockError::syntax(
                        "`pub` only goes on top-level definitions (it makes them usable from other modules)",
                        start,
                    ));
                }
                self.advance();
                let stmt = self.stmt(true)?;
                let name = match &stmt.kind {
                    StmtKind::Fn(def) => def.name.clone(),
                    StmtKind::Struct(def) => Some(def.name.clone()),
                    StmtKind::Enum(def) => Some(def.name.clone()),
                    StmtKind::Let { name, .. } => Some(name.clone()),
                    _ => None,
                };
                let Some(name) = name else {
                    return Err(FlockError::syntax(
                        "`pub` goes before `fn`, `struct`, `enum`, `let` or `var`",
                        start,
                    ));
                };
                self.pubs.push(name);
                return Ok(stmt);
            }
            TokenKind::Kw(Keyword::Import) => {
                if !top_level {
                    return Err(FlockError::syntax(
                        "`import` only goes at the top level of a file",
                        start,
                    ));
                }
                self.advance();
                StmtKind::Import(self.import(start)?)
            }
            TokenKind::Kw(Keyword::Let) | TokenKind::Kw(Keyword::Var) => {
                let mutable = self.at_kw(Keyword::Var);
                self.advance();
                if self.at(&TokenKind::LParen) {
                    let pattern = self.let_pattern()?;
                    let ty = if self.at(&TokenKind::Colon) {
                        self.advance();
                        Some(self.type_ann()?)
                    } else {
                        None
                    };
                    self.expect(TokenKind::Eq, "`=`")?;
                    self.skip_newlines();
                    let value = self.expr(0)?;
                    return Ok(Stmt {
                        kind: StmtKind::LetTuple {
                            mutable,
                            ty,
                            pattern,
                            value,
                        },
                        span: start,
                    });
                }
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
                    write_back: None,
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
                let (type_params, bounds) = self.bounded_type_params()?;
                let mut def = self.fn_rest(Some(name), start)?;
                def.type_params = type_params;
                def.bounds = bounds;
                StmtKind::Fn(Arc::new(def))
            }
            // `extern fn name(params) -> ret`: implemented in Rust. (Only
            // with `fn` after it: otherwise `extern` is an ordinary name.)
            TokenKind::Ident(word)
                if word == "extern"
                    && top_level
                    && matches!(self.peek_at(1), TokenKind::Kw(Keyword::Fn)) =>
            {
                self.advance();
                self.advance();
                let (name, _) = self.expect_ident("a function name")?;
                let (type_params, bounds) = self.bounded_type_params()?;
                self.expect(TokenKind::LParen, "`(`")?;
                let params = self.params()?;
                let ret = if self.at(&TokenKind::Arrow) {
                    self.advance();
                    Some(self.type_ann()?)
                } else {
                    None
                };
                StmtKind::Fn(Arc::new(FnDef {
                    name: Some(name),
                    type_params,
                    bounds,
                    intrinsic: true,
                    native: None,
                    code: Default::default(),
                    params,
                    ret,
                    body: Block {
                        stmts: Vec::new(),
                        span: start,
                    },
                    span: start,
                    frame_size: 0,
                    captures: Vec::new(),
                    global: 0,
                    lambda_id: 0,
                    globals_used: Default::default(),
                }))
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
            TokenKind::Kw(Keyword::Enum) => {
                if !top_level {
                    return Err(FlockError::syntax(
                        "enums can only be declared at the top level",
                        start,
                    ));
                }
                self.advance();
                StmtKind::Enum(self.enum_def(start)?)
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
                // `for (k, v) in m { ... }` is `for $item in m { let (k, v)
                // = $item; ... }` (`$item` can't clash with a real name).
                let (var, pattern) = if self.at(&TokenKind::LParen) {
                    ("$item".to_string(), Some(self.let_pattern()?))
                } else {
                    (
                        self.expect_ident("a loop variable name or `(` to unpack")?
                            .0,
                        None,
                    )
                };
                if !self.at_kw(Keyword::In) {
                    return Err(self.error_here("`in`"));
                }
                self.advance();
                let iter = self.header_expr()?;
                let mut body = self.block()?;
                if let Some(pattern) = pattern {
                    let unpack = Stmt {
                        kind: StmtKind::LetTuple {
                            mutable: false,
                            ty: None,
                            pattern,
                            value: Expr {
                                kind: ExprKind::Var {
                                    name: var.clone(),
                                    res: Res::Unresolved,
                                },
                                span: start,
                            },
                        },
                        span: start,
                    };
                    body.stmts.insert(0, unpack);
                }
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
                    StmtKind::Assign {
                        target: e,
                        value,
                        grows: false,
                    }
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
            type_params: Vec::new(),
            bounds: Vec::new(),
            intrinsic: false,
            native: None,
            code: Default::default(),
            params,
            ret,
            body,
            span,
            frame_size: 0,
            captures: Vec::new(),
            global: 0,
            lambda_id: 0,
            globals_used: Default::default(),
        })
    }

    /// A function's `[T, U: num, V: ord]`: names, and each one's bound.
    fn bounded_type_params(&mut self) -> Result<(Vec<String>, Vec<Option<String>>), FlockError> {
        let mut params = Vec::new();
        let mut bounds = Vec::new();
        if !self.at(&TokenKind::LBracket) {
            return Ok((params, bounds));
        }
        self.advance();
        loop {
            let (p, pspan) = self.expect_ident("a type parameter name, e.g. `T`")?;
            if params.contains(&p) {
                return Err(FlockError::syntax(
                    format!("type parameter `{p}` appears twice"),
                    pspan,
                ));
            }
            params.push(p);
            bounds.push(if self.at(&TokenKind::Colon) {
                self.advance();
                let (b, bspan) = self.expect_ident("`num` or `ord`")?;
                if b != "num" && b != "ord" {
                    return Err(FlockError::syntax(
                        format!("unknown bound `{b}`: a type parameter can be `T: num` (a number) or `T: ord` (a number or string)"),
                        bspan,
                    ));
                }
                Some(b)
            } else {
                None
            });
            if self.at(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(TokenKind::RBracket, "`,` or `]`")?;
        Ok((params, bounds))
    }

    /// `[T, U]` after the name of a generic function, struct or enum.
    fn type_params(&mut self) -> Result<Vec<String>, FlockError> {
        let mut params: Vec<String> = Vec::new();
        if !self.at(&TokenKind::LBracket) {
            return Ok(params);
        }
        self.advance();
        loop {
            let (p, pspan) = self.expect_ident("a type parameter name, e.g. `T`")?;
            if params.contains(&p) {
                return Err(FlockError::syntax(
                    format!("type parameter `{p}` appears twice"),
                    pspan,
                ));
            }
            params.push(p);
            if self.at(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(TokenKind::RBracket, "`,` or `]`")?;
        Ok(params)
    }

    /// `{ name: type, ... }`: fields of a struct or of an enum variant.
    fn field_defs(&mut self) -> Result<Vec<FieldDef>, FlockError> {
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
        Ok(fields)
    }

    /// `Name[T] { Variant, Variant(type, ...), Variant { field: type } }` after `enum`.
    fn enum_def(&mut self, span: Span) -> Result<EnumDef, FlockError> {
        let (name, _) = self.expect_ident("an enum name")?;
        let params = self.type_params()?;
        self.expect(TokenKind::LBrace, "`{`")?;
        let mut variants: Vec<VariantDef> = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            let (vname, vspan) = self.expect_ident("a variant name, e.g. `Circle(float)`")?;
            if variants.iter().any(|v| v.name == vname) {
                return Err(FlockError::syntax(
                    format!("variant `{vname}` appears twice"),
                    vspan,
                ));
            }
            let fields = match self.peek_kind() {
                TokenKind::LParen => {
                    self.advance();
                    let mut types = Vec::new();
                    self.skip_newlines();
                    while !self.at(&TokenKind::RParen) {
                        types.push(self.type_ann()?);
                        self.skip_newlines();
                        if self.at(&TokenKind::Comma) {
                            self.advance();
                            self.skip_newlines();
                        } else if !self.at(&TokenKind::RParen) {
                            return Err(self.error_here("`,` or `)`"));
                        }
                    }
                    self.advance();
                    if types.is_empty() {
                        return Err(FlockError::syntax(
                            format!("`{vname}()` holds nothing: write just `{vname}`"),
                            vspan,
                        ));
                    }
                    VariantFields::Positional(types)
                }
                TokenKind::LBrace => VariantFields::Named(self.field_defs()?),
                _ => VariantFields::Unit,
            };
            variants.push(VariantDef {
                name: vname,
                fields,
                span: vspan,
            });
            if self.at(&TokenKind::Comma) {
                self.advance();
            } else if !self.at(&TokenKind::Newline) && !self.at(&TokenKind::RBrace) {
                return Err(self.error_here("`,`, a new line or `}`"));
            }
            self.skip_newlines();
        }
        self.advance(); // `}`
        if variants.is_empty() {
            return Err(FlockError::syntax(
                format!("enum `{name}` needs at least one variant"),
                span,
            ));
        }
        Ok(EnumDef {
            name,
            params,
            variants,
            span,
        })
    }

    /// `Name[T] { field: type, ... }` after `struct`.
    fn struct_def(&mut self, span: Span) -> Result<StructDef, FlockError> {
        let (name, _) = self.expect_ident("a struct name")?;
        let params = self.type_params()?;
        let fields = self.field_defs()?;
        Ok(StructDef {
            name,
            params,
            fields,
            span,
        })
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

    /// Runs `f` inside brackets, where struct literals and lambdas are
    /// allowed again whatever the surrounding header or guard forbids.
    fn nested<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, FlockError>,
    ) -> Result<T, FlockError> {
        let saved = (self.no_struct, self.no_lambda);
        self.no_struct = false;
        self.no_lambda = false;
        let r = f(self);
        (self.no_struct, self.no_lambda) = saved;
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
            TokenKind::LBrace => {
                // `{str: int}` is a map, `{int}` a set.
                self.advance();
                let key = self.type_ann()?;
                if self.at(&TokenKind::Colon) {
                    self.advance();
                    let value = self.type_ann()?;
                    self.expect(TokenKind::RBrace, "`}`")?;
                    TypeExprKind::Map(Box::new(key), Box::new(value))
                } else {
                    self.expect(
                        TokenKind::RBrace,
                        "`:` (for a map type) or `}` (for a set type)",
                    )?;
                    TypeExprKind::Set(Box::new(key))
                }
            }
            TokenKind::LParen => {
                // `()`, `(int, str)`, or `(int)` (just brackets).
                self.advance();
                let mut items = Vec::new();
                self.skip_newlines();
                while !self.at(&TokenKind::RParen) {
                    items.push(self.type_ann()?);
                    self.skip_newlines();
                    if self.at(&TokenKind::Comma) {
                        self.advance();
                        self.skip_newlines();
                    } else if !self.at(&TokenKind::RParen) {
                        return Err(self.error_here("`,` or `)`"));
                    }
                }
                self.advance();
                if items.len() == 1 {
                    return Ok(items.pop().expect("one"));
                }
                TypeExprKind::Tuple(items)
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
                let (mut name, _) = self.expect_ident("a type")?;
                // `geo.Point`: a type from an imported module.
                if self.at(&TokenKind::Dot) {
                    self.advance();
                    let (rest, _) = self.expect_ident("a type name after `.`")?;
                    name = format!("{name}.{rest}");
                }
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
                TokenKind::Question => {
                    let q = self.advance();
                    e = Expr {
                        kind: ExprKind::Try(Box::new(e)),
                        span: q.span,
                    };
                }
                TokenKind::Dot => {
                    let dot = self.advance();
                    // `t.0`: a tuple element.
                    if let TokenKind::Int(n) = *self.peek_kind() {
                        self.advance();
                        e = Expr {
                            kind: ExprKind::Field {
                                target: Box::new(e),
                                name: n.to_string(),
                                index: 0,
                            },
                            span: dot.span,
                        };
                        continue;
                    }
                    let (name, _) = self.expect_ident("a field name after `.`")?;
                    // `Shape.Rect { width: 1.0, ... }`: a qualified variant
                    // (or a module's struct); `geo.Shape.Rect { ... }`: a
                    // module's variant.
                    let qual = match &e.kind {
                        ExprKind::Var { name: q, .. } => Some(q.clone()),
                        ExprKind::Field {
                            target, name: q, ..
                        } => match &target.kind {
                            ExprKind::Var { name: m, .. } => Some(format!("{m}.{q}")),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(qual) = qual {
                        if !self.no_struct && self.is_struct_lit_ahead() {
                            let full = format!("{qual}.{name}");
                            let start = match &e.kind {
                                ExprKind::Field { target, .. } => target.span,
                                _ => e.span,
                            };
                            e = self.struct_lit(full, start)?;
                            continue;
                        }
                    }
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
                    let index = self.nested(|p| p.expr(0))?;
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
            TokenKind::InterpStr(parts) => {
                self.advance();
                let mut pieces = Vec::new();
                for part in parts {
                    pieces.push(match part {
                        StrPart::Text(t) => Expr {
                            kind: ExprKind::Str(crate::value::FStr::new(t.into())),
                            span,
                        },
                        StrPart::Code {
                            source,
                            line,
                            col,
                            format,
                        } => {
                            let e = interp_expr(&source, line, col)?;
                            match format {
                                // `{x:.2}` is the hidden built-in `#format(x, ".2")`.
                                Some(f) => Expr {
                                    span: e.span,
                                    kind: ExprKind::Call {
                                        callee: Box::new(Expr {
                                            kind: ExprKind::Var {
                                                name: "#format".into(),
                                                res: Res::Unresolved,
                                            },
                                            span: e.span,
                                        }),
                                        args: vec![
                                            e,
                                            Expr {
                                                kind: ExprKind::Str(crate::value::FStr::new(
                                                    f.into(),
                                                )),
                                                span,
                                            },
                                        ],
                                    },
                                },
                                None => e,
                            }
                        }
                    });
                }
                ExprKind::Interp(pieces)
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
                if !self.no_lambda && self.is_lambda_ahead() {
                    return self.lambda();
                }
                self.advance();
                self.skip_newlines();
                if self.at(&TokenKind::RParen) {
                    // `()`: the unit value. It means the same as an empty
                    // block, which the checker types as unit.
                    self.advance();
                    return Ok(Expr {
                        kind: ExprKind::Block(Block {
                            stmts: Vec::new(),
                            span,
                        }),
                        span,
                    });
                }
                let inner = self.nested(|p| p.expr(0))?;
                self.skip_newlines();
                if self.at(&TokenKind::Comma) {
                    // `(a, b, ...)`: a tuple.
                    self.advance();
                    let mut items = vec![inner];
                    items.extend(self.list(TokenKind::RParen, "`)`")?);
                    if items.len() < 2 {
                        return Err(FlockError::syntax(
                            "a tuple needs at least two values: `(a, b)`",
                            span,
                        ));
                    }
                    return Ok(Expr {
                        kind: ExprKind::Tuple(items),
                        span,
                    });
                }
                self.expect(TokenKind::RParen, "`)`")?;
                return Ok(inner);
            }
            TokenKind::Kw(Keyword::If) => return self.if_expr(),
            TokenKind::Kw(Keyword::Match) => return self.match_expr(),
            TokenKind::LBrace if self.is_map_ahead() => return self.map_literal(),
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
        self.nested(|p| p.list_inner(close, what))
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
        self.nested(|p| p.struct_fields(name, span))
    }

    fn struct_fields(&mut self, name: String, span: Span) -> Result<Expr, FlockError> {
        let mut fields: Vec<(String, Expr, Span)> = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            let (fname, fspan) = self.expect_ident("a field name")?;
            if fields.iter().any(|(n, _, _)| *n == fname) {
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
                return Err(self.error_here("`,` or `}`"));
            }
        }
        self.advance();
        Ok(Expr {
            kind: ExprKind::StructLit {
                name,
                fields,
                positions: Vec::new(),
                layout: None,
                variant: None,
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

    /// At `{`: is this a map literal (`{:}`, or `{key: value, ...}`) rather
    /// than a block? A block's first line has no `:` outside brackets (a
    /// struct literal's `:` is inside its own braces), and doesn't start
    /// with `let` / `var` (`let x: int = ...`).
    fn is_map_ahead(&self) -> bool {
        let mut i = 1;
        while self.peek_at(i) == &TokenKind::Newline {
            i += 1;
        }
        // A statement keyword starts a block (`{ let x: int = 1 }` has a
        // `:` too); a keyword that starts an expression can start a key.
        if matches!(self.peek_at(i), TokenKind::Kw(_))
            && !matches!(
                self.peek_at(i),
                TokenKind::Kw(
                    Keyword::If
                        | Keyword::Match
                        | Keyword::True
                        | Keyword::False
                        | Keyword::Not
                        | Keyword::Await
                        | Keyword::Pod
                )
            )
        {
            return false;
        }
        let mut depth = 0usize;
        loop {
            match self.peek_at(i) {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket => depth = depth.saturating_sub(1),
                TokenKind::RBrace if depth == 0 => return false,
                TokenKind::RBrace => depth -= 1,
                TokenKind::Colon if depth == 0 => return true,
                TokenKind::Newline | TokenKind::Comma if depth == 0 => return false,
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
    }

    /// `{"a": 1, "b": 2}` or `{:}`.
    fn map_literal(&mut self) -> Result<Expr, FlockError> {
        let open = self.expect(TokenKind::LBrace, "`{`")?;
        self.nested(|p| {
            let mut entries = Vec::new();
            p.skip_newlines();
            if p.at(&TokenKind::Colon) {
                p.advance();
                p.skip_newlines();
                p.expect(TokenKind::RBrace, "`}` (`{:}` is an empty map)")?;
                return Ok(Expr {
                    kind: ExprKind::MapLit(entries),
                    span: open.span,
                });
            }
            while !p.at(&TokenKind::RBrace) {
                let key = p.expr(0)?;
                p.skip_newlines();
                p.expect(TokenKind::Colon, "`:` between a key and its value")?;
                p.skip_newlines();
                let value = p.expr(0)?;
                entries.push((key, value));
                p.skip_newlines();
                if p.at(&TokenKind::Comma) {
                    p.advance();
                    p.skip_newlines();
                } else if !p.at(&TokenKind::RBrace) {
                    return Err(p.error_here("`,` or `}`"));
                }
            }
            p.advance();
            Ok(Expr {
                kind: ExprKind::MapLit(entries),
                span: open.span,
            })
        })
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
            type_params: Vec::new(),
            bounds: Vec::new(),
            intrinsic: false,
            native: None,
            code: Default::default(),
            params,
            ret: None,
            body,
            span: open.span,
            frame_size: 0,
            captures: Vec::new(),
            global: 0,
            lambda_id: 0,
            globals_used: Default::default(),
        };
        Ok(Expr {
            kind: ExprKind::Lambda(Arc::new(def)),
            span: open.span,
        })
    }

    /// `match value { pattern => result, pattern if guard => { ... }, _ => ... }`
    fn match_expr(&mut self) -> Result<Expr, FlockError> {
        let match_tok = self.advance();
        let value = self.header_expr()?;
        self.expect(TokenKind::LBrace, "`{` and the arms of the `match`")?;
        let arms = self.nested(|p| p.match_arms())?;
        if arms.is_empty() {
            return Err(FlockError::syntax(
                "`match` needs at least one arm, e.g. `_ => 0`",
                match_tok.span,
            ));
        }
        Ok(Expr {
            kind: ExprKind::Match {
                value: Box::new(value),
                arms,
            },
            span: match_tok.span,
        })
    }

    fn match_arms(&mut self) -> Result<Vec<Arm>, FlockError> {
        let mut arms = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            let span = self.peek().span;
            let pattern = self.pattern()?;
            let guard = if self.at_kw(Keyword::If) {
                self.advance();
                // `if (flag) =>` ends the guard: it's not a lambda.
                self.no_lambda = true;
                let g = self.expr(0);
                self.no_lambda = false;
                Some(g?)
            } else {
                None
            };
            if !self.at(&TokenKind::FatArrow) {
                return Err(self.error_here("`=>` and the arm's result"));
            }
            self.advance();
            self.skip_newlines();
            let body = if self.at(&TokenKind::LBrace) {
                let b = self.block()?;
                let span = b.span;
                Expr {
                    kind: ExprKind::Block(b),
                    span,
                }
            } else if let Some(stmt) = self.arm_jump()? {
                // `None => break`: a one-statement block, like `{ break }`.
                let span = stmt.span;
                Expr {
                    kind: ExprKind::Block(Block {
                        stmts: vec![stmt],
                        span,
                    }),
                    span,
                }
            } else {
                self.expr(0)?
            };
            arms.push(Arm {
                pattern,
                guard,
                body,
                span,
            });
            if self.at(&TokenKind::Comma) {
                self.advance();
            } else if !self.at(&TokenKind::Newline) && !self.at(&TokenKind::RBrace) {
                return Err(self.error_here("`,`, a new line or `}` after the arm"));
            }
            self.skip_newlines();
        }
        self.advance(); // `}`
        Ok(arms)
    }

    /// A `match` arm written as a bare `break`, `continue` or `return`
    /// (with or without a value), without braces.
    fn arm_jump(&mut self) -> Result<Option<Stmt>, FlockError> {
        let span = self.peek().span;
        let kind = match self.peek_kind() {
            TokenKind::Kw(Keyword::Break) => {
                self.advance();
                StmtKind::Break
            }
            TokenKind::Kw(Keyword::Continue) => {
                self.advance();
                StmtKind::Continue
            }
            TokenKind::Kw(Keyword::Return) => {
                self.advance();
                let value = if matches!(
                    self.peek_kind(),
                    TokenKind::Comma | TokenKind::Newline | TokenKind::RBrace | TokenKind::Eof
                ) {
                    None
                } else {
                    Some(self.expr(0)?)
                };
                StmtKind::Return(value)
            }
            _ => return Ok(None),
        };
        Ok(Some(Stmt { kind, span }))
    }

    /// After `import`: `std.math` or `"game/enemies"`, then `.{a, b}` and
    /// `as m`.
    fn import(&mut self, span: Span) -> Result<Import, FlockError> {
        let path = match self.peek_kind().clone() {
            TokenKind::Str(path) => {
                self.advance();
                ImportPath::Project(check_import_path(&path, span)?)
            }
            TokenKind::Ident(first) if first == "std" => {
                self.advance();
                self.expect(TokenKind::Dot, "`.` (like `std.math`)")?;
                let (name, _) = self.expect_ident("a standard library module, like `math`")?;
                ImportPath::Std(name)
            }
            _ => {
                return Err(self.error_here(
                    "a module: `std.<name>` from the standard library, or a path in the project like `\"geometry\"`",
                ))
            }
        };
        let mut names = Vec::new();
        if self.at(&TokenKind::Dot) {
            self.advance();
            self.expect(
                TokenKind::LBrace,
                "`{` and the names to use, like `.{pi, sqrt}`",
            )?;
            self.skip_newlines();
            while !self.at(&TokenKind::RBrace) {
                let (name, nspan) = self.expect_ident("a name")?;
                names.push((name, nspan));
                self.skip_newlines();
                if self.at(&TokenKind::Comma) {
                    self.advance();
                    self.skip_newlines();
                } else if !self.at(&TokenKind::RBrace) {
                    return Err(self.error_here("`,` or `}`"));
                }
            }
            self.advance();
        }
        let alias = if self.at_kw(Keyword::As) {
            self.advance();
            self.expect_ident("a name for the module")?.0
        } else {
            match &path {
                ImportPath::Std(name) => name.clone(),
                ImportPath::Project(p) => {
                    let last = p.rsplit('/').next().unwrap_or(p);
                    // `import "x/match"`: `match.f()` could never be written.
                    if crate::lexer::is_keyword(last) {
                        return Err(FlockError::syntax(
                            format!("the module's name would be `{last}`, which is a keyword, so it couldn't be used: give it another name with `as`, like `import \"{p}\" as {last}_mod`"),
                            span,
                        ));
                    }
                    last.to_string()
                }
            }
        };
        Ok(Import {
            path,
            alias,
            names,
            span,
            key: String::new(),
        })
    }

    /// `(a, (b, _))` after `let` / `var`.
    fn let_pattern(&mut self) -> Result<LetPattern, FlockError> {
        let span = self.peek().span;
        match self.peek_kind().clone() {
            TokenKind::Ident(name) => {
                self.advance();
                Ok(if name == "_" {
                    LetPattern::Skip
                } else {
                    LetPattern::Name {
                        name,
                        span,
                        target: Res::Unresolved,
                    }
                })
            }
            TokenKind::LParen => {
                self.advance();
                let mut items = Vec::new();
                self.skip_newlines();
                while !self.at(&TokenKind::RParen) {
                    items.push(self.let_pattern()?);
                    self.skip_newlines();
                    if self.at(&TokenKind::Comma) {
                        self.advance();
                        self.skip_newlines();
                    } else if !self.at(&TokenKind::RParen) {
                        return Err(self.error_here("`,` or `)`"));
                    }
                }
                self.advance();
                if items.len() < 2 {
                    return Err(FlockError::syntax(
                        "unpacking needs a tuple of at least two names: `let (a, b) = ...`",
                        span,
                    ));
                }
                Ok(LetPattern::Tuple(items, span))
            }
            _ => Err(self.error_here("a name, `_` or `(` to unpack a tuple")),
        }
    }

    /// A `match` pattern, with `|` alternatives.
    fn pattern(&mut self) -> Result<Pattern, FlockError> {
        let saved = self.in_pattern;
        self.in_pattern = true;
        let p = self.pattern_alts();
        self.in_pattern = saved;
        p
    }

    fn pattern_alts(&mut self) -> Result<Pattern, FlockError> {
        let first = self.single_pattern()?;
        if !self.at(&TokenKind::Pipe) {
            return Ok(first);
        }
        let span = first.span;
        let mut alts = vec![first];
        while self.at(&TokenKind::Pipe) {
            self.advance();
            self.skip_newlines();
            alts.push(self.single_pattern()?);
        }
        Ok(Pattern {
            kind: PatternKind::Or(alts),
            span,
        })
    }

    fn pattern_int(&mut self) -> Result<i64, FlockError> {
        let neg = if self.at(&TokenKind::Minus) {
            self.advance();
            true
        } else {
            false
        };
        match self.peek_kind().clone() {
            TokenKind::Int(n) => {
                self.advance();
                Ok(if neg { -n } else { n })
            }
            _ => Err(self.error_here("a whole number")),
        }
    }

    fn single_pattern(&mut self) -> Result<Pattern, FlockError> {
        let span = self.peek().span;
        let kind = match self.peek_kind().clone() {
            TokenKind::Int(_) | TokenKind::Minus => {
                let a = self.pattern_int()?;
                if self.at(&TokenKind::DotDot) {
                    self.advance();
                    let b = self.pattern_int()?;
                    PatternKind::Range(a, b)
                } else {
                    PatternKind::Int(a)
                }
            }
            TokenKind::Float(_) => {
                return Err(FlockError::syntax(
                    "a `match` can't compare floats exactly: use `if` with `<` / `>` instead",
                    span,
                ))
            }
            TokenKind::Str(s) => {
                self.advance();
                PatternKind::Str(s)
            }
            TokenKind::InterpStr(_) => {
                return Err(FlockError::syntax(
                    "a pattern can't contain `{...}`: compare in a guard (`x if x == \"{s}\"`), or write `{{` for a brace",
                    span,
                ))
            }
            TokenKind::LParen => {
                self.advance();
                let mut pats = Vec::new();
                self.skip_newlines();
                while !self.at(&TokenKind::RParen) {
                    pats.push(self.pattern()?);
                    self.skip_newlines();
                    if self.at(&TokenKind::Comma) {
                        self.advance();
                        self.skip_newlines();
                    } else if !self.at(&TokenKind::RParen) {
                        return Err(self.error_here("`,` or `)`"));
                    }
                }
                self.advance();
                if pats.len() == 1 {
                    return Ok(pats.pop().expect("one"));
                }
                if pats.is_empty() {
                    return Err(FlockError::syntax(
                        "a tuple pattern needs at least two parts: `(a, b)`",
                        span,
                    ));
                }
                PatternKind::Tuple(pats)
            }
            TokenKind::Kw(Keyword::True) => {
                self.advance();
                PatternKind::Bool(true)
            }
            TokenKind::Kw(Keyword::False) => {
                self.advance();
                PatternKind::Bool(false)
            }
            TokenKind::Ident(name) => {
                self.advance();
                if name == "_" {
                    PatternKind::Wildcard
                } else {
                    // `Shape.Circle`, or `geo.Shape.Circle` from a module.
                    let mut parts = vec![name];
                    while self.at(&TokenKind::Dot) {
                        self.advance();
                        parts.push(self.expect_ident("a variant name after `.`")?.0);
                    }
                    let name = parts.pop().expect("one part");
                    let qualifier = (!parts.is_empty()).then(|| parts.join("."));
                    let args = match self.peek_kind() {
                        TokenKind::LParen => {
                            self.advance();
                            let mut pats = Vec::new();
                            self.skip_newlines();
                            while !self.at(&TokenKind::RParen) {
                                pats.push(self.pattern()?);
                                self.skip_newlines();
                                if self.at(&TokenKind::Comma) {
                                    self.advance();
                                    self.skip_newlines();
                                } else if !self.at(&TokenKind::RParen) {
                                    return Err(self.error_here("`,` or `)`"));
                                }
                            }
                            self.advance();
                            Some(VariantPats::Positional(pats))
                        }
                        TokenKind::LBrace => Some(self.named_field_patterns()?),
                        _ => None,
                    };
                    match (qualifier, args) {
                        (None, None) => PatternKind::Bind { name, slot: 0 },
                        (qualifier, args) => PatternKind::Variant {
                            qualifier,
                            name,
                            args: args.unwrap_or(VariantPats::Unit),
                            resolved: (0, 0),
                        },
                    }
                }
            }
            _ => {
                return Err(self.error_here(
                    "a pattern: a value like `3` or `\"yes\"`, a variant like `Circle(r)`, a name, or `_`",
                ))
            }
        };
        Ok(Pattern { kind, span })
    }

    /// `{ width, length: l, .. }` in a pattern.
    fn named_field_patterns(&mut self) -> Result<VariantPats, FlockError> {
        self.expect(TokenKind::LBrace, "`{`")?;
        let mut fields: Vec<(String, Pattern, u32)> = Vec::new();
        let mut rest = false;
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            if self.at(&TokenKind::DotDot) {
                self.advance();
                rest = true;
                self.skip_newlines();
                if !self.at(&TokenKind::RBrace) {
                    return Err(self.error_here("`}` (`..` comes last)"));
                }
                break;
            }
            let (fname, fspan) = self.expect_ident("a field name")?;
            if fields.iter().any(|(n, _, _)| *n == fname) {
                return Err(FlockError::syntax(
                    format!("field `{fname}` appears twice"),
                    fspan,
                ));
            }
            let pat = if self.at(&TokenKind::Colon) {
                self.advance();
                self.skip_newlines();
                self.pattern()?
            } else {
                Pattern {
                    kind: PatternKind::Bind {
                        name: fname.clone(),
                        slot: 0,
                    },
                    span: fspan,
                }
            };
            fields.push((fname, pat, 0));
            self.skip_newlines();
            if self.at(&TokenKind::Comma) {
                self.advance();
                self.skip_newlines();
            } else if !self.at(&TokenKind::RBrace) {
                return Err(self.error_here("`,` or `}`"));
            }
        }
        self.advance();
        Ok(VariantPats::Named { fields, rest })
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
            ExprKind::Tuple(items) => {
                let a: Vec<String> = items.iter().map(sexpr).collect();
                format!("(tuple {})", a.join(" "))
            }
            ExprKind::Interp(items) => {
                let a: Vec<String> = items.iter().map(sexpr).collect();
                format!("(interp {})", a.join(" "))
            }
            ExprKind::MapLit(entries) => {
                let a: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| format!("({} {})", sexpr(k), sexpr(v)))
                    .collect();
                format!("(map {})", a.join(" "))
            }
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
            ExprKind::Match { arms, .. } => format!("(match {})", arms.len()),
            ExprKind::Try(x) => format!("({}?)", sexpr(x)),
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
    fn enums_match_and_try() {
        let p = parse(
            lex("enum Shape[T] { Circle(float), Rect { w: float, h: float }, Empty }\nfn f[T](x: T) -> T { return x }\n")
                .unwrap(),
        )
        .unwrap();
        let StmtKind::Enum(def) = &p.stmts[0].kind else {
            panic!("not an enum")
        };
        assert_eq!(def.params, vec!["T"]);
        assert_eq!(def.variants.len(), 3);
        assert!(matches!(def.variants[1].fields, VariantFields::Named(ref f) if f.len() == 2));
        let StmtKind::Fn(f) = &p.stmts[1].kind else {
            panic!("not a fn")
        };
        assert_eq!(f.type_params, vec!["T"]);
        assert_eq!(
            e("match x { 1 | 2 => a, Some(y) if y > 0 => b, _ => c }"),
            "(match 3)"
        );
        assert_eq!(e("f(x)?"), "((call f x)?)");
    }

    #[test]
    fn tuples() {
        assert_eq!(e("(1, x + 2)"), "(tuple 1 (+ x 2))");
        assert_eq!(e("(1 + 2)"), "(+ 1 2)");
        assert_eq!(e("t.0.1"), "(. (. t 0) 1)");
        assert_eq!(e("(x) => x"), "(lambda 1)");
        assert!(matches!(
            first("let (a, (b, _)) = t").kind,
            StmtKind::LetTuple { mutable: false, pattern: LetPattern::Tuple(ref ps, _), .. } if ps.len() == 2
        ));
    }

    #[test]
    fn map_literals_and_blocks() {
        assert_eq!(e("{\"a\": 1, b: 2}"), "(map (\"a\" 1) (b 2))");
        assert_eq!(e("{:}"), "(map )");
        // A block: its first line has no `:` outside brackets.
        assert!(matches!(e("{ Point { x: 1 } }").as_str(), s if s.starts_with("(block")));
        assert!(e("{ f(x) }").starts_with("(block"));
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
