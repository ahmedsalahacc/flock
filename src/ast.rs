//! The syntax tree produced by the parser.
//!
//! The checker (`check.rs`) fills in the `res`, `slot`, `index` and
//! `frame_size` fields, so the interpreter never looks names up by string.

use std::sync::Arc;

use crate::builtins::{Builtin, Extern};
use crate::error::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::Eq => "==",
            BinOp::NotEq => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicOp {
    And,
    Or,
}

/// A written type: `int`, `[float]`, `fn(int, int) -> bool`, `Point`.
#[derive(Debug, Clone)]
pub enum TypeExprKind {
    Named(String),
    /// `Future[int]`
    Generic(String, Vec<TypeExpr>),
    Array(Box<TypeExpr>),
    Fn(Vec<TypeExpr>, Option<Box<TypeExpr>>),
    /// `(int, str)`; `()` is the unit type.
    Tuple(Vec<TypeExpr>),
    /// `{str: int}`
    Map(Box<TypeExpr>, Box<TypeExpr>),
    /// `{int}`
    Set(Box<TypeExpr>),
}

#[derive(Debug, Clone)]
pub struct TypeExpr {
    pub kind: TypeExprKind,
    pub span: Span,
}

/// Where a `pod[...]` call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodKind {
    /// Another thread in the same process.
    Thread,
    /// A separate process (Phase 4).
    Isolated,
    /// The GPU (Phase 5).
    Gpu,
}

impl PodKind {
    pub fn name(self) -> &'static str {
        match self {
            PodKind::Thread => "thread",
            PodKind::Isolated => "isolated",
            PodKind::Gpu => "gpu",
        }
    }
}

/// Where a variable lives at run time. Filled in by the checker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Res {
    Unresolved,
    /// Slot in the current call's frame.
    Local(u32),
    /// Slot in the global table (functions and top-level `let` constants).
    Global(u32),
    /// A built-in function.
    Builtin(Builtin),
    /// An enum variant used as a value or constructor: (enum id, variant).
    Variant(u32, u32),
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub ty: Option<TypeExpr>,
    pub span: Span,
}

/// A named function (`fn add(a, b) { ... }`) or a lambda (`(a, b) => a + b`).
/// `Clone` only so the REPL can check a copy of a line (see
/// `Checker::own_def`).
#[derive(Debug, Clone)]
pub struct FnDef {
    pub name: Option<String>,
    /// `fn first[T](...)`: the names of the type parameters.
    pub type_params: Vec<String>,
    /// `[T: num]`, `[T: ord]`: what a type parameter must be, by position
    /// (`None`: any type).
    pub bounds: Vec<Option<String>>,
    /// `extern fn`: a standard library function implemented in Rust (no
    /// body); see `stdlib.rs`.
    pub intrinsic: bool,
    /// That function's number. Set by the checker.
    pub native: Option<Extern>,
    /// The body as bytecode, once it has been called.
    pub code: crate::interp::vm::CodeSlot,
    pub params: Vec<Param>,
    pub ret: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
    /// Number of local slots a call needs (params come first). Set by the checker.
    pub frame_size: u32,
    /// For lambdas: (slot in the creating frame, slot in the lambda's frame).
    pub captures: Vec<(u32, u32)>,
    /// For named functions: the global slot that holds the function value.
    pub global: u32,
    /// For lambdas: a number unique within the program, the same in every
    /// process that checks the same source. Used to send lambdas to
    /// isolated pods.
    pub lambda_id: u32,
    /// See [`FnDef::globals_used`].
    pub globals_used: std::sync::OnceLock<Vec<u32>>,
}

impl FnDef {
    /// The global slots (functions and top-level `let`s) named in the body,
    /// also inside the lambdas written in it. Found the first time it's
    /// asked for, which must be after the checker has filled in the slots.
    pub fn globals_used(&self) -> &[u32] {
        self.globals_used.get_or_init(|| {
            let mut d = Defs {
                globals: Some(Default::default()),
                ..Defs::default()
            };
            d.add_body(&self.body);
            d.globals.into_iter().flatten().collect()
        })
    }
}

#[derive(Debug, Clone)]
pub struct FieldDef {
    pub name: String,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct StructDef {
    pub name: String,
    /// `struct Pair[A, B] { ... }`: the names of the type parameters.
    pub params: Vec<String>,
    pub fields: Vec<FieldDef>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    Int(i64),
    Float(f64),
    Bool(bool),
    /// A string literal (with its ASCII flag computed once).
    Str(crate::value::FStr),
    Var {
        name: String,
        res: Res,
    },
    Array(Vec<Expr>),
    /// `(1, "one")`: two or more values.
    Tuple(Vec<Expr>),
    /// `"score: {score}"`: the pieces, joined as `show` prints them.
    Interp(Vec<Expr>),
    /// `{"a": 1, "b": 2}`; `{:}` is an empty map.
    MapLit(Vec<(Expr, Expr)>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// `and` / `or`, which short-circuit.
    Logical(LogicOp, Box<Expr>, Box<Expr>),
    /// `start..end` (end excluded).
    Range(Box<Expr>, Box<Expr>),
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    Index {
        target: Box<Expr>,
        index: Box<Expr>,
    },
    /// `p.x`, or `t.0` on a tuple. `index` is the field's position, set by
    /// the checker.
    Field {
        target: Box<Expr>,
        name: String,
        index: u32,
    },
    /// `Point { x: 1.0, y: 2.0 }`. Fields stay in the order written (and
    /// are evaluated in that order); the checker sets `positions` (each
    /// field's place in the declaration) and `layout`.
    StructLit {
        name: String,
        fields: Vec<(String, Expr, Span)>,
        positions: Vec<u32>,
        layout: Option<Arc<StructLayout>>,
        /// Set instead of `layout` when this builds an enum variant with
        /// named fields: `Rect { width: 4.0, length: 5.0 }`.
        variant: Option<Arc<VariantLayout>>,
    },
    /// `match value { pattern => result, ... }`: the first arm whose pattern
    /// fits (and whose `if` guard holds) gives the result.
    Match {
        value: Box<Expr>,
        arms: Vec<Arm>,
    },
    /// `expr?`: the value inside `Ok(...)` / `Some(...)`, or return the
    /// `Err` / `None` from the current function.
    Try(Box<Expr>),
    Lambda(Arc<FnDef>),
    If {
        cond: Box<Expr>,
        then: Block,
        /// Either a `Block` expression or another `If` (for `else if`).
        otherwise: Option<Box<Expr>>,
    },
    Block(Block),
    /// int -> float conversion inserted by the checker (e.g. `let x: float = 1`).
    ToFloat(Box<Expr>),
    /// A number literal used where an f32 is expected (e.g. `x * 2.0` with
    /// `x: f32`), inserted by the checker.
    ToF32(Box<Expr>),
    /// `pod[kind] callee(args)`: start the call somewhere else and get a future.
    Pod {
        kind: PodKind,
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    /// A future passed as an argument of a `pod[...]` call where the function
    /// takes its value (inserted by the checker): the pod waits for it.
    PodWait(Box<Expr>),
    /// `await future` waits for a pod's result; `await future else value`
    /// gives `value` instead if the pod failed or crashed.
    Await {
        future: Box<Expr>,
        fallback: Option<Box<Expr>>,
    },
    /// `type_of(arg)`, rewritten by the checker. `id` indexes the list of
    /// type names the checker hands to the interpreter (e.g. `"[int]"`).
    TypeOf {
        arg: Box<Expr>,
        id: u32,
    },
}

/// One arm of a `match`.
#[derive(Debug, Clone)]
pub struct Arm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct Pattern {
    pub kind: PatternKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum PatternKind {
    /// `_`: anything, not kept.
    Wildcard,
    /// `name`: anything, kept in a new local (slot set by the checker).
    /// A bare name that is a variant without data (`None`, `Empty`) becomes
    /// a `Variant` pattern instead.
    Bind {
        name: String,
        slot: u32,
    },
    Int(i64),
    Str(Arc<str>),
    Bool(bool),
    /// `400..500`: an int in the range (end excluded).
    Range(i64, i64),
    /// `Circle(r)`, `Rect { width, length }`, `None`, `Shape.Empty`.
    Variant {
        /// `Shape` in `Shape.Circle(r)`.
        qualifier: Option<String>,
        name: String,
        args: VariantPats,
        /// (enum id, variant index), set by the checker.
        resolved: (u32, u32),
    },
    /// `a | b | c`: any of them (can't bind names).
    Or(Vec<Pattern>),
    /// `(a, _, 0)`: a tuple, element by element.
    Tuple(Vec<Pattern>),
}

#[derive(Debug, Clone)]
pub enum VariantPats {
    /// `None`
    Unit,
    /// `Circle(r)`, `Rect(w, h)`
    Positional(Vec<Pattern>),
    /// `Rect { width, length: l, .. }`: (field, pattern, field index set by
    /// the checker); `rest` is the trailing `..`.
    Named {
        fields: Vec<(String, Pattern, u32)>,
        rest: bool,
    },
}

/// One variant of an enum, shared by all its values at run time.
#[derive(Debug)]
pub struct VariantLayout {
    /// The enum's position among all enums declared (the same in every
    /// process that checks the same source).
    pub enum_id: u32,
    pub enum_name: String,
    /// The variant's position in the enum.
    pub index: u32,
    pub name: String,
    /// Field names, for a variant declared with `{ name: type, ... }`.
    pub field_names: Option<Vec<String>>,
    pub arity: u32,
}

/// `enum Shape[T] { Circle(float), Rect { width: float, length: float }, Empty }`
#[derive(Debug, Clone)]
pub struct EnumDef {
    pub name: String,
    pub params: Vec<String>,
    pub variants: Vec<VariantDef>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct VariantDef {
    pub name: String,
    pub fields: VariantFields,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum VariantFields {
    Unit,
    Positional(Vec<TypeExpr>),
    Named(Vec<FieldDef>),
}

/// Field names of a struct, shared by all its values at run time.
#[derive(Debug)]
pub struct StructLayout {
    /// Position among all structs declared (the same in every process that
    /// checks the same source).
    pub id: u32,
    pub name: String,
    pub fields: Vec<String>,
}

/// Every function, lambda and struct layout of the checked program(s), by
/// number. Lets a value sent between processes be rebuilt on the other side.
#[derive(Default, Clone)]
pub struct Defs {
    pub fns: std::collections::HashMap<u32, Arc<FnDef>>,
    pub lambdas: std::collections::HashMap<u32, Arc<FnDef>>,
    pub layouts: std::collections::HashMap<u32, Arc<StructLayout>>,
    /// Enum variants by (enum id, variant index).
    pub variants: std::collections::HashMap<(u32, u32), Arc<VariantLayout>>,
    /// Every call of a named function or built-in seen: the callee and where.
    /// Only collected when `collect_calls` is set (the checker's effect
    /// search); otherwise it would keep growing with every REPL entry.
    pub calls: Vec<(Res, String, Span)>,
    pub collect_calls: bool,
    /// Every `await` (true) and `pod[...]` (false), if set. Lambdas are left
    /// out then: they may run later, or never.
    pub pods: Option<Vec<(bool, Span)>>,
    /// With `pods`: look into lambdas too, since they do run.
    pub lambdas_run: bool,
    /// Every global slot named, if set (see [`FnDef::globals_used`]).
    pub globals: Option<std::collections::BTreeSet<u32>>,
}

impl Defs {
    /// The functions, lambdas and calls in one function body.
    pub fn add_body(&mut self, body: &Block) {
        self.visit_block(body);
    }

    /// Add everything in a program that `checker` has just checked.
    pub fn add_checked(
        &mut self,
        program: &Program,
        checker: &crate::check::Checker,
        variants: &[Arc<VariantLayout>],
    ) {
        self.add_program(program);
        for l in checker.struct_layouts() {
            self.layouts.insert(l.id, l);
        }
        for v in variants {
            self.variants.insert((v.enum_id, v.index), v.clone());
        }
    }

    /// Add the functions and lambdas of a checked program.
    pub fn add_program(&mut self, program: &Program) {
        for stmt in &program.stmts {
            self.visit_stmt(stmt);
        }
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let {
                value, write_back, ..
            } => {
                self.visit_expr(value);
                if let Some(place) = write_back {
                    self.visit_expr(place);
                }
            }
            StmtKind::LetTuple { value, .. } => self.visit_expr(value),
            StmtKind::Assign { target, value, .. } => {
                self.visit_expr(target);
                self.visit_expr(value);
            }
            StmtKind::Fn(def) => {
                self.fns.insert(def.global, def.clone());
                self.visit_block(&def.body);
            }
            StmtKind::Struct(_)
            | StmtKind::Enum(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Import(_)
            | StmtKind::Module { .. } => {}
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    self.visit_expr(e);
                }
            }
            StmtKind::While { cond, body } => {
                self.visit_expr(cond);
                self.visit_block(body);
            }
            StmtKind::For { iter, body, .. } => {
                self.visit_expr(iter);
                self.visit_block(body);
            }
            StmtKind::Expr(e) => self.visit_expr(e),
        }
    }

    fn visit_block(&mut self, b: &Block) {
        for s in &b.stmts {
            self.visit_stmt(s);
        }
    }

    fn visit_expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Bool(_) | ExprKind::Str(_) => {}
            ExprKind::Var { res, .. } => {
                if let (Some(globals), Res::Global(slot)) = (&mut self.globals, res) {
                    globals.insert(*slot);
                }
            }
            ExprKind::Array(items) | ExprKind::Tuple(items) | ExprKind::Interp(items) => {
                items.iter().for_each(|x| self.visit_expr(x))
            }
            ExprKind::MapLit(entries) => entries.iter().for_each(|(k, v)| {
                self.visit_expr(k);
                self.visit_expr(v);
            }),
            ExprKind::Unary(_, x)
            | ExprKind::ToFloat(x)
            | ExprKind::ToF32(x)
            | ExprKind::PodWait(x)
            | ExprKind::Try(x) => self.visit_expr(x),
            ExprKind::Match { value, arms } => {
                self.visit_expr(value);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.visit_expr(g);
                    }
                    self.visit_expr(&arm.body);
                }
            }
            ExprKind::Binary(_, a, b) | ExprKind::Logical(_, a, b) | ExprKind::Range(a, b) => {
                self.visit_expr(a);
                self.visit_expr(b);
            }
            ExprKind::Call { callee, args } | ExprKind::Pod { callee, args, .. } => {
                if let (Some(pods), ExprKind::Pod { .. }) = (&mut self.pods, &e.kind) {
                    pods.push((false, e.span));
                }
                if let ExprKind::Var { name, res } = &callee.kind {
                    if self.collect_calls {
                        self.calls.push((*res, name.clone(), callee.span));
                    }
                }
                self.visit_expr(callee);
                args.iter().for_each(|x| self.visit_expr(x));
            }
            ExprKind::Index { target, index } => {
                self.visit_expr(target);
                self.visit_expr(index);
            }
            ExprKind::Field { target, .. } => self.visit_expr(target),
            ExprKind::StructLit {
                fields,
                layout,
                variant,
                ..
            } => {
                if let Some(l) = layout {
                    self.layouts.insert(l.id, l.clone());
                }
                if let Some(v) = variant {
                    self.variants.insert((v.enum_id, v.index), v.clone());
                }
                fields.iter().for_each(|(_, x, _)| self.visit_expr(x));
            }
            ExprKind::Lambda(_) if self.pods.is_some() && !self.lambdas_run => {}
            ExprKind::Lambda(def) => {
                self.lambdas.insert(def.lambda_id, def.clone());
                self.visit_block(&def.body);
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                self.visit_expr(cond);
                self.visit_block(then);
                if let Some(o) = otherwise {
                    self.visit_expr(o);
                }
            }
            ExprKind::Block(b) => self.visit_block(b),
            ExprKind::Await { future, fallback } => {
                if let Some(pods) = &mut self.pods {
                    pods.push((true, e.span));
                }
                self.visit_expr(future);
                if let Some(f) = fallback {
                    self.visit_expr(f);
                }
            }
            ExprKind::TypeOf { arg, .. } => self.visit_expr(arg),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub kind: ExprKind,
    /// Location used in error messages (the operator for binary ops).
    pub span: Span,
}

/// `import std.math`, `import "game/player" as p`, `import std.math.{pi}`.
#[derive(Debug, Clone)]
pub struct Import {
    pub path: ImportPath,
    /// The name the module is used by: `as p`, or its path's last part
    /// (`math`, `player`).
    pub alias: String,
    /// `.{a, b}`: names used without the module's name.
    pub names: Vec<(String, Span)>,
    pub span: Span,
    /// The module's prefix in the combined program (`math`), set when the
    /// modules are loaded.
    pub key: String,
}

#[derive(Debug, Clone)]
pub enum ImportPath {
    /// `std.math`: a module of the standard library.
    Std(String),
    /// `"game/enemies"`: a module of the project, from the project root:
    /// `game/enemies.flk`, or the folder `game/enemies/`.
    Project(String),
}

/// The left side of `let (a, (b, _)) = ...`.
#[derive(Debug, Clone)]
pub enum LetPattern {
    /// A new variable; `target` is set by the checker as for `let`.
    Name {
        name: String,
        span: Span,
        target: Res,
    },
    /// `_`: the value is dropped.
    Skip,
    /// `(a, b, ...)`: a tuple with this many elements.
    Tuple(Vec<LetPattern>, Span),
}

#[derive(Debug, Clone)]
pub enum StmtKind {
    Import(Import),
    /// Put in by the module loader: the statements after this belong to
    /// module `key` (`None`: the main program), which exports `pubs`.
    Module {
        key: Option<String>,
        pubs: Vec<String>,
    },
    /// `let x = ...` (mutable = false) or `var x = ...` (mutable = true).
    /// `target` is where the value is stored (set by the checker);
    /// `Unresolved` for `let _ = ...`, which discards the value.
    Let {
        name: String,
        mutable: bool,
        ty: Option<TypeExpr>,
        value: Expr,
        target: Res,
        /// `m[k]` when this `let` is later followed by `m[k] = name` with
        /// nothing in between using `m` (set by the checker, see
        /// `place::mark_write_backs`): the value can be moved out of `m[k]`
        /// meanwhile, so changing it doesn't copy it.
        write_back: Option<Box<Expr>>,
    },
    /// `let (a, b) = ...` / `var (x, y) = ...`: unpacks a tuple.
    LetTuple {
        mutable: bool,
        ty: Option<TypeExpr>,
        pattern: LetPattern,
        value: Expr,
    },
    /// `x = ...`, `xs[i] = ...`, `p.x = ...`. `target` is a `Var`,
    /// `Index` or `Field` chain ending in a `Var`.
    Assign {
        target: Expr,
        value: Expr,
        /// `xs = push(xs, v)` or `xs = xs + ys` on an array: it can grow in
        /// place. Set by the checker (see `place::growth`).
        grows: bool,
    },
    Fn(Arc<FnDef>),
    Struct(StructDef),
    Enum(EnumDef),
    Return(Option<Expr>),
    Break,
    Continue,
    While {
        cond: Expr,
        body: Block,
    },
    For {
        var: String,
        iter: Expr,
        body: Block,
        /// Slot of the loop variable (set by the checker).
        slot: u32,
    },
    Expr(Expr),
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Debug, Clone, Default)]
pub struct Program {
    pub stmts: Vec<Stmt>,
    /// The top-level names marked `pub` (what a module exports).
    pub pubs: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // QA on #22: every `Defs` collected every call, though only the
    // checker's effect search reads them; in the REPL the list kept growing
    // and was copied on each entry.
    #[test]
    fn defs_collect_calls_only_when_asked() {
        let program = crate::parser::parse(
            crate::lexer::lex("fn f() -> int { return 1 }\nshow(f(), len([1]))\n").unwrap(),
        )
        .unwrap();
        let mut d = Defs::default();
        d.add_program(&program);
        assert!(d.calls.is_empty());
        let mut d = Defs {
            collect_calls: true,
            ..Defs::default()
        };
        d.add_program(&program);
        assert_eq!(d.calls.len(), 3);
    }
}
