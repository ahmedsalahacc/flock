//! `pod[gpu]`: compiling a Flock function into GPU kernels.
//!
//! A GPU function takes `f32` and `[f32]` parameters and is written with
//! array operations. The compiler turns its body into a list of [`Step`]s:
//!
//! - `map(xs, f)` / `zip_with(xs, ys, f)` → one element-wise kernel, with the
//!   lambda's body compiled to a scalar [`GExpr`] that runs once per element;
//! - `reduce(xs, op)` with `+`, `*`, `max` or `min` → a tree-reduction kernel
//!   (several passes for large arrays) whose result is a scalar.
//!
//! Scalars (parameters, reduction results, array lengths) live in one small
//! "scalars" buffer that every kernel can read. [`wgsl`] turns steps into
//! shader code; [`device`] runs them with `wgpu`.

pub mod device;
pub mod wgsl;

use std::collections::HashMap;

use crate::ast::*;
use crate::error::{FlockError, Span};
use crate::types::Ty;

/// A scalar expression on the GPU (f32 or bool).
#[derive(Debug, Clone, PartialEq)]
pub enum GExpr {
    Const(f32),
    Bool(bool),
    /// A scalar parameter, by position among the scalar parameters.
    Param(u32),
    /// The result of reduction number `n`.
    Reduced(u32),
    /// The length of array `n`, as an f32.
    Len(u32),
    /// Inside a map: the current element of input `n`.
    Elem(u32),
    Neg(Box<GExpr>),
    Not(Box<GExpr>),
    Bin(BinOp, Box<GExpr>, Box<GExpr>),
    Logic(LogicOp, Box<GExpr>, Box<GExpr>),
    /// A math built-in: sqrt, exp, abs, pow, min, max.
    Call(&'static str, Vec<GExpr>),
    Select(Box<GExpr>, Box<GExpr>, Box<GExpr>),
}

impl GExpr {
    /// Does this expression read the scalars buffer?
    pub fn uses_scalars(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| {
            if matches!(e, GExpr::Param(_) | GExpr::Reduced(_) | GExpr::Len(_)) {
                found = true;
            }
        });
        found
    }

    pub fn uses_elem(&self, k: u32) -> bool {
        let mut found = false;
        self.walk(&mut |e| {
            if *e == GExpr::Elem(k) {
                found = true;
            }
        });
        found
    }

    fn walk(&self, f: &mut dyn FnMut(&GExpr)) {
        f(self);
        match self {
            GExpr::Neg(a) | GExpr::Not(a) => a.walk(f),
            GExpr::Bin(_, a, b) | GExpr::Logic(_, a, b) => {
                a.walk(f);
                b.walk(f);
            }
            GExpr::Call(_, args) => args.iter().for_each(|a| a.walk(f)),
            GExpr::Select(c, a, b) => {
                c.walk(f);
                a.walk(f);
                b.walk(f);
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedOp {
    Sum,
    Product,
    Max,
    Min,
}

impl RedOp {
    pub fn name(self) -> &'static str {
        match self {
            RedOp::Sum => "sum",
            RedOp::Product => "product",
            RedOp::Max => "max",
            RedOp::Min => "min",
        }
    }
}

/// One kernel launch (a reduce may need several passes).
#[derive(Debug, Clone)]
pub enum Step {
    /// `out[i] = body` for every element; `inputs[k]` is `Elem(k)`.
    Map {
        out: u32,
        inputs: Vec<u32>,
        body: GExpr,
        span: Span,
    },
    /// Reduce array `input` into reduction slot `slot`.
    Reduce {
        input: u32,
        op: RedOp,
        slot: u32,
        span: Span,
    },
}

/// Where an array comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArraySource {
    /// The `n`-th array parameter.
    Param(u32),
    /// Produced by a map step.
    Computed,
}

#[derive(Debug, Clone)]
pub enum GResult {
    Array(u32),
    Scalar(GExpr),
}

/// A function compiled for the GPU.
#[derive(Debug, Clone)]
pub struct GpuFn {
    pub name: String,
    /// For each parameter: `true` if it's an array.
    pub param_is_array: Vec<bool>,
    pub n_scalar_params: u32,
    /// Every array: parameters first, then map outputs.
    pub arrays: Vec<ArraySource>,
    pub n_reductions: u32,
    pub steps: Vec<Step>,
    pub result: GResult,
}

impl GpuFn {
    /// Index of a scalar in the scalars buffer.
    pub fn scalar_index(&self, e: &GExpr) -> Option<u32> {
        match e {
            GExpr::Param(i) => Some(*i),
            GExpr::Reduced(r) => Some(self.n_scalar_params + r),
            GExpr::Len(a) => Some(self.n_scalar_params + self.n_reductions + a),
            _ => None,
        }
    }

    pub fn n_scalars(&self) -> u32 {
        self.n_scalar_params + self.n_reductions + self.arrays.len() as u32
    }

    /// A human-readable plan, for `flock gpu-plan`.
    pub fn describe(&self) -> String {
        let mut text = String::new();
        let arrays = self.param_is_array.iter().filter(|a| **a).count();
        text.push_str(&format!(
            "pod[gpu] {}: {} array parameter(s), {} scalar parameter(s), {} kernel(s)\n",
            self.name,
            arrays,
            self.n_scalar_params,
            self.steps.len()
        ));
        for (i, s) in self.steps.iter().enumerate() {
            match s {
                Step::Map {
                    out, inputs, span, ..
                } => {
                    let ins: Vec<String> = inputs.iter().map(|a| format!("a{a}")).collect();
                    text.push_str(&format!(
                        "  kernel {}: map ({}) -> a{} (line {}), one GPU thread per element\n",
                        i + 1,
                        ins.join(", "),
                        out,
                        span.line
                    ));
                }
                Step::Reduce {
                    input,
                    op,
                    slot,
                    span,
                } => {
                    text.push_str(&format!(
                        "  kernel {}: reduce {} of a{} -> r{} (line {}), 256 elements per workgroup, repeated until one value is left\n",
                        i + 1,
                        op.name(),
                        input,
                        slot,
                        span.line
                    ));
                }
            }
        }
        match &self.result {
            GResult::Array(a) => text.push_str(&format!("  result: array a{a}\n")),
            GResult::Scalar(_) => {
                text.push_str("  result: a scalar, computed from the reductions\n")
            }
        }
        text
    }
}

// ---------- compiling ----------

#[derive(Clone)]
enum Val {
    Scalar(GExpr),
    Array(u32),
}

struct Compiler {
    gf: GpuFn,
}

type CResult<T> = Result<T, FlockError>;

fn err<T>(msg: impl Into<String>, span: Span) -> CResult<T> {
    Err(FlockError::check(msg, span))
}

/// Compile `def` (with its checked parameter and return types) for the GPU.
/// Errors point at the part of the function that can't run on a GPU.
pub fn compile(def: &FnDef, params: &[Ty], ret: &Ty) -> CResult<GpuFn> {
    let name = def.name.clone().unwrap_or_default();
    let mut c = Compiler {
        gf: GpuFn {
            name: name.clone(),
            param_is_array: Vec::new(),
            n_scalar_params: 0,
            arrays: Vec::new(),
            n_reductions: 0,
            steps: Vec::new(),
            result: GResult::Scalar(GExpr::Const(0.0)),
        },
    };
    let mut env: HashMap<String, Val> = HashMap::new();
    for (p, t) in def.params.iter().zip(params) {
        match t {
            Ty::F32 => {
                env.insert(
                    p.name.clone(),
                    Val::Scalar(GExpr::Param(c.gf.n_scalar_params)),
                );
                c.gf.n_scalar_params += 1;
                c.gf.param_is_array.push(false);
            }
            Ty::Array(e) if **e == Ty::F32 => {
                let id = c.gf.arrays.len() as u32;
                c.gf.arrays.push(ArraySource::Param(id));
                env.insert(p.name.clone(), Val::Array(id));
                c.gf.param_is_array.push(true);
            }
            _ => {
                return err(
                    format!(
                        "pod[gpu] functions take `f32` and `[f32]` parameters; `{}` isn't one",
                        p.name
                    ),
                    p.span,
                )
            }
        }
    }
    if !matches!(ret, Ty::F32) && !matches!(ret, Ty::Array(e) if **e == Ty::F32) {
        return err(
            format!("`{name}` must return `f32` or `[f32]` to run with pod[gpu]"),
            def.span,
        );
    }

    let n = def.body.stmts.len();
    for (i, stmt) in def.body.stmts.iter().enumerate() {
        let last = i + 1 == n;
        match &stmt.kind {
            StmtKind::Let {
                name,
                mutable,
                value,
                ..
            } => {
                if *mutable {
                    return err("`var` isn't supported in pod[gpu] functions yet; use `let`", stmt.span);
                }
                let v = c.expr(value, &env, false)?;
                env.insert(name.clone(), v);
            }
            StmtKind::Return(Some(e)) if last => {
                c.gf.result = match c.expr(e, &env, false)? {
                    Val::Array(a) => GResult::Array(a),
                    Val::Scalar(s) => GResult::Scalar(s),
                };
            }
            StmtKind::Return(_) => {
                return err(
                    "a pod[gpu] function returns once, with its last line (`return ...`)",
                    stmt.span,
                )
            }
            StmtKind::While { .. } | StmtKind::For { .. } => {
                return err(
                    "loops aren't supported in pod[gpu] functions yet; use `map`, `zip_with` and `reduce`",
                    stmt.span,
                )
            }
            StmtKind::Assign { .. } => {
                return err("assignment isn't supported in pod[gpu] functions", stmt.span)
            }
            StmtKind::Expr(e) => {
                // Gives the `show` message when that's the problem.
                c.expr(e, &env, false)?;
                return err("this line has no effect on the GPU; pod[gpu] functions are a list of `let`s and a `return`", stmt.span);
            }
            _ => return err("this can't run on the GPU", stmt.span),
        }
    }
    if !matches!(
        def.body.stmts.last().map(|s| &s.kind),
        Some(StmtKind::Return(Some(_)))
    ) {
        return err(format!("`{name}` must end with `return ...`"), def.span);
    }
    Ok(c.gf)
}

impl Compiler {
    fn new_array(&mut self) -> u32 {
        self.gf.arrays.push(ArraySource::Computed);
        self.gf.arrays.len() as u32 - 1
    }

    /// Compile an expression. `in_elem`: inside a map's lambda, where only
    /// scalars (the elements and captured scalars) are allowed.
    fn expr(&mut self, e: &Expr, env: &HashMap<String, Val>, in_elem: bool) -> CResult<Val> {
        let span = e.span;
        let scalar = |v: GExpr| Ok(Val::Scalar(v));
        match &e.kind {
            ExprKind::ToF32(inner) => match literal(inner) {
                Some(x) => scalar(GExpr::Const(x)),
                None => err("this can't run on the GPU", span),
            },
            ExprKind::Bool(b) => scalar(GExpr::Bool(*b)),
            ExprKind::Int(_) | ExprKind::Float(_) => err(
                "pod[gpu] functions compute with f32; this number isn't one (use it with an f32, or f32(...))",
                span,
            ),
            ExprKind::Var { name, res } => {
                if let Res::Builtin(b) = res {
                    return err(format!("`{b}` can only be called here, not passed around"), span);
                }
                match env.get(name) {
                    Some(Val::Array(_)) if in_elem => err(
                        format!("the whole array `{name}` can't be used inside a map; only its elements can (use zip_with to combine two arrays)"),
                        span,
                    ),
                    Some(v) => Ok(v.clone()),
                    None => err(
                        format!("`{name}` isn't available in pod[gpu]: a GPU function can only use its parameters and its own `let`s"),
                        span,
                    ),
                }
            }
            ExprKind::Unary(op, x) => {
                let x = self.scalar(x, env, in_elem)?;
                scalar(match op {
                    UnOp::Neg => GExpr::Neg(Box::new(x)),
                    UnOp::Not => GExpr::Not(Box::new(x)),
                })
            }
            ExprKind::Binary(op, a, b) => {
                let a = self.scalar(a, env, in_elem)?;
                let b = self.scalar(b, env, in_elem)?;
                scalar(GExpr::Bin(*op, Box::new(a), Box::new(b)))
            }
            ExprKind::Logical(op, a, b) => {
                let a = self.scalar(a, env, in_elem)?;
                let b = self.scalar(b, env, in_elem)?;
                scalar(GExpr::Logic(*op, Box::new(a), Box::new(b)))
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                let c = self.scalar(cond, env, in_elem)?;
                let t = self.block_value(then, env, in_elem)?;
                let Some(o) = otherwise else {
                    return err("an `if` on the GPU needs an `else`", span);
                };
                let o = self.scalar(o, env, in_elem)?;
                scalar(GExpr::Select(Box::new(c), Box::new(t), Box::new(o)))
            }
            ExprKind::Block(b) => Ok(Val::Scalar(self.block_value(b, env, in_elem)?)),
            ExprKind::Call { callee, args } => self.call(callee, args, env, in_elem, span),
            ExprKind::Lambda(_) => err(
                "a lambda can only be used as the function of `map`, `zip_with` or `reduce` in pod[gpu]",
                span,
            ),
            ExprKind::Str(_) => err("strings aren't supported in pod[gpu]", span),
            ExprKind::Array(_) => err(
                "array literals aren't supported in pod[gpu]; pass arrays as parameters",
                span,
            ),
            ExprKind::Index { .. } => err(
                "indexing isn't supported in pod[gpu] yet; use map / zip_with / reduce",
                span,
            ),
            ExprKind::Field { .. } | ExprKind::StructLit { .. } => {
                err("structs aren't supported in pod[gpu]", span)
            }
            ExprKind::Range(..) => err("ranges aren't supported in pod[gpu]", span),
            ExprKind::Pod { .. } | ExprKind::Await { .. } => {
                err("a pod[gpu] function can't start or await pods", span)
            }
            _ => err("this can't run on the GPU", span),
        }
    }

    fn scalar(&mut self, e: &Expr, env: &HashMap<String, Val>, in_elem: bool) -> CResult<GExpr> {
        match self.expr(e, env, in_elem)? {
            Val::Scalar(s) => Ok(s),
            Val::Array(_) => err(
                "this is a whole array; GPU arithmetic works on single values (use map or zip_with)",
                e.span,
            ),
        }
    }

    fn array(&mut self, e: &Expr, env: &HashMap<String, Val>, in_elem: bool) -> CResult<u32> {
        if in_elem {
            return err(
                "`map`, `zip_with` and `reduce` can't be nested inside another map on the GPU",
                e.span,
            );
        }
        match self.expr(e, env, in_elem)? {
            Val::Array(a) => Ok(a),
            Val::Scalar(_) => err("expected an array here", e.span),
        }
    }

    /// The value of a `{ let ...; expr }` block, by substitution.
    fn block_value(
        &mut self,
        b: &Block,
        env: &HashMap<String, Val>,
        in_elem: bool,
    ) -> CResult<GExpr> {
        let mut env = env.clone();
        let n = b.stmts.len();
        for (i, stmt) in b.stmts.iter().enumerate() {
            match &stmt.kind {
                StmtKind::Let {
                    name,
                    mutable: false,
                    value,
                    ..
                } => {
                    let v = self.expr(value, &env, in_elem)?;
                    env.insert(name.clone(), v);
                }
                StmtKind::Expr(e) if i + 1 == n => return self.scalar(e, &env, in_elem),
                _ => {
                    return err(
                        "inside pod[gpu], a block can only contain `let`s and a final value",
                        stmt.span,
                    )
                }
            }
        }
        err("this block has no value", b.span)
    }

    /// Compile a lambda's body with its parameters bound to `params`.
    fn lambda(
        &mut self,
        e: &Expr,
        params: Vec<GExpr>,
        env: &HashMap<String, Val>,
        what: &str,
    ) -> CResult<GExpr> {
        let ExprKind::Lambda(def) = &e.kind else {
            return err(
                format!("in pod[gpu], {what} needs a lambda here, like `(x) => x * 2.0`"),
                e.span,
            );
        };
        if def.params.len() != params.len() {
            return err(
                format!("{what}'s lambda takes {} parameter(s) here", params.len()),
                e.span,
            );
        }
        let mut env = env.clone();
        for (p, v) in def.params.iter().zip(params) {
            env.insert(p.name.clone(), Val::Scalar(v));
        }
        self.block_value(&def.body, &env, true)
    }

    fn call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        env: &HashMap<String, Val>,
        in_elem: bool,
        span: Span,
    ) -> CResult<Val> {
        let name = match &callee.kind {
            ExprKind::Var {
                res: Res::Builtin(b),
                ..
            } => *b,
            ExprKind::Var { name, .. } => {
                return err(
                    format!("pod[gpu] functions can't call other functions yet (`{name}`); write the computation inline"),
                    span,
                )
            }
            _ => return err("this call can't run on the GPU", span),
        };
        match name {
            "show" => err("`show` is not allowed in pod[gpu]: a GPU can't print", span),
            "map" => {
                let a = self.array(&args[0], env, in_elem)?;
                let body = self.lambda(&args[1], vec![GExpr::Elem(0)], env, "map")?;
                let out = self.new_array();
                self.gf.steps.push(Step::Map {
                    out,
                    inputs: vec![a],
                    body,
                    span,
                });
                Ok(Val::Array(out))
            }
            "zip_with" => {
                let a = self.array(&args[0], env, in_elem)?;
                let b = self.array(&args[1], env, in_elem)?;
                let body = self.lambda(
                    &args[2],
                    vec![GExpr::Elem(0), GExpr::Elem(1)],
                    env,
                    "zip_with",
                )?;
                let out = self.new_array();
                self.gf.steps.push(Step::Map {
                    out,
                    inputs: vec![a, b],
                    body,
                    span,
                });
                Ok(Val::Array(out))
            }
            "reduce" => {
                let a = self.array(&args[0], env, in_elem)?;
                let op = reduction_op(&args[1]).ok_or_else(|| {
                    FlockError::check(
                        "pod[gpu] can reduce with `+`, `*`, `max` or `min`, e.g. reduce(xs, (a, b) => a + b) or reduce(xs, max)",
                        args[1].span,
                    )
                })?;
                let slot = self.gf.n_reductions;
                self.gf.n_reductions += 1;
                self.gf.steps.push(Step::Reduce {
                    input: a,
                    op,
                    slot,
                    span,
                });
                Ok(Val::Scalar(GExpr::Reduced(slot)))
            }
            "f32" => {
                // f32(len(xs)): an array's length.
                if let ExprKind::Call { callee: c, args: a } = &args[0].kind {
                    if matches!(
                        &c.kind,
                        ExprKind::Var {
                            res: Res::Builtin("len"),
                            ..
                        }
                    ) {
                        // A length is a single number, so it's fine inside a map too.
                        if let ExprKind::Var { name, .. } = &a[0].kind {
                            if let Some(Val::Array(arr)) = env.get(name) {
                                return Ok(Val::Scalar(GExpr::Len(*arr)));
                            }
                        }
                        let arr = self.array(&a[0], env, in_elem)?;
                        return Ok(Val::Scalar(GExpr::Len(arr)));
                    }
                }
                // f32(2), f32(0.5), f32(-1): a constant.
                if let Some(x) = literal(&args[0]) {
                    return Ok(Val::Scalar(GExpr::Const(x)));
                }
                Ok(Val::Scalar(self.scalar(&args[0], env, in_elem)?))
            }
            "len" => err("use f32(len(xs)) for an array's length in pod[gpu]", span),
            "sqrt" | "exp" | "abs" | "pow" | "min" | "max" => {
                let mut gargs = Vec::new();
                for a in args {
                    gargs.push(self.scalar(a, env, in_elem)?);
                }
                Ok(Val::Scalar(GExpr::Call(name, gargs)))
            }
            other => err(format!("`{other}` isn't available in pod[gpu]"), span),
        }
    }
}

/// A number literal (`2`, `0.5`, `-1`) as an f32 constant.
fn literal(e: &Expr) -> Option<f32> {
    match &e.kind {
        ExprKind::Int(n) => Some(*n as f32),
        ExprKind::Float(x) => Some(*x as f32),
        ExprKind::Unary(UnOp::Neg, x) => literal(x).map(|v| -v),
        _ => None,
    }
}

/// `(a, b) => a + b`, `(a, b) => max(a, b)`, `max`, ... as a reduction.
fn reduction_op(f: &Expr) -> Option<RedOp> {
    match &f.kind {
        ExprKind::Var {
            res: Res::Builtin("max"),
            ..
        } => Some(RedOp::Max),
        ExprKind::Var {
            res: Res::Builtin("min"),
            ..
        } => Some(RedOp::Min),
        ExprKind::Lambda(def) if def.params.len() == 2 && def.body.stmts.len() == 1 => {
            let (a, b) = (&def.params[0].name, &def.params[1].name);
            let StmtKind::Expr(body) = &def.body.stmts[0].kind else {
                return None;
            };
            let is_ab = |x: &Expr, y: &Expr| {
                let n = |e: &Expr| match &e.kind {
                    ExprKind::Var { name, .. } => Some(name.clone()),
                    _ => None,
                };
                let (x, y) = (n(x), n(y));
                (x.as_ref() == Some(a) && y.as_ref() == Some(b))
                    || (x.as_ref() == Some(b) && y.as_ref() == Some(a))
            };
            match &body.kind {
                ExprKind::Binary(BinOp::Add, x, y) if is_ab(x, y) => Some(RedOp::Sum),
                ExprKind::Binary(BinOp::Mul, x, y) if is_ab(x, y) => Some(RedOp::Product),
                ExprKind::Call { callee, args } if args.len() == 2 && is_ab(&args[0], &args[1]) => {
                    match &callee.kind {
                        ExprKind::Var {
                            res: Res::Builtin("max"),
                            ..
                        } => Some(RedOp::Max),
                        ExprKind::Var {
                            res: Res::Builtin("min"),
                            ..
                        } => Some(RedOp::Min),
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Evaluate a scalar result on the CPU, from the scalars buffer.
pub fn eval_scalar(gf: &GpuFn, e: &GExpr, scalars: &[f32]) -> f32 {
    let b = |v: bool| if v { 1.0 } else { 0.0 };
    match e {
        GExpr::Const(x) => *x,
        GExpr::Bool(v) => b(*v),
        GExpr::Param(_) | GExpr::Reduced(_) | GExpr::Len(_) => {
            scalars[gf.scalar_index(e).expect("scalar") as usize]
        }
        GExpr::Elem(_) => f32::NAN,
        GExpr::Neg(x) => -eval_scalar(gf, x, scalars),
        GExpr::Not(x) => b(eval_scalar(gf, x, scalars) == 0.0),
        GExpr::Bin(op, x, y) => {
            let (x, y) = (eval_scalar(gf, x, scalars), eval_scalar(gf, y, scalars));
            match op {
                BinOp::Add => x + y,
                BinOp::Sub => x - y,
                BinOp::Mul => x * y,
                BinOp::Div => x / y,
                BinOp::Rem => x % y,
                BinOp::Eq => b(x == y),
                BinOp::NotEq => b(x != y),
                BinOp::Lt => b(x < y),
                BinOp::Le => b(x <= y),
                BinOp::Gt => b(x > y),
                BinOp::Ge => b(x >= y),
            }
        }
        GExpr::Logic(op, x, y) => {
            let (x, y) = (
                eval_scalar(gf, x, scalars) != 0.0,
                eval_scalar(gf, y, scalars) != 0.0,
            );
            b(match op {
                LogicOp::And => x && y,
                LogicOp::Or => x || y,
            })
        }
        GExpr::Call(name, args) => {
            let a: Vec<f32> = args.iter().map(|x| eval_scalar(gf, x, scalars)).collect();
            match *name {
                "sqrt" => a[0].sqrt(),
                "exp" => a[0].exp(),
                "abs" => a[0].abs(),
                "pow" => a[0].powf(a[1]),
                "min" => a[0].min(a[1]),
                _ => a[0].max(a[1]),
            }
        }
        GExpr::Select(c, t, o) => {
            if eval_scalar(gf, c, scalars) != 0.0 {
                eval_scalar(gf, t, scalars)
            } else {
                eval_scalar(gf, o, scalars)
            }
        }
    }
}
