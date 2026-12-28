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
//! shader code; [`device`] runs them with `wgpu`, reusing buffers from
//! `pool`.
//!
//! GPU code can call other functions declared with `fn` when they only
//! compute on single `f32` / `bool` values (see [`Helper`]). Each one becomes
//! a WGSL function that the kernels call.

pub mod device;
mod pool;
pub mod wgsl;

use std::collections::HashMap;

use std::sync::Arc;

use crate::ast::*;
use crate::builtins::Builtin;
use crate::error::{FlockError, Span};
use crate::types::Ty;

/// What the GPU compiler needs to know about the functions GPU code calls.
/// The checker implements it.
pub trait FnLookup {
    /// The function declared with `fn` in global slot `g`, with its checked
    /// parameter and return types. `None` for anything else.
    fn function(&self, g: u32) -> Option<(Arc<FnDef>, Vec<Ty>, Ty)>;
    /// If the function in slot `g` (called as `name`) has an effect (I/O or
    /// a result that changes between runs), the error to show.
    fn effect(&self, g: u32, name: &str) -> Option<String>;
}

/// No functions to call (for tests).
pub struct NoFns;

impl FnLookup for NoFns {
    fn function(&self, _: u32) -> Option<(Arc<FnDef>, Vec<Ty>, Ty)> {
        None
    }
    fn effect(&self, _: u32, _: &str) -> Option<String> {
        None
    }
}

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
    /// A value bound earlier in the same kernel (see `Let`).
    Local(u32),
    /// Only at the top of a step's body: compute `lets` in order (each can
    /// use the ones before it as `Local(i)`), then the value. Fusion binds a
    /// merged map's result here, so a value used twice is computed once.
    Let(Vec<GExpr>, Box<GExpr>),
    Neg(Box<GExpr>),
    Not(Box<GExpr>),
    Bin(BinOp, Box<GExpr>, Box<GExpr>),
    Logic(LogicOp, Box<GExpr>, Box<GExpr>),
    /// A math built-in: sqrt, exp, abs, pow, min, max.
    Call(&'static str, Vec<GExpr>),
    Select(Box<GExpr>, Box<GExpr>, Box<GExpr>),
    /// Only in a helper's body: the helper's parameter `n`.
    Arg(u32),
    /// A call to helper function `n` (an index into `GpuFn::helpers`).
    Helper(u32, Vec<GExpr>),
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

    /// This expression with every `Elem` and `Local` leaf replaced by what
    /// `f` returns for it (`None`: keep it).
    pub fn rewrite(&self, f: &dyn Fn(&GExpr) -> Option<GExpr>) -> GExpr {
        if let Some(e) = f(self) {
            return e;
        }
        let b = |e: &GExpr| Box::new(e.rewrite(f));
        match self {
            GExpr::Neg(a) => GExpr::Neg(b(a)),
            GExpr::Not(a) => GExpr::Not(b(a)),
            GExpr::Bin(op, x, y) => GExpr::Bin(*op, b(x), b(y)),
            GExpr::Logic(op, x, y) => GExpr::Logic(*op, b(x), b(y)),
            GExpr::Call(name, args) => {
                GExpr::Call(name, args.iter().map(|a| a.rewrite(f)).collect())
            }
            GExpr::Helper(h, args) => {
                GExpr::Helper(*h, args.iter().map(|a| a.rewrite(f)).collect())
            }
            GExpr::Select(c, x, y) => GExpr::Select(b(c), b(x), b(y)),
            GExpr::Let(lets, v) => GExpr::Let(lets.iter().map(|l| l.rewrite(f)).collect(), b(v)),
            other => other.clone(),
        }
    }

    /// The `Let` bindings and the value of a step's body.
    pub fn split_lets(&self) -> (&[GExpr], &GExpr) {
        match self {
            GExpr::Let(lets, v) => (lets, v),
            e => (&[], e),
        }
    }

    /// How many nodes this expression has (fusion keeps it linear).
    pub fn size(&self) -> usize {
        let mut n = 0;
        self.walk(&mut |_| n += 1);
        n
    }

    fn walk(&self, f: &mut dyn FnMut(&GExpr)) {
        f(self);
        match self {
            GExpr::Neg(a) | GExpr::Not(a) => a.walk(f),
            GExpr::Bin(_, a, b) | GExpr::Logic(_, a, b) => {
                a.walk(f);
                b.walk(f);
            }
            GExpr::Call(_, args) | GExpr::Helper(_, args) => args.iter().for_each(|a| a.walk(f)),
            GExpr::Select(c, a, b) => {
                c.walk(f);
                a.walk(f);
                b.walk(f);
            }
            GExpr::Let(lets, v) => {
                lets.iter().for_each(|l| l.walk(f));
                v.walk(f);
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

/// One kernel launch (a reduce may need several passes). `lines` are the
/// source lines of the `map`s / `zip_with`s / `reduce` it does: more than
/// one when they were fused into a single kernel.
#[derive(Debug, Clone)]
pub enum Step {
    /// `out[i] = body` for every element; `inputs[k]` is `Elem(k)`.
    Map {
        out: u32,
        inputs: Vec<u32>,
        body: GExpr,
        lines: Vec<usize>,
    },
    /// Combine `body` (computed for every element of the inputs) into
    /// reduction slot `slot`. A plain `reduce(xs, ...)` has one input and
    /// `body` = `Elem(0)`.
    Reduce {
        inputs: Vec<u32>,
        body: GExpr,
        op: RedOp,
        slot: u32,
        lines: Vec<usize>,
    },
}

impl Step {
    pub fn inputs(&self) -> &[u32] {
        match self {
            Step::Map { inputs, .. } | Step::Reduce { inputs, .. } => inputs,
        }
    }

    /// A reduce of one array as it is (no fused map).
    pub fn is_plain_reduce(&self) -> bool {
        matches!(self, Step::Reduce { inputs, body: GExpr::Elem(0), .. } if inputs.len() == 1)
    }

    fn lines(&self) -> &[usize] {
        match self {
            Step::Map { lines, .. } | Step::Reduce { lines, .. } => lines,
        }
    }
}

/// Where an array comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArraySource {
    /// The `n`-th array parameter.
    Param(u32),
    /// Produced by a map; it has as many elements as array `len_of`.
    Computed { len_of: u32 },
}

#[derive(Debug, Clone)]
pub enum GResult {
    Array(u32),
    Scalar(GExpr),
}

/// A scalar type a helper function takes or returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GTy {
    F32,
    Bool,
}

impl GTy {
    pub fn wgsl(self) -> &'static str {
        match self {
            GTy::F32 => "f32",
            GTy::Bool => "bool",
        }
    }
}

/// A function that GPU code calls, compiled to one WGSL function. It takes
/// and returns single `f32` / `bool` values, only computes, and isn't
/// recursive. Its body reads its parameters as `Arg(i)` and may call
/// helpers compiled before it.
#[derive(Debug, Clone)]
pub struct Helper {
    pub name: String,
    pub params: Vec<GTy>,
    pub ret: GTy,
    pub body: GExpr,
}

/// A function compiled for the GPU.
#[derive(Debug, Clone)]
pub struct GpuFn {
    pub name: String,
    /// For each parameter: `true` if it's an array.
    pub param_is_array: Vec<bool>,
    pub n_scalar_params: u32,
    /// Every array: parameters first, then map outputs (including ones
    /// fused away, which never exist on the GPU).
    pub arrays: Vec<ArraySource>,
    /// Groups of arrays that must have the same length (`zip_with`'s inputs).
    pub same_len: Vec<Vec<u32>>,
    pub n_reductions: u32,
    pub steps: Vec<Step>,
    pub result: GResult,
    /// The functions the kernels call, each a WGSL function.
    pub helpers: Vec<Helper>,
    /// The kernels on the GPU, once they've run.
    pub kernels: device::Kernels,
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
        if !self.helpers.is_empty() {
            let names: Vec<&str> = self.helpers.iter().map(|h| h.name.as_str()).collect();
            text.push_str(&format!(
                "  calls: {} (each one a GPU function)\n",
                names.join(", ")
            ));
        }
        for (i, s) in self.steps.iter().enumerate() {
            // A module's lines are stored shifted (see `modules::MODULE_LINE`).
            let lines: Vec<String> = s
                .lines()
                .iter()
                .map(|l| (l % crate::modules::MODULE_LINE).to_string())
                .collect();
            let at = if lines.len() == 1 {
                format!("line {}", lines[0])
            } else {
                format!("lines {}, fused into one kernel", lines.join(", "))
            };
            let ins: Vec<String> = s.inputs().iter().map(|a| format!("a{a}")).collect();
            match s {
                Step::Map { out, .. } => {
                    text.push_str(&format!(
                        "  kernel {}: map ({}) -> a{} ({at}), one GPU thread per element\n",
                        i + 1,
                        ins.join(", "),
                        out,
                    ));
                }
                Step::Reduce { op, slot, .. } => {
                    let what = if s.is_plain_reduce() {
                        format!("reduce {} of {}", op.name(), ins[0])
                    } else {
                        format!("map ({}) and reduce {}", ins.join(", "), op.name())
                    };
                    text.push_str(&format!(
                        "  kernel {}: {what} -> r{slot} ({at}), 256 elements per workgroup, repeated until one value is left\n",
                        i + 1,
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

struct Compiler<'a> {
    gf: GpuFn,
    fns: &'a dyn FnLookup,
    /// Helpers compiled so far: global slot -> index in `gf.helpers`.
    helper_ids: HashMap<u32, u32>,
    /// The functions being compiled, outermost first (the `pod[gpu]`
    /// function, then the helpers it's inside), to find recursion.
    calling: Vec<(u32, String)>,
}

type CResult<T> = Result<T, FlockError>;

fn err<T>(msg: impl Into<String>, span: Span) -> CResult<T> {
    Err(FlockError::check(msg, span))
}

/// Compile `def` (with its checked parameter and return types) for the GPU.
/// `fns` describes the functions it may call. Errors point at the part of
/// the function that can't run on a GPU.
pub fn compile(def: &FnDef, params: &[Ty], ret: &Ty, fns: &dyn FnLookup) -> CResult<GpuFn> {
    let name = def.name.clone().unwrap_or_default();
    let mut c = Compiler {
        fns,
        helper_ids: HashMap::new(),
        calling: vec![(def.global, name.clone())],
        gf: GpuFn {
            name: name.clone(),
            param_is_array: Vec::new(),
            n_scalar_params: 0,
            arrays: Vec::new(),
            same_len: Vec::new(),
            n_reductions: 0,
            steps: Vec::new(),
            result: GResult::Scalar(GExpr::Const(0.0)),
            helpers: Vec::new(),
            kernels: Default::default(),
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
            StmtKind::LetTuple { .. } => {
                return err(
                    "tuples aren't supported on the GPU: pod[gpu] functions work on f32 and [f32] values",
                    stmt.span,
                )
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
    fuse(&mut c.gf);
    Ok(c.gf)
}

/// Fuse kernels: a map whose result is used by exactly one later step (and
/// isn't the function's result) is computed inside that step instead of
/// being written to GPU memory and read back. Maps nobody uses are dropped.
/// `map(map(xs, f), g)` becomes one kernel, and so does `reduce(map(xs, f))`.
pub fn fuse(gf: &mut GpuFn) {
    loop {
        let mut uses = vec![0u32; gf.arrays.len()];
        for st in &gf.steps {
            for a in st.inputs() {
                uses[*a as usize] += 1;
            }
        }
        if let GResult::Array(a) = gf.result {
            uses[a as usize] += 1;
        }
        let result = match gf.result {
            GResult::Array(a) => Some(a),
            GResult::Scalar(_) => None,
        };
        let mut changed = false;
        for i in 0..gf.steps.len() {
            let Step::Map { out: a, .. } = &gf.steps[i] else {
                continue;
            };
            let a = *a;
            if result == Some(a) || uses[a as usize] > 1 {
                continue;
            }
            if uses[a as usize] == 0 {
                gf.steps.remove(i); // nobody uses it: drop it
                changed = true;
                break;
            }
            let j = gf.steps[i + 1..]
                .iter()
                .position(|st| st.inputs().contains(&a))
                .map(|k| k + i + 1)
                .expect("the step that uses it");
            if merge_into(&mut gf.steps, i, j, a) {
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
}

/// The most arrays one fused kernel reads. With its output and the scalars
/// that's 8 storage buffers, the least every GPU supports per kernel.
pub const MAX_FUSED_INPUTS: usize = 6;

/// Compute map step `i` (which makes array `a`) inside step `j`, its only
/// user. Returns false (and changes nothing) when the fused kernel would
/// read too many arrays.
fn merge_into(steps: &mut Vec<Step>, i: usize, j: usize, a: u32) -> bool {
    let Step::Map {
        inputs: p_inputs,
        body: p_body,
        lines: p_lines,
        ..
    } = &steps[i]
    else {
        return false;
    };
    let (c_inputs, c_body) = match &steps[j] {
        Step::Map { inputs, body, .. } | Step::Reduce { inputs, body, .. } => (inputs, body),
    };
    let mut merged: Vec<u32> = c_inputs.iter().copied().filter(|x| *x != a).collect();
    for x in p_inputs {
        if !merged.contains(x) {
            merged.push(*x);
        }
    }
    if merged.len() > MAX_FUSED_INPUTS {
        return false;
    }
    let index = |x: u32| GExpr::Elem(merged.iter().position(|m| *m == x).unwrap() as u32);
    // The producer's lets come first, then its value as one more let; the
    // consumer reads that let wherever it read the producer's array, so the
    // body grows by the producer's size once, however often it's read.
    let (p_lets, p_value) = p_body.split_lets();
    let (c_lets, c_value) = c_body.split_lets();
    let shift = p_lets.len() as u32 + 1;
    let from_p = |e: &GExpr| match e {
        GExpr::Elem(q) => Some(index(p_inputs[*q as usize])),
        _ => None,
    };
    let from_c = |e: &GExpr| match e {
        GExpr::Elem(k) if c_inputs[*k as usize] == a => Some(GExpr::Local(shift - 1)),
        GExpr::Elem(k) => Some(index(c_inputs[*k as usize])),
        GExpr::Local(l) => Some(GExpr::Local(l + shift)),
        _ => None,
    };
    let mut lets: Vec<GExpr> = p_lets.iter().map(|l| l.rewrite(&from_p)).collect();
    lets.push(p_value.rewrite(&from_p));
    lets.extend(c_lets.iter().map(|l| l.rewrite(&from_c)));
    let body = GExpr::Let(lets, Box::new(c_value.rewrite(&from_c)));
    let p_lines = p_lines.clone();
    match &mut steps[j] {
        Step::Map {
            inputs,
            body: b,
            lines,
            ..
        }
        | Step::Reduce {
            inputs,
            body: b,
            lines,
            ..
        } => {
            *inputs = merged;
            *b = body;
            lines.extend(p_lines);
            lines.sort_unstable();
            lines.dedup();
        }
    }
    steps.remove(i);
    true
}

impl Compiler<'_> {
    /// A new computed array, with as many elements as array `len_of`.
    fn new_array(&mut self, len_of: u32) -> u32 {
        self.gf.arrays.push(ArraySource::Computed { len_of });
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
            ExprKind::Interp(_) => err(
                "strings aren't supported on the GPU: pod[gpu] functions work on f32 and [f32] values",
                span,
            ),
            ExprKind::MapLit(_) => err(
                "maps aren't supported on the GPU: pod[gpu] functions work on f32 and [f32] values",
                span,
            ),
            ExprKind::Tuple(_) => err(
                "tuples aren't supported on the GPU: pod[gpu] functions work on f32 and [f32] values",
                span,
            ),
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
        // `map(xs, relu)`: a function declared with `fn`, called per element.
        if let ExprKind::Var {
            name,
            res: Res::Global(g),
        } = &e.kind
        {
            let h = self.helper(*g, name, e.span)?;
            let n = self.gf.helpers[h as usize].params.len();
            if n != params.len() {
                return err(
                    format!(
                        "{what}'s function takes {} parameter(s) here; `{name}` takes {n}",
                        params.len()
                    ),
                    e.span,
                );
            }
            return Ok(GExpr::Helper(h, params));
        }
        let ExprKind::Lambda(def) = &e.kind else {
            return err(
                format!("in pod[gpu], {what} needs a lambda or a function declared with `fn` here, like `(x) => x * 2.0`"),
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

    /// Compile the function in global slot `g` (called as `name` at `span`)
    /// as a helper, once, and return its index. It must only compute, take
    /// and return single `f32` / `bool` values, and not be recursive; its
    /// body follows the rules of a lambda inside a map.
    fn helper(&mut self, g: u32, name: &str, span: Span) -> CResult<u32> {
        if let Some(h) = self.helper_ids.get(&g) {
            return Ok(*h);
        }
        if let Some(pos) = self.calling.iter().position(|(s, _)| *s == g) {
            let mut chain: Vec<String> = self.calling[pos..]
                .iter()
                .map(|(_, n)| format!("`{n}`"))
                .collect();
            chain.push(format!("`{name}`"));
            let msg = if chain.len() == 2 {
                format!("`{name}` calls itself, and recursive functions can't run on the GPU")
            } else {
                format!(
                    "`{name}` is recursive ({}), and recursive functions can't run on the GPU",
                    chain.join(" calls ")
                )
            };
            return err(msg, span);
        }
        if let Some(msg) = self.fns.effect(g, name) {
            return err(msg, span);
        }
        let Some((def, params, ret)) = self.fns.function(g) else {
            return err(
                format!("`{name}` can't be called in pod[gpu]: GPU code can only call functions declared with `fn`"),
                span,
            );
        };
        if def.intrinsic {
            return err(format!("`{name}` isn't available in pod[gpu]"), span);
        }
        let gty = |t: &Ty| match t {
            Ty::F32 => Some(GTy::F32),
            Ty::Bool => Some(GTy::Bool),
            _ => None,
        };
        const RULE: &str =
            "functions called from GPU code take and return single `f32` or `bool` values";
        let mut ptys = Vec::new();
        for (p, t) in def.params.iter().zip(&params) {
            match gty(t) {
                Some(t) => ptys.push(t),
                None => {
                    return err(
                        format!(
                            "`{name}` can't be called in pod[gpu]: its parameter `{}` isn't an `f32` or a `bool` ({RULE})",
                            p.name
                        ),
                        span,
                    )
                }
            }
        }
        let Some(rty) = gty(&ret) else {
            return err(
                format!("`{name}` can't be called in pod[gpu]: it doesn't return an `f32` or a `bool` ({RULE})"),
                span,
            );
        };
        let mut env = HashMap::new();
        for (i, p) in def.params.iter().enumerate() {
            env.insert(p.name.clone(), Val::Scalar(GExpr::Arg(i as u32)));
        }
        self.calling.push((g, name.to_string()));
        let body = self.helper_body(&def, &env);
        self.calling.pop();
        let body = body.map_err(|mut e| {
            e.notes.push(format!(
                "`{name}` is called from pod[gpu] code at line {}",
                crate::modules::line_text(span)
            ));
            e
        })?;
        let h = self.gf.helpers.len() as u32;
        self.gf.helpers.push(Helper {
            name: name.to_string(),
            params: ptys,
            ret: rty,
            body,
        });
        self.helper_ids.insert(g, h);
        Ok(h)
    }

    /// A helper's body: `let`s, then `return value`.
    fn helper_body(&mut self, def: &FnDef, env: &HashMap<String, Val>) -> CResult<GExpr> {
        let mut env = env.clone();
        let n = def.body.stmts.len();
        for (i, stmt) in def.body.stmts.iter().enumerate() {
            match &stmt.kind {
                StmtKind::Let {
                    name,
                    mutable: false,
                    value,
                    ..
                } => {
                    let v = self.expr(value, &env, true)?;
                    env.insert(name.clone(), v);
                }
                StmtKind::Return(Some(e)) | StmtKind::Expr(e) if i + 1 == n => {
                    return self.scalar(e, &env, true)
                }
                StmtKind::Expr(e) => {
                    // Gives the `show` message when that's the problem.
                    self.expr(e, &env, true)?;
                    return err(
                        "a function called from pod[gpu] code is a list of `let`s and a final `return ...`",
                        stmt.span,
                    );
                }
                StmtKind::Let { mutable: true, .. } => {
                    return err(
                        "`var` isn't supported on the GPU; a function called from pod[gpu] code is a list of `let`s and a final `return ...`",
                        stmt.span,
                    )
                }
                StmtKind::While { .. } | StmtKind::For { .. } => {
                    return err("loops aren't supported on the GPU yet", stmt.span)
                }
                _ => {
                    return err(
                        "a function called from pod[gpu] code is a list of `let`s and a final `return ...`",
                        stmt.span,
                    )
                }
            }
        }
        err(
            "a function called from pod[gpu] code must end with `return ...`",
            def.span,
        )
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
            } => b.name(),
            ExprKind::Var {
                name,
                res: Res::Global(g),
            } => {
                let h = self.helper(*g, name, span)?;
                let mut gargs = Vec::new();
                for a in args {
                    gargs.push(self.scalar(a, env, in_elem)?);
                }
                return Ok(Val::Scalar(GExpr::Helper(h, gargs)));
            }
            ExprKind::Var { name, .. } => {
                return err(
                    format!("`{name}` can't be called in pod[gpu]: GPU code can only call functions declared with `fn`"),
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
                let out = self.new_array(a);
                self.gf.steps.push(Step::Map {
                    out,
                    inputs: vec![a],
                    body,
                    lines: vec![span.line],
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
                let out = self.new_array(a);
                self.gf.same_len.push(vec![a, b]);
                self.gf.steps.push(Step::Map {
                    out,
                    inputs: vec![a, b],
                    body,
                    lines: vec![span.line],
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
                    inputs: vec![a],
                    body: GExpr::Elem(0),
                    op,
                    slot,
                    lines: vec![span.line],
                });
                Ok(Val::Scalar(GExpr::Reduced(slot)))
            }
            "f32" => {
                // f32(len(xs)): an array's length.
                if let ExprKind::Call { callee: c, args: a } = &args[0].kind {
                    if matches!(
                        &c.kind,
                        ExprKind::Var {
                            res: Res::Builtin(Builtin::Len),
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
            res: Res::Builtin(Builtin::Max),
            ..
        } => Some(RedOp::Max),
        ExprKind::Var {
            res: Res::Builtin(Builtin::Min),
            ..
        } => Some(RedOp::Min),
        ExprKind::Lambda(def) => lambda_reduction_op(def),
        _ => None,
    }
}

/// A lambda `(a, b) => a + b`, `(a, b) => a * b`, `(a, b) => max(a, b)` or
/// `(a, b) => min(a, b)` (either argument order) as a reduction.
pub fn lambda_reduction_op(def: &FnDef) -> Option<RedOp> {
    if def.name.is_some() || def.params.len() != 2 || def.body.stmts.len() != 1 {
        return None;
    }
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
                    res: Res::Builtin(Builtin::Max),
                    ..
                } => Some(RedOp::Max),
                ExprKind::Var {
                    res: Res::Builtin(Builtin::Min),
                    ..
                } => Some(RedOp::Min),
                _ => None,
            }
        }
        _ => None,
    }
}

/// An f32 sum or product added up exactly the way the GPU kernel does it
/// (see `wgsl::reduce_kernel`), so inline and `pod[gpu]` give the same
/// result: each block of 256 elements (padded with the identity) is
/// combined in a tree, halving the stride from 128 down to 1; the
/// per-block results are reduced the same way, pass after pass, until one
/// is left. Adding in a tree also keeps the rounding error small: it grows
/// with log(n) rather than n, as it does when adding one by one.
pub fn tree_reduce_f32(xs: &[f32], op: RedOp) -> f32 {
    const WG: usize = wgsl::WORKGROUP as usize;
    let (identity, combine): (f32, fn(f32, f32) -> f32) = match op {
        RedOp::Sum => (0.0, |a, b| a + b),
        RedOp::Product => (1.0, |a, b| a * b),
        RedOp::Max => (f32::NEG_INFINITY, f32::max),
        RedOp::Min => (f32::INFINITY, f32::min),
    };
    let block = |chunk: &[f32]| {
        let mut t = [identity; WG];
        t[..chunk.len()].copy_from_slice(chunk);
        let mut s = WG / 2;
        while s > 0 {
            let (lo, hi) = t.split_at_mut(s);
            for (x, y) in lo.iter_mut().zip(&hi[..s]) {
                *x = combine(*x, *y);
            }
            s >>= 1;
        }
        t[0]
    };
    let mut partial: Vec<f32> = xs.chunks(WG).map(block).collect();
    while partial.len() > 1 {
        partial = partial.chunks(WG).map(block).collect();
    }
    partial.first().copied().unwrap_or(identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_reduce_f32_is_accurate_on_large_sums() {
        // Adding 4M values one by one in f32 drifts by ~1e-3 (issue #34);
        // the tree keeps it within f32 rounding of the exact f64 sum.
        let xs: Vec<f32> = (0..4_000_000u64)
            .map(|i| ((i * 7919) % 1000) as f32 / 10.0)
            .collect();
        let exact: f64 = xs.iter().map(|&x| x as f64).sum();
        let tree = tree_reduce_f32(&xs, RedOp::Sum) as f64;
        assert!(((tree - exact) / exact).abs() < 1e-6, "{tree} vs {exact}");
    }

    #[test]
    fn tree_reduce_f32_uses_the_gpu_grouping() {
        // In f32, 1e8 + 4 rounds back to 1e8. Like the GPU kernel, the
        // tree pairs element 0 with 2 and 1 with 3 first, so the two 4s
        // meet before they reach 1e8; one by one, both are lost.
        assert_eq!(
            tree_reduce_f32(&[1e8, 4.0, 0.0, 4.0], RedOp::Sum),
            1e8 + 8.0
        );
        assert_eq!(tree_reduce_f32(&[], RedOp::Sum), 0.0);
        assert_eq!(tree_reduce_f32(&[2.0, 3.0, 4.0], RedOp::Product), 24.0);
        assert_eq!(tree_reduce_f32(&[3.5], RedOp::Sum), 3.5);
    }
}
