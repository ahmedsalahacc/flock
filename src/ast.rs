//! The syntax tree produced by the parser.
//!
//! The checker (`check.rs`) fills in the `res`, `slot`, `index` and
//! `frame_size` fields, so the interpreter never looks names up by string.

use std::sync::Arc;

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
    Builtin(&'static str),
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub ty: Option<TypeExpr>,
    pub span: Span,
}

/// A named function (`fn add(a, b) { ... }`) or a lambda (`(a, b) => a + b`).
#[derive(Debug)]
pub struct FnDef {
    pub name: Option<String>,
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
    Str(Arc<str>),
    Var {
        name: String,
        res: Res,
    },
    Array(Vec<Expr>),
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
    /// `p.x`. `index` is the field's position, set by the checker.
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
    },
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
    /// `pod[kind] callee(args)`: start the call somewhere else and get a future.
    Pod {
        kind: PodKind,
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    /// `await future`: wait for a pod's result.
    Await(Box<Expr>),
    /// `type_of(arg)`, rewritten by the checker. `id` indexes the list of
    /// type names the checker hands to the interpreter (e.g. `"[int]"`).
    TypeOf {
        arg: Box<Expr>,
        id: u32,
    },
}

/// Field names of a struct, shared by all its values at run time.
#[derive(Debug)]
pub struct StructLayout {
    pub name: String,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub kind: ExprKind,
    /// Location used in error messages (the operator for binary ops).
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum StmtKind {
    /// `let x = ...` (mutable = false) or `var x = ...` (mutable = true).
    /// `target` is where the value is stored (set by the checker);
    /// `Unresolved` for `let _ = ...`, which discards the value.
    Let {
        name: String,
        mutable: bool,
        ty: Option<TypeExpr>,
        value: Expr,
        target: Res,
    },
    /// `x = ...`, `xs[i] = ...`, `p.x = ...`. `target` is a `Var`,
    /// `Index` or `Field` chain ending in a `Var`.
    Assign {
        target: Expr,
        value: Expr,
    },
    Fn(Arc<FnDef>),
    Struct(StructDef),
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
}
