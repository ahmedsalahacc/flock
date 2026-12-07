//! The checker: one pass over the program, before anything runs, that
//!
//! - type-checks every expression (with inference for `let` and lambdas),
//! - enforces the scoping rules (`let` is immutable, functions can't see
//!   top-level `var`s, lambdas capture values not variables),
//! - rejects values that are computed and then thrown away,
//! - resolves every variable to a numbered slot, so the interpreter never
//!   looks names up by string.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::ast::*;
use crate::error::{FlockError, Span};
use crate::types::*;

type CResult<T> = Result<T, FlockError>;

fn err<T>(msg: impl Into<String>, span: Span) -> CResult<T> {
    Err(FlockError::check(msg, span))
}

pub const BUILTINS: &[&str] = &[
    "show",
    "len",
    "map",
    "filter",
    "reduce",
    "fold",
    "push",
    "str",
    "int",
    "float",
    "abs",
    "sqrt",
    "exp",
    "pow",
    "min",
    "max",
    "type_of",
    "thread_id",
    "clock",
    "pod_id",
    "exit",
    "f32",
    "zip_with",
];

/// Built-ins that compute a new value and have no side effects.
const PURE_BUILTINS: &[&str] = &[
    "len", "map", "filter", "reduce", "fold", "push", "str", "int", "float", "abs", "sqrt", "exp",
    "pow", "min", "max", "type_of", "f32", "zip_with",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CtxKind {
    Top,
    Fn,
    Lambda,
}

#[derive(Clone, Debug)]
struct Local {
    slot: u32,
    ty: Ty,
    mutable: bool,
    captured: bool,
}

/// The variables of one function (or of the top level) being checked.
#[derive(Clone, Debug)]
struct Ctx {
    kind: CtxKind,
    name: Option<String>,
    scopes: Vec<HashMap<String, Local>>,
    next_slot: u32,
    captures: Vec<(u32, u32)>,
    ret: Ty,
    loop_depth: u32,
}

impl Ctx {
    fn new(kind: CtxKind, name: Option<String>, ret: Ty) -> Ctx {
        Ctx {
            kind,
            name,
            scopes: vec![HashMap::new()],
            next_slot: 0,
            captures: Vec::new(),
            ret,
            loop_depth: 0,
        }
    }

    fn alloc(&mut self) -> u32 {
        self.next_slot += 1;
        self.next_slot - 1
    }
}

#[derive(Clone, Debug)]
struct Global {
    slot: u32,
    ty: Ty,
    is_fn: bool,
}

/// What a successful check tells the runner.
pub struct CheckOutput {
    /// Global slot of `fn main`, if this program defines one.
    pub main: Option<u32>,
}

/// Checker state. Kept between REPL entries so earlier definitions stay visible.
#[derive(Clone)]
pub struct Checker {
    pub tt: TypeTable,
    globals: HashMap<String, Global>,
    pub global_count: u32,
    top_vars: HashSet<String>,
    struct_ids: HashMap<String, u32>,
    ctxs: Vec<Ctx>,
    repl: bool,
    /// Types asked for by `type_of(...)`, in order; turned into names after checking.
    type_of_types: Vec<Ty>,
    /// Signature of each named function, by its global slot.
    fn_sigs: HashMap<u32, Ty>,
    /// Next lambda number (lambdas are numbered in the order they're checked).
    next_lambda: u32,
    /// Discarded values whose type wasn't known yet (e.g. a call to a
    /// function that is checked later). Checked at the end of the program.
    deferred_unused: Vec<DeferredUnused>,
    /// Every checked function, by global slot (for compiling GPU functions).
    fn_defs: HashMap<u32, Arc<FnDef>>,
    /// `pod[gpu] f(...)` calls seen: (function slot, where).
    gpu_calls: Vec<(u32, Span)>,
    /// Every named function some `pod[...]` call runs (for `flock bench`).
    pod_fns: Vec<u32>,
    /// Functions compiled for the GPU, by global slot.
    gpu_fns: HashMap<u32, Arc<crate::gpu::GpuFn>>,
}

#[derive(Clone)]
struct DeferredUnused {
    ty: Ty,
    span: Span,
    /// The function whose body ends with this value, if any.
    fn_name: Option<String>,
    /// The function being called, if the value is a call's result.
    callee: Option<String>,
}

impl Checker {
    pub fn new(repl: bool) -> Checker {
        Checker {
            tt: TypeTable::default(),
            globals: HashMap::new(),
            global_count: 0,
            top_vars: HashSet::new(),
            struct_ids: HashMap::new(),
            ctxs: vec![Ctx::new(CtxKind::Top, None, Ty::Unit)],
            repl,
            type_of_types: Vec::new(),
            fn_sigs: HashMap::new(),
            next_lambda: 0,
            deferred_unused: Vec::new(),
            fn_defs: HashMap::new(),
            gpu_calls: Vec::new(),
            pod_fns: Vec::new(),
            gpu_fns: HashMap::new(),
        }
    }

    /// The exact type name for each `type_of(...)` call, e.g. `"[int]"` or
    /// "fn(int) -> bool". Computed after the whole program is checked, so
    /// types inferred later in the program are included.
    pub fn type_names(&self) -> Vec<Arc<str>> {
        self.type_of_types
            .iter()
            .map(|t| Arc::from(self.tt.show(t)))
            .collect()
    }

    /// Is `e` a call to the built-in `name` (not shadowed by a user definition)?
    fn is_builtin_call(&mut self, e: &Expr, name: &str) -> bool {
        let ExprKind::Call { callee, .. } = &e.kind else {
            return false;
        };
        let ExprKind::Var { name: n, .. } = &callee.kind else {
            return false;
        };
        n == name && self.is_builtin_name(name)
    }

    /// Does `name` refer to the built-in (no local or global shadows it)?
    fn is_builtin_name(&mut self, name: &str) -> bool {
        let ci = self.ctxs.len() - 1;
        self.lookup_local(ci, name).is_none() && !self.globals.contains_key(name)
    }

    /// `type_of(x)` becomes a `TypeOf` node holding the static type of `x`.
    fn check_type_of(&mut self, e: &mut Expr) -> CResult<Ty> {
        let span = e.span;
        let kind = std::mem::replace(&mut e.kind, ExprKind::Int(0));
        let ExprKind::Call { mut args, .. } = kind else {
            unreachable!()
        };
        if args.len() != 1 {
            return err(
                format!("`type_of` takes 1 argument, but {} were given", args.len()),
                span,
            );
        }
        let mut arg = args.pop().expect("one argument");
        let t = self.check_expr(&mut arg, None)?;
        self.type_of_types.push(t);
        e.kind = ExprKind::TypeOf {
            arg: Box::new(arg),
            id: self.type_of_types.len() as u32 - 1,
        };
        Ok(Ty::Str)
    }

    /// Every struct layout declared so far, by number.
    pub fn struct_layouts(&self) -> impl Iterator<Item = Arc<StructLayout>> + '_ {
        self.tt.structs.iter().map(|s| s.layout.clone())
    }

    /// Number of slots the top-level frame needs.
    pub fn top_slots(&self) -> u32 {
        self.ctxs[0].next_slot
    }

    pub fn check_program(&mut self, program: &mut Program) -> CResult<CheckOutput> {
        // 1. Structs: register names first so fields can refer to any struct.
        let mut new_structs = Vec::new();
        for stmt in &program.stmts {
            if let StmtKind::Struct(def) = &stmt.kind {
                if self.struct_ids.contains_key(&def.name) && !self.repl {
                    return err(format!("struct `{}` is declared twice", def.name), def.span);
                }
                if is_builtin_type(&def.name) {
                    return err(format!("`{}` is a built-in type name", def.name), def.span);
                }
                let id = self.tt.structs.len() as u32;
                self.tt.structs.push(StructInfo {
                    name: def.name.clone(),
                    fields: Vec::new(),
                    layout: Arc::new(StructLayout {
                        id,
                        name: def.name.clone(),
                        fields: def.fields.iter().map(|f| f.name.clone()).collect(),
                    }),
                });
                self.struct_ids.insert(def.name.clone(), id);
                new_structs.push((id, def));
            }
        }
        for (id, def) in new_structs {
            let mut fields = Vec::new();
            for f in &def.fields {
                fields.push((f.name.clone(), self.resolve_type(&f.ty)?));
            }
            self.tt.structs[id as usize].fields = fields;
        }

        // 2. Functions: compute every signature first so calls can come
        //    before definitions.
        let mut main = None;
        let mut seen = HashSet::new();
        for stmt in &mut program.stmts {
            if let StmtKind::Fn(def) = &mut stmt.kind {
                let def = Arc::get_mut(def).expect("unshared AST");
                let name = def.name.clone().unwrap_or_default();
                if !seen.insert(name.clone()) {
                    return err(format!("function `{name}` is declared twice"), def.span);
                }
                let mut params = Vec::new();
                for p in &def.params {
                    match &p.ty {
                        Some(t) => params.push(self.resolve_type(t)?),
                        None => {
                            return err(
                                format!(
                                    "parameter `{}` of `{name}` needs a type, e.g. `{}: int`",
                                    p.name, p.name
                                ),
                                p.span,
                            )
                        }
                    }
                }
                let ret = match &def.ret {
                    Some(t) => self.resolve_type(t)?,
                    None => self.tt.fresh(),
                };
                if name == "main" {
                    if !def.params.is_empty() {
                        return err("`main` must not take parameters", def.span);
                    }
                    main = Some(self.global_count);
                }
                def.global = self.global_count;
                let sig = Ty::Fn(params, Box::new(ret));
                self.fn_sigs.insert(self.global_count, sig.clone());
                self.globals.insert(
                    name,
                    Global {
                        slot: self.global_count,
                        ty: sig,
                        is_fn: true,
                    },
                );
                self.global_count += 1;
            }
        }

        // 3. Everything else, in order.
        for stmt in &mut program.stmts {
            self.check_stmt(stmt, true)?;
        }

        // 4. Values discarded before their type was known.
        for d in std::mem::take(&mut self.deferred_unused) {
            if let Ty::Var(_) = self.tt.resolve(&d.ty) {
                let _ = self.tt.unify(&d.ty, &Ty::Unit);
            }
            if self.tt.is_unit(&d.ty) {
                continue;
            }
            let msg = match (&d.fn_name, &d.callee) {
                (Some(f), _) => format!("`{f}` ends with a value but doesn't return it: functions need an explicit `return` (write `return` before this line)"),
                (None, Some(c)) => format!("the result of `{c}` ({}) is unused (use it, or discard it with `let _ = ...`)", self.show(&d.ty)),
                (None, None) => format!("this value ({}) is unused (use it, or discard it with `let _ = ...`)", self.show(&d.ty)),
            };
            return err(msg, d.span);
        }
        // 5. Functions run with pod[gpu]: compile them for the GPU now that
        //    every type is known.
        for stmt in &program.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                self.fn_defs.insert(def.global, def.clone());
            }
        }
        self.compile_gpu_calls()?;
        Ok(CheckOutput { main })
    }

    fn compile_gpu_calls(&mut self) -> CResult<()> {
        for (slot, span) in std::mem::take(&mut self.gpu_calls) {
            if self.gpu_fns.contains_key(&slot) {
                continue;
            }
            let def = self.fn_defs[&slot].clone();
            let Ty::Fn(params, ret) = self.tt.zonk(&self.fn_sigs[&slot]) else {
                unreachable!("functions have function types")
            };
            let gf = crate::gpu::compile(&def, &params, &ret).map_err(|mut e| {
                e.notes.push(format!(
                    "`{}` runs on the GPU because of `pod[gpu]` at line {}",
                    def.name.as_deref().unwrap_or("?"),
                    span.line
                ));
                e
            })?;
            self.gpu_fns.insert(slot, Arc::new(gf));
        }
        Ok(())
    }

    /// Functions compiled for the GPU, by global slot.
    pub fn gpu_fns(&self) -> HashMap<u32, Arc<crate::gpu::GpuFn>> {
        self.gpu_fns.clone()
    }

    /// For `flock bench`: every function a pod runs, compiled for the GPU
    /// where possible, and why the others can't run there (by name).
    pub fn gpu_candidates(
        &mut self,
    ) -> (
        HashMap<u32, Arc<crate::gpu::GpuFn>>,
        HashMap<String, String>,
    ) {
        let mut fns = self.gpu_fns.clone();
        let mut reasons = HashMap::new();
        for slot in self.pod_fns.clone() {
            if fns.contains_key(&slot) {
                continue;
            }
            let def = self.fn_defs[&slot].clone();
            let name = def.name.clone().unwrap_or_default();
            let Ty::Fn(params, ret) = self.tt.zonk(&self.fn_sigs[&slot]) else {
                continue;
            };
            match crate::gpu::compile(&def, &params, &ret) {
                Ok(gf) => {
                    fns.insert(slot, Arc::new(gf));
                }
                Err(e) => {
                    reasons.insert(name, format!("{} (line {})", e.message, e.span.line));
                }
            }
        }
        (fns, reasons)
    }

    // ---------- types ----------

    fn resolve_type(&mut self, t: &TypeExpr) -> CResult<Ty> {
        Ok(match &t.kind {
            TypeExprKind::Named(n) => match n.as_str() {
                "int" => Ty::Int,
                "float" => Ty::Float,
                "f32" => Ty::F32,
                "bool" => Ty::Bool,
                "str" => Ty::Str,
                "range" => Ty::Range,
                other => match self.struct_ids.get(other) {
                    Some(id) => Ty::Struct(*id),
                    None => {
                        let hint = match other {
                            "string" | "String" => " (did you mean `str`?)",
                            "i64" | "integer" => " (did you mean `int`?)",
                            "f64" | "double" => " (did you mean `float`?)",
                            "boolean" => " (did you mean `bool`?)",
                            _ => "",
                        };
                        return err(format!("unknown type `{other}`{hint}"), t.span);
                    }
                },
            },
            TypeExprKind::Generic(name, args) => match (name.as_str(), args.as_slice()) {
                ("Future", [inner]) => Ty::Future(Box::new(self.resolve_type(inner)?)),
                ("Future", _) => return err("`Future` takes one type, e.g. `Future[int]`", t.span),
                (other, _) => return err(format!("unknown type `{other}[...]`"), t.span),
            },
            TypeExprKind::Array(inner) => Ty::Array(Box::new(self.resolve_type(inner)?)),
            TypeExprKind::Fn(ps, r) => {
                let mut params = Vec::new();
                for p in ps {
                    params.push(self.resolve_type(p)?);
                }
                let ret = match r {
                    Some(r) => self.resolve_type(r)?,
                    None => Ty::Unit,
                };
                Ty::Fn(params, Box::new(ret))
            }
        })
    }

    fn show(&self, t: &Ty) -> String {
        self.tt.show(t)
    }

    /// The type with "a"/"an" in front: "an int", "a str", "a [float]".
    fn an(&self, t: &Ty) -> String {
        let s = self.show(t);
        let article = if s.starts_with(['a', 'e', 'i', 'o', 'u']) {
            "an"
        } else {
            "a"
        };
        format!("{article} {s}")
    }

    fn mismatch(&self, expected: &Ty, found: &Ty, span: Span) -> FlockError {
        let (mut e, f) = (self.show(expected), self.show(found));
        if let Some(k) = self.tt.allowed(expected) {
            if k != K_ANY {
                e = describe_kinds(k).to_string();
            }
        }
        let hint = match (e.as_str(), f.as_str()) {
            (_, f) if f.starts_with("Future[") => " (did you forget `await`?)",
            ("float", "int") => "",
            ("int", "float") => " (use int(x) to convert)",
            ("an int or a float", "f32") => {
                " (it was used with `/`, `sqrt` or `exp` before its type was known, which gives a float: annotate it, e.g. `(a: f32) => ...`)"
            }
            ("str", _) => " (use str(x) to convert)",
            _ => "",
        };
        FlockError::check(format!("expected {e}, found {f}{hint}"), span)
    }

    /// Check `e` and require its type to be `expected`. An int where a
    /// float is expected is converted automatically.
    fn check_against(&mut self, e: &mut Expr, expected: &Ty) -> CResult<()> {
        let t = self.check_expr(e, Some(expected))?;
        self.fit(e, &t, expected)
    }

    /// Make `e`, already checked as type `t`, fit where `expected` is needed.
    fn fit(&mut self, e: &mut Expr, t: &Ty, expected: &Ty) -> CResult<()> {
        let t = t.clone();
        if self.tt.resolve(expected) == Ty::Float && self.tt.resolve(&t) == Ty::Int {
            wrap_to_float(e);
            return Ok(());
        }
        // A number literal where an f32 is expected becomes an f32.
        if self.tt.resolve(expected) == Ty::F32 && is_number_literal(e) {
            wrap(e, ExprKind::ToF32);
            return Ok(());
        }
        if self.tt.unify(&t, expected).is_err() {
            return Err(self.mismatch(expected, &t, e.span));
        }
        Ok(())
    }

    /// Conditions must be bools: Flock has no "truthiness".
    fn check_cond(&mut self, e: &mut Expr, what: &str) -> CResult<()> {
        let t = self.check_expr(e, Some(&Ty::Bool))?;
        if self.tt.unify(&t, &Ty::Bool).is_err() {
            let hint = match self.tt.resolve(&t) {
                Ty::Int | Ty::Float => {
                    " (Flock has no truthiness: compare explicitly, e.g. `x != 0`)"
                }
                Ty::Str | Ty::Array(_) => " (Flock has no truthiness: e.g. `len(x) > 0`)",
                _ => "",
            };
            return err(
                format!("{what} must be a bool, found {}{hint}", self.show(&t)),
                e.span,
            );
        }
        Ok(())
    }

    // ---------- names ----------

    fn ctx(&mut self) -> &mut Ctx {
        self.ctxs.last_mut().expect("ctx")
    }

    fn at_top_scope(&self) -> bool {
        self.ctxs.len() == 1 && self.ctxs[0].scopes.len() == 1
    }

    fn declare_local(&mut self, name: &str, ty: Ty, mutable: bool) -> u32 {
        let ctx = self.ctx();
        let slot = ctx.alloc();
        ctx.scopes.last_mut().expect("scope").insert(
            name.to_string(),
            Local {
                slot,
                ty,
                mutable,
                captured: false,
            },
        );
        slot
    }

    /// Find `name` from the innermost context outwards. Lambdas capture
    /// variables of the contexts around them.
    fn lookup_local(&mut self, ci: usize, name: &str) -> Option<Local> {
        for scope in self.ctxs[ci].scopes.iter().rev() {
            if let Some(l) = scope.get(name) {
                return Some(l.clone());
            }
        }
        if self.ctxs[ci].kind == CtxKind::Lambda && ci > 0 {
            let outer = self.lookup_local(ci - 1, name)?;
            let ctx = &mut self.ctxs[ci];
            let dest = ctx.alloc();
            ctx.captures.push((outer.slot, dest));
            let local = Local {
                slot: dest,
                ty: outer.ty,
                mutable: false,
                captured: true,
            };
            ctx.scopes[0].insert(name.to_string(), local.clone());
            return Some(local);
        }
        None
    }

    /// Whether `name` would resolve to a local here (without capturing it).
    fn is_local(&self, name: &str) -> bool {
        let mut ci = self.ctxs.len() - 1;
        loop {
            if self.ctxs[ci].scopes.iter().any(|s| s.contains_key(name)) {
                return true;
            }
            if self.ctxs[ci].kind == CtxKind::Lambda && ci > 0 {
                ci -= 1;
            } else {
                return false;
            }
        }
    }

    fn lookup(&mut self, name: &str, span: Span) -> CResult<(Res, Ty, Option<Local>)> {
        let ci = self.ctxs.len() - 1;
        if let Some(l) = self.lookup_local(ci, name) {
            return Ok((Res::Local(l.slot), l.ty.clone(), Some(l)));
        }
        if let Some(g) = self.globals.get(name) {
            return Ok((Res::Global(g.slot), g.ty.clone(), None));
        }
        if let Some(b) = BUILTINS.iter().find(|b| **b == name) {
            return Ok((Res::Builtin(b), Ty::Unit, None));
        }
        if self.top_vars.contains(name) {
            return err(
                format!("`{name}` is a top-level `var`; functions can only see top-level `let` constants (pass it as an argument)"),
                span,
            );
        }
        if self.struct_ids.contains_key(name) {
            return err(
                format!("`{name}` is a struct; create one with `{name} {{ field: value, ... }}`"),
                span,
            );
        }
        err(format!("unknown name `{name}`"), span)
    }

    // ---------- statements ----------

    fn check_stmt(&mut self, stmt: &mut Stmt, discard: bool) -> CResult<()> {
        let span = stmt.span;
        match &mut stmt.kind {
            StmtKind::Let {
                name,
                mutable,
                ty,
                value,
                target,
            } => {
                let t = match ty {
                    Some(ann) => {
                        let t = self.resolve_type(ann)?;
                        self.check_against(value, &t)?;
                        t
                    }
                    None => self.check_expr(value, None)?,
                };
                if name == "_" {
                    *target = Res::Unresolved;
                    return Ok(());
                }
                if self.at_top_scope() && self.globals.get(name.as_str()).is_some_and(|g| g.is_fn) {
                    return err(
                        format!("`{name}` is already a function; a top-level `let`/`var` can't reuse its name"),
                        span,
                    );
                }
                if self.at_top_scope() {
                    if *mutable {
                        self.globals.retain(|n, g| n != name || g.is_fn);
                        self.top_vars.insert(name.clone());
                        *target = Res::Local(self.declare_local(name, t, true));
                    } else {
                        self.top_vars.remove(name.as_str());
                        self.ctxs[0].scopes[0].remove(name.as_str());
                        let slot = self.global_count;
                        self.global_count += 1;
                        self.globals.insert(
                            name.clone(),
                            Global {
                                slot,
                                ty: t,
                                is_fn: false,
                            },
                        );
                        *target = Res::Global(slot);
                    }
                } else {
                    *target = Res::Local(self.declare_local(name, t, *mutable));
                }
                Ok(())
            }
            StmtKind::Assign { target, value } => {
                let t = self.check_assign_target(target)?;
                self.check_against(value, &t)
            }
            StmtKind::Fn(def) => {
                let def = Arc::get_mut(def).expect("unshared AST");
                self.check_fn(def)
            }
            StmtKind::Struct(_) => Ok(()),
            StmtKind::Return(value) => {
                if self.ctx().kind == CtxKind::Top {
                    return err("`return` outside a function", span);
                }
                let ret = self.ctx().ret.clone();
                match value {
                    Some(e) => {
                        if self.tt.is_unit(&ret) {
                            let t = self.check_expr(e, None)?;
                            if !self.tt.is_unit(&t) {
                                let name = self.ctx().name.clone();
                                let what =
                                    name.map_or("this lambda".to_string(), |n| format!("`{n}`"));
                                return err(
                                    format!("{what} doesn't declare a return type, so it can't return {}", self.an(&t)),
                                    e.span,
                                );
                            }
                            Ok(())
                        } else {
                            self.check_against(e, &ret)
                        }
                    }
                    None => {
                        if self.tt.unify(&ret, &Ty::Unit).is_err() {
                            let r = self.an(&ret);
                            return err(format!("this function must return {r}"), span);
                        }
                        Ok(())
                    }
                }
            }
            StmtKind::Break | StmtKind::Continue => {
                if self.ctx().loop_depth == 0 {
                    let kw = if matches!(stmt.kind, StmtKind::Break) {
                        "break"
                    } else {
                        "continue"
                    };
                    return err(format!("`{kw}` outside a loop"), span);
                }
                Ok(())
            }
            StmtKind::While { cond, body } => {
                self.check_cond(cond, "a `while` condition")?;
                self.ctx().loop_depth += 1;
                let r = self.check_block(body, false, None, None);
                self.ctx().loop_depth -= 1;
                r.map(|_| ())
            }
            StmtKind::For {
                var,
                iter,
                body,
                slot,
            } => {
                let it = self.check_expr(iter, None)?;
                let elem = self.elem_of(&it, iter.span, "loop over")?;
                self.ctx().scopes.push(HashMap::new());
                *slot = self.declare_local(var, elem, false);
                self.ctx().loop_depth += 1;
                let r = self.check_block(body, false, None, None);
                self.ctx().loop_depth -= 1;
                self.ctx().scopes.pop();
                r.map(|_| ())
            }
            StmtKind::Expr(e) => {
                if !discard || (self.repl && self.at_top_scope()) {
                    self.check_expr(e, None).map(|_| ())
                } else {
                    self.check_discarded(e, None)
                }
            }
        }
    }

    /// An expression whose value nobody uses. That's only allowed for `()`.
    fn check_discarded(&mut self, e: &mut Expr, fn_name: Option<&str>) -> CResult<()> {
        match &mut e.kind {
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                self.check_cond(cond, "an `if` condition")?;
                self.check_block(then, false, None, fn_name)?;
                if let Some(o) = otherwise {
                    self.check_discarded(o, fn_name)?;
                }
                Ok(())
            }
            ExprKind::Block(b) => self.check_block(b, false, None, fn_name).map(|_| ()),
            _ => {
                let t = self.check_expr(e, None)?;
                if self.tt.is_unit(&t) {
                    return Ok(());
                }
                if let Ty::Var(_) = self.tt.resolve(&t) {
                    // E.g. a call to a function checked later: decide at the end.
                    let callee = match &e.kind {
                        ExprKind::Call { callee, .. } => match &callee.kind {
                            ExprKind::Var { name, .. } => Some(name.clone()),
                            _ => None,
                        },
                        _ => None,
                    };
                    self.deferred_unused.push(DeferredUnused {
                        ty: t,
                        span: e.span,
                        fn_name: fn_name.map(str::to_string),
                        callee,
                    });
                    return Ok(());
                }
                Err(self.unused_error(e, &t, fn_name))
            }
        }
    }

    fn unused_error(&self, e: &Expr, t: &Ty, fn_name: Option<&str>) -> FlockError {
        if let Some(name) = fn_name {
            return FlockError::check(
                format!("`{name}` ends with a value but doesn't return it: functions need an explicit `return` (write `return` before this line)"),
                e.span,
            );
        }
        if let ExprKind::Call { callee, args } = &e.kind {
            if let ExprKind::Var {
                name,
                res: Res::Builtin(_),
            } = &callee.kind
            {
                if PURE_BUILTINS.contains(&name.as_str()) {
                    let base = match args.first().map(|a| &a.kind) {
                        Some(ExprKind::Var { name: v, .. }) => Some(v.clone()),
                        _ => None,
                    };
                    let hint = match (name.as_str(), base) {
                        ("push", Some(v)) => format!(" (did you mean `{v} = push({v}, ...)`?)"),
                        ("map" | "filter", Some(v)) => format!(" (it doesn't change `{v}`; assign the result, e.g. `let result = {name}(...)`)"),
                        _ => " (assign it, or discard it with `let _ = ...`)".to_string(),
                    };
                    return FlockError::check(
                        format!("the result of `{name}` is unused: it returns a new {} and changes nothing{hint}", self.show(t)),
                        e.span,
                    );
                }
            }
        }
        if let ExprKind::Pod { kind, .. } = e.kind {
            return FlockError::check(
                format!(
                    "the result of this `pod[{}]` is never awaited; `await` it, or run it in the background with `let _ = pod[...] ...`",
                    kind.name()
                ),
                e.span,
            );
        }
        if let ExprKind::Unary(UnOp::Neg, _) = e.kind {
            return FlockError::check(
                "this value is unused. If this line continues the previous one, put the operator at the end of the previous line instead",
                e.span,
            );
        }
        FlockError::check(
            format!(
                "this value ({}) is unused (use it, or discard it with `let _ = ...`)",
                self.show(t)
            ),
            e.span,
        )
    }

    /// Type of the place being assigned to, after checking it's assignable.
    fn check_assign_target(&mut self, target: &mut Expr) -> CResult<Ty> {
        let span = target.span;
        match &mut target.kind {
            ExprKind::Var { name, res } => {
                let (r, t, local) = self.lookup(name, span)?;
                match local {
                    Some(l) if l.captured => err(
                        format!("cannot assign to `{name}` inside a lambda: lambdas capture values, not variables (return the new value instead)"),
                        span,
                    ),
                    Some(l) if !l.mutable => err(
                        format!("cannot assign to `{name}`: it was declared with `let` (use `var` to make it mutable)"),
                        span,
                    ),
                    Some(_) => {
                        *res = r;
                        Ok(t)
                    }
                    None => match r {
                        Res::Builtin(_) => err(format!("cannot assign to built-in function `{name}`"), span),
                        _ if self.globals.get(name.as_str()).is_some_and(|g| g.is_fn) => {
                            err(format!("cannot assign to `{name}`: it is a function"), span)
                        }
                        _ => err(
                            format!("cannot assign to `{name}`: it was declared with `let` (use `var` to make it mutable)"),
                            span,
                        ),
                    },
                }
            }
            ExprKind::Index { target, index } => {
                let t = self.check_assign_target(target)?;
                self.check_against(index, &Ty::Int)?;
                match self.tt.resolve(&t) {
                    Ty::Array(e) => Ok(*e),
                    Ty::Str => err(
                        "strings can't be changed in place (build a new string instead)",
                        span,
                    ),
                    other => err(
                        format!(
                            "can only assign to elements of an array, not {}",
                            self.an(&other)
                        ),
                        span,
                    ),
                }
            }
            ExprKind::Field {
                target,
                name,
                index,
            } => {
                let t = self.check_assign_target(target)?;
                let (i, ft) = self.field_of(&t, name, span)?;
                *index = i;
                Ok(ft)
            }
            _ => err("invalid assignment target", span),
        }
    }

    fn field_of(&self, t: &Ty, name: &str, span: Span) -> CResult<(u32, Ty)> {
        match self.tt.resolve(t) {
            Ty::Struct(id) => {
                let s = &self.tt.structs[id as usize];
                match s.fields.iter().position(|(n, _)| n == name) {
                    Some(i) => Ok((i as u32, s.fields[i].1.clone())),
                    None => {
                        let names: Vec<&str> = s.fields.iter().map(|(n, _)| n.as_str()).collect();
                        err(
                            format!("`{}` has no field `{name}` (fields: {})", s.name, names.join(", ")),
                            span,
                        )
                    }
                }
            }
            Ty::Var(_) => err(
                format!("can't tell what type this is, so `.{name}` can't be checked; add a type annotation"),
                span,
            ),
            other => err(format!("{} has no fields", self.an(&other)), span),
        }
    }

    /// Element type when looping over / mapping an array, string or range.
    fn elem_of(&mut self, t: &Ty, span: Span, what: &str) -> CResult<Ty> {
        match self.tt.resolve(t) {
            Ty::Array(e) => Ok(*e),
            Ty::Str => Ok(Ty::Str),
            Ty::Range => Ok(Ty::Int),
            Ty::Var(_) => {
                let e = self.tt.fresh();
                let arr = Ty::Array(Box::new(e.clone()));
                self.tt
                    .unify(t, &arr)
                    .map_err(|_| FlockError::check("expected an array", span))?;
                Ok(e)
            }
            other => err(
                format!(
                    "cannot {what} {} (use an array, range or string)",
                    self.an(&other)
                ),
                span,
            ),
        }
    }

    // ---------- blocks and functions ----------

    /// Check a block. If `used`, its value is the value of its last
    /// expression; otherwise every expression in it must be `()`.
    fn check_block(
        &mut self,
        block: &mut Block,
        used: bool,
        expected: Option<&Ty>,
        fn_name: Option<&str>,
    ) -> CResult<Ty> {
        self.ctx().scopes.push(HashMap::new());
        let r = self.check_block_inner(block, used, expected, fn_name);
        self.ctx().scopes.pop();
        // A block that always returns never produces a value, so it fits
        // whatever type is expected (like `if c { return 1 } else { x }`).
        if r.is_ok() && used && always_returns(block) {
            return Ok(self.tt.fresh());
        }
        r
    }

    fn check_block_inner(
        &mut self,
        block: &mut Block,
        used: bool,
        expected: Option<&Ty>,
        fn_name: Option<&str>,
    ) -> CResult<Ty> {
        let n = block.stmts.len();
        let mut ty = Ty::Unit;
        for (i, stmt) in block.stmts.iter_mut().enumerate() {
            let last = i + 1 == n;
            match &mut stmt.kind {
                StmtKind::Expr(e) if last && used => {
                    ty = self.check_expr(e, expected)?;
                }
                StmtKind::Expr(e) if last => {
                    self.check_discarded(e, fn_name)?;
                }
                _ => {
                    self.check_stmt(stmt, true)?;
                }
            }
        }
        Ok(ty)
    }

    fn check_fn(&mut self, def: &mut FnDef) -> CResult<()> {
        let name = def.name.clone().unwrap_or_default();
        let Some(Ty::Fn(params, ret)) = self.fn_sigs.get(&def.global).cloned() else {
            unreachable!("every function's signature is computed before its body")
        };
        let mut ctx = Ctx::new(CtxKind::Fn, Some(name.clone()), (*ret).clone());
        for (p, t) in def.params.iter().zip(params.iter()) {
            let slot = ctx.alloc();
            ctx.scopes[0].insert(
                p.name.clone(),
                Local {
                    slot,
                    ty: t.clone(),
                    mutable: false,
                    captured: false,
                },
            );
        }
        self.ctxs.push(ctx);
        let r = self.check_block(&mut def.body, false, None, Some(&name));
        let ctx = self.ctxs.pop().expect("ctx");
        r?;
        def.frame_size = ctx.next_slot;

        // No `return value` anywhere: the function returns ().
        if let Ty::Var(_) = self.tt.resolve(&ret) {
            let _ = self.tt.unify(&ret, &Ty::Unit);
        }
        if !self.tt.is_unit(&ret) && !always_returns(&def.body) {
            return err(
                format!(
                    "`{name}` must return {} on every path (add a `return` at the end)",
                    self.an(&ret)
                ),
                def.span,
            );
        }
        Ok(())
    }

    fn check_lambda(&mut self, def: &mut FnDef, expected: Option<&Ty>, span: Span) -> CResult<Ty> {
        let exp = expected.map(|e| self.tt.resolve(e));
        let (exp_params, exp_ret) = match exp {
            Some(Ty::Fn(ps, r)) => {
                if ps.len() != def.params.len() {
                    return err(
                        format!(
                            "this lambda takes {} parameter{}, but {} {} expected here",
                            def.params.len(),
                            plural(def.params.len()),
                            ps.len(),
                            if ps.len() == 1 { "is" } else { "are" }
                        ),
                        span,
                    );
                }
                (Some(ps), Some(*r))
            }
            _ => (None, None),
        };
        let mut params = Vec::new();
        for (i, p) in def.params.iter().enumerate() {
            let t = match (&p.ty, &exp_params) {
                (Some(ann), Some(ps)) => {
                    let t = self.resolve_type(ann)?;
                    if self.tt.unify(&t, &ps[i]).is_err() {
                        return Err(self.mismatch(&ps[i], &t, p.span));
                    }
                    t
                }
                (Some(ann), None) => self.resolve_type(ann)?,
                (None, Some(ps)) => ps[i].clone(),
                (None, None) => self.tt.fresh(),
            };
            params.push(t);
        }
        let ret = exp_ret.unwrap_or_else(|| self.tt.fresh());
        let mut ctx = Ctx::new(CtxKind::Lambda, None, ret.clone());
        for (p, t) in def.params.iter().zip(params.iter()) {
            let slot = ctx.alloc();
            ctx.scopes[0].insert(
                p.name.clone(),
                Local {
                    slot,
                    ty: t.clone(),
                    mutable: false,
                    captured: false,
                },
            );
        }
        self.ctxs.push(ctx);
        let r = self.check_lambda_body(def, &ret);
        let ctx = self.ctxs.pop().expect("ctx");
        r?;
        def.frame_size = ctx.next_slot;
        def.captures = ctx.captures;
        def.lambda_id = self.next_lambda;
        self.next_lambda += 1;
        Ok(Ty::Fn(params, Box::new(ret)))
    }

    fn check_lambda_body(&mut self, def: &mut FnDef, ret: &Ty) -> CResult<()> {
        let body_ty = self.check_block(&mut def.body, true, Some(ret), None)?;
        // A body ending in `return` (or a statement) has no value of its own.
        let ends_in_expr = matches!(
            def.body.stmts.last().map(|s| &s.kind),
            Some(StmtKind::Expr(_))
        );
        if !ends_in_expr && always_returns(&def.body) {
            return Ok(());
        }
        if self.tt.resolve(ret) == Ty::Float && self.tt.resolve(&body_ty) == Ty::Int {
            if let Some(Stmt {
                kind: StmtKind::Expr(e),
                ..
            }) = def.body.stmts.last_mut()
            {
                wrap_to_float(e);
                return Ok(());
            }
        }
        if self.tt.resolve(ret) == Ty::F32 {
            if let Some(e) = block_tail(&mut def.body) {
                if is_number_literal(e) {
                    wrap(e, ExprKind::ToF32);
                    return Ok(());
                }
            }
        }
        if self.tt.unify(&body_ty, ret).is_err() {
            return Err(self.mismatch(ret, &body_ty, def.span));
        }
        Ok(())
    }

    // ---------- expressions ----------

    fn check_expr(&mut self, e: &mut Expr, expected: Option<&Ty>) -> CResult<Ty> {
        if self.is_builtin_call(e, "type_of") {
            return self.check_type_of(e);
        }
        let span = e.span;
        match &mut e.kind {
            ExprKind::Int(_) => Ok(Ty::Int),
            ExprKind::Float(_) => Ok(Ty::Float),
            ExprKind::Bool(_) => Ok(Ty::Bool),
            ExprKind::Str(_) => Ok(Ty::Str),
            ExprKind::ToFloat(inner) => {
                self.check_expr(inner, None)?;
                Ok(Ty::Float)
            }
            ExprKind::PodWait(inner) => self.check_expr(inner, None),
            ExprKind::ToF32(inner) => {
                self.check_expr(inner, None)?;
                Ok(Ty::F32)
            }
            ExprKind::TypeOf { .. } => Ok(Ty::Str),
            ExprKind::Var { name, res } => {
                let (r, t, _) = self.lookup(name, span)?;
                *res = r;
                if let Res::Builtin(b) = r {
                    return self.builtin_value_type(b, expected, span);
                }
                Ok(t)
            }
            ExprKind::Array(items) => {
                let exp_elem = match expected.map(|t| self.tt.resolve(t)) {
                    Some(Ty::Array(el)) => Some(*el),
                    _ => None,
                };
                if let Some(el) = exp_elem {
                    for item in items.iter_mut() {
                        self.check_against(item, &el)?;
                    }
                    return Ok(Ty::Array(Box::new(el)));
                }
                if items.is_empty() {
                    return Ok(Ty::Array(Box::new(self.tt.fresh())));
                }
                let mut types = Vec::new();
                for item in items.iter_mut() {
                    types.push(self.check_expr(item, None)?);
                }
                // Mixing ints and floats gives a float array.
                let has_float = types.iter().any(|t| self.tt.resolve(t) == Ty::Float);
                let elem = if has_float {
                    Ty::Float
                } else {
                    types[0].clone()
                };
                for (item, t) in items.iter_mut().zip(types.iter()) {
                    if has_float && self.tt.resolve(t) == Ty::Int {
                        wrap_to_float(item);
                        continue;
                    }
                    if self.tt.unify(t, &elem).is_err() {
                        return err(
                            format!(
                                "all elements of an array must have the same type: expected {}, found {}",
                                self.show(&elem),
                                self.show(t)
                            ),
                            item.span,
                        );
                    }
                }
                Ok(Ty::Array(Box::new(elem)))
            }
            ExprKind::Unary(UnOp::Neg, inner) => {
                let t = self.check_expr(inner, None)?;
                self.tt.restrict(&t, K_NUM).map_err(|_| {
                    FlockError::check(format!("cannot negate {}", self.an(&t)), span)
                })?;
                Ok(t)
            }
            ExprKind::Unary(UnOp::Not, inner) => {
                self.check_against(inner, &Ty::Bool)?;
                Ok(Ty::Bool)
            }
            ExprKind::Binary(op, a, b) => {
                let op = *op;
                let mut ta = self.check_expr(a, None)?;
                let mut tb = self.check_expr(b, None)?;
                // `x * 2.0` with `x: f32`: the literal becomes an f32.
                if self.tt.resolve(&ta) == Ty::F32 && is_number_literal(b) {
                    wrap(b, ExprKind::ToF32);
                    tb = Ty::F32;
                } else if self.tt.resolve(&tb) == Ty::F32 && is_number_literal(a) {
                    wrap(a, ExprKind::ToF32);
                    ta = Ty::F32;
                }
                self.binary_type(op, &ta, &tb, span)
            }
            ExprKind::Logical(_, a, b) => {
                self.check_against(a, &Ty::Bool)?;
                self.check_against(b, &Ty::Bool)?;
                Ok(Ty::Bool)
            }
            ExprKind::Range(a, b) => {
                self.check_against(a, &Ty::Int)?;
                self.check_against(b, &Ty::Int)?;
                Ok(Ty::Range)
            }
            ExprKind::Index { target, index } => {
                let t = self.check_expr(target, None)?;
                self.check_against(index, &Ty::Int)?;
                match self.tt.resolve(&t) {
                    Ty::Array(el) => Ok(*el),
                    Ty::Str => Ok(Ty::Str),
                    Ty::Range => Ok(Ty::Int),
                    Ty::Var(_) => self.elem_of(&t, span, "index into"),
                    other => err(format!("cannot index into {}", self.an(&other)), span),
                }
            }
            ExprKind::Field {
                target,
                name,
                index,
            } => {
                let t = self.check_expr(target, None)?;
                let (i, ft) = self.field_of(&t, name, span)?;
                *index = i;
                Ok(ft)
            }
            ExprKind::StructLit {
                name,
                fields,
                positions,
                layout,
            } => {
                let Some(&id) = self.struct_ids.get(name.as_str()) else {
                    return err(format!("unknown struct `{name}`"), span);
                };
                let info = self.tt.structs[id as usize].clone();
                for (fname, _, fspan) in fields.iter() {
                    if !info.fields.iter().any(|(n, _)| n == fname) {
                        return err(format!("`{name}` has no field `{fname}`"), *fspan);
                    }
                }
                for (fname, _) in &info.fields {
                    if !fields.iter().any(|(n, _, _)| n == fname) {
                        return err(format!("missing field `{fname}` in `{name}`"), span);
                    }
                }
                // Fields are evaluated in the order written; `positions`
                // says where each one goes in the struct.
                positions.clear();
                for (fname, value, _) in fields.iter_mut() {
                    let pos = info
                        .fields
                        .iter()
                        .position(|(n, _)| n == fname)
                        .expect("checked");
                    self.check_against(value, &info.fields[pos].1)?;
                    positions.push(pos as u32);
                }
                *layout = Some(info.layout.clone());
                Ok(Ty::Struct(id))
            }
            ExprKind::Call { callee, args } => self.check_call(callee, args, expected, span),
            ExprKind::Pod { kind, callee, args } => {
                if let ExprKind::Var { name, .. } = &callee.kind {
                    if !self.is_local(name) {
                        if let Some(g) = self.globals.get(name.as_str()).filter(|g| g.is_fn) {
                            self.pod_fns.push(g.slot);
                        }
                    }
                }
                if *kind == PodKind::Gpu {
                    // The function itself is compiled for the GPU once the
                    // whole program is checked (see `compile_gpu_calls`).
                    if let ExprKind::Var { name, .. } = &callee.kind {
                        if self.is_local(name) {
                            return err(
                                format!("pod[gpu] runs a function declared with `fn`, but `{name}` here is a local variable{}", if self.globals.get(name.as_str()).is_some_and(|g| g.is_fn) { format!(" (it hides the function `{name}`; rename one of them)") } else { String::new() }),
                                callee.span,
                            );
                        }
                    }
                    let slot = match &callee.kind {
                        ExprKind::Var { name, .. } => self
                            .globals
                            .get(name.as_str())
                            .filter(|g| g.is_fn)
                            .map(|g| g.slot),
                        _ => None,
                    };
                    let Some(slot) = slot else {
                        return err(
                            "pod[gpu] runs a named function: write `pod[gpu] f(x)` where `f` is declared with `fn`",
                            callee.span,
                        );
                    };
                    self.gpu_calls.push((slot, span));
                }
                if *kind == PodKind::Isolated {
                    self.check_sendable_call(callee, args)?;
                }
                // `pod[thread] type_of(x)`: the exact type name is known now,
                // so compute it here and let the pod return it via `str`.
                if let ExprKind::Var { name, res } = &mut callee.kind {
                    if name == "type_of" && self.is_builtin_name("type_of") {
                        if args.len() != 1 {
                            return err(
                                format!(
                                    "`type_of` takes 1 argument, but {} were given",
                                    args.len()
                                ),
                                span,
                            );
                        }
                        let mut arg = args.pop().expect("one argument");
                        let t = self.check_expr(&mut arg, None)?;
                        self.type_of_types.push(t);
                        let arg_span = arg.span;
                        args.push(Expr {
                            kind: ExprKind::TypeOf {
                                arg: Box::new(arg),
                                id: self.type_of_types.len() as u32 - 1,
                            },
                            span: arg_span,
                        });
                        *name = "str".to_string();
                        *res = Res::Builtin("str");
                        return Ok(Ty::Future(Box::new(Ty::Str)));
                    }
                }
                let builtin = match &callee.kind {
                    ExprKind::Var { name, .. } => {
                        let name = name.clone();
                        self.is_builtin_name(&name)
                    }
                    _ => false,
                };
                let t = self.check_call_in(callee, args, None, span, true).map_err(|mut e| {
                    // Only calls of functions wait for future arguments.
                    if builtin && e.message.contains("Future[") {
                        e.notes.push(
                            "a pod waits for future arguments only when it calls a function: `await` the future first, or put the call in a function (`fn f(xs: [int]) -> [int] { return map(xs, ...) }`) and run `pod[...] f(future)`".into(),
                        );
                    }
                    e
                })?;
                Ok(Ty::Future(Box::new(t)))
            }
            ExprKind::Await { future, fallback } => {
                let t = self.check_expr(future, None)?;
                let value_ty = match self.tt.resolve(&t) {
                    Ty::Future(v) => *v,
                    Ty::Var(_) => {
                        let v = self.tt.fresh();
                        self.tt
                            .unify(&t, &Ty::Future(Box::new(v.clone())))
                            .map_err(|_| FlockError::check("`await` needs a future", span))?;
                        v
                    }
                    other => {
                        return err(
                            format!(
                                "`await` needs a future (the result of `pod[...]`), found {}",
                                self.an(&other)
                            ),
                            future.span,
                        )
                    }
                };
                if let Some(f) = fallback {
                    self.check_against(f, &value_ty)?;
                }
                Ok(value_ty)
            }
            ExprKind::Lambda(def) => {
                let def = Arc::get_mut(def).expect("unshared AST");
                self.check_lambda(def, expected, span)
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                self.check_cond(cond, "an `if` condition")?;
                let then_ty = self.check_block(then, true, expected, None)?;
                match otherwise {
                    None => {
                        if self.tt.unify(&then_ty, &Ty::Unit).is_err() {
                            return err(
                                "an `if` without `else` has no value when the condition is false; add an `else` branch",
                                span,
                            );
                        }
                        Ok(Ty::Unit)
                    }
                    Some(o) => {
                        let else_ty = self.check_expr(o, expected.or(Some(&then_ty)))?;
                        // Where an f32 is expected, number literals in either
                        // branch become f32s.
                        if expected.map(|t| self.tt.resolve(t)) == Some(Ty::F32) {
                            let then_ok = self.tt.resolve(&then_ty) == Ty::F32
                                || block_tail(then).is_some_and(|e| is_number_literal(e));
                            let else_tail = match &mut o.kind {
                                ExprKind::Block(b) => block_tail(b),
                                _ => Some(&mut **o),
                            };
                            let else_ok = self.tt.resolve(&else_ty) == Ty::F32
                                || else_tail.as_ref().is_some_and(|e| is_number_literal(e));
                            if then_ok && else_ok {
                                if self.tt.resolve(&then_ty) != Ty::F32 {
                                    wrap(block_tail(then).expect("tail"), ExprKind::ToF32);
                                }
                                if self.tt.resolve(&else_ty) != Ty::F32 {
                                    if let Some(e) = else_tail {
                                        wrap(e, ExprKind::ToF32);
                                    }
                                }
                                return Ok(Ty::F32);
                            }
                        }
                        // An int branch next to a float branch becomes a float.
                        match (self.tt.resolve(&then_ty), self.tt.resolve(&else_ty)) {
                            (Ty::Int, Ty::Float) => {
                                if let Some(Stmt {
                                    kind: StmtKind::Expr(last),
                                    ..
                                }) = then.stmts.last_mut()
                                {
                                    wrap_to_float(last);
                                    return Ok(Ty::Float);
                                }
                            }
                            (Ty::Float, Ty::Int) => {
                                wrap_to_float(o);
                                return Ok(Ty::Float);
                            }
                            // A number literal next to an f32 becomes an f32.
                            (Ty::Int | Ty::Float, Ty::F32) => {
                                if let Some(last) = block_tail(then) {
                                    if is_number_literal(last) {
                                        wrap(last, ExprKind::ToF32);
                                        return Ok(Ty::F32);
                                    }
                                }
                            }
                            (Ty::F32, Ty::Int | Ty::Float) => {
                                let tail = match &mut o.kind {
                                    ExprKind::Block(b) => block_tail(b),
                                    _ => Some(&mut **o),
                                };
                                if let Some(last) = tail {
                                    if is_number_literal(last) {
                                        wrap(last, ExprKind::ToF32);
                                        return Ok(Ty::F32);
                                    }
                                }
                            }
                            _ => {}
                        }
                        if self.tt.unify(&then_ty, &else_ty).is_err() {
                            return err(
                                format!(
                                    "the branches of this `if` have different types: {} and {}",
                                    self.show(&then_ty),
                                    self.show(&else_ty)
                                ),
                                span,
                            );
                        }
                        Ok(then_ty)
                    }
                }
            }
            ExprKind::Block(b) => self.check_block(b, true, expected, None),
        }
    }

    /// For `pod[isolated] f(args)` where `f` is a named function: its
    /// parameters and result must be sendable to another process, so they
    /// can't contain a future. (For lambdas and other values this is
    /// checked when the pod starts.)
    fn check_sendable_call(&mut self, callee: &Expr, args: &[Expr]) -> CResult<()> {
        let ExprKind::Var { name, .. } = &callee.kind else {
            return Ok(());
        };
        let Some(g) = self.globals.get(name.as_str()) else {
            return Ok(());
        };
        let Ty::Fn(params, ret) = self.tt.zonk(&g.ty) else {
            return Ok(());
        };
        for (p, a) in params.iter().zip(args) {
            if contains_future(p) {
                return err(
                    "a future can't be sent to an isolated pod; await it first and pass the value",
                    a.span,
                );
            }
        }
        if contains_future(&ret) {
            return err(
                format!("`{name}` returns a future, which can't come back from an isolated pod"),
                callee.span,
            );
        }
        Ok(())
    }

    fn check_call(
        &mut self,
        callee: &mut Expr,
        args: &mut [Expr],
        expected: Option<&Ty>,
        span: Span,
    ) -> CResult<Ty> {
        self.check_call_in(callee, args, expected, span, false)
    }

    fn check_call_in(
        &mut self,
        callee: &mut Expr,
        args: &mut [Expr],
        expected: Option<&Ty>,
        span: Span,
        pod: bool,
    ) -> CResult<Ty> {
        if let ExprKind::Var { name, res } = &mut callee.kind {
            let (r, t, _) = self.lookup(name, callee.span)?;
            *res = r;
            if let Res::Builtin(b) = r {
                return self.builtin_call(b, args, expected, span);
            }
            let what = format!("`{name}`");
            return self.call_type_in(&t, args, span, &what, pod);
        }
        let t = self.check_expr(callee, None)?;
        self.call_type_in(&t, args, span, "this function", pod)
    }

    /// `pod`: the call is `pod[...] f(args)`, where an argument can also be a
    /// future of what the function takes: the pod waits for it.
    fn call_type_in(
        &mut self,
        t: &Ty,
        args: &mut [Expr],
        span: Span,
        what: &str,
        pod: bool,
    ) -> CResult<Ty> {
        let ft = match self.tt.resolve(t) {
            Ty::Fn(ps, r) => Ty::Fn(ps, r),
            Ty::Var(_) => {
                let ps: Vec<Ty> = args.iter().map(|_| self.tt.fresh()).collect();
                let r = self.tt.fresh();
                let f = Ty::Fn(ps, Box::new(r));
                self.tt
                    .unify(t, &f)
                    .map_err(|_| FlockError::check("this is not a function", span))?;
                f
            }
            other => return err(format!("{} is not callable", self.an(&other)), span),
        };
        let Ty::Fn(ps, r) = ft else { unreachable!() };
        if ps.len() != args.len() {
            return err(
                format!(
                    "{what} takes {} argument{}, but {} {} given",
                    ps.len(),
                    plural(ps.len()),
                    args.len(),
                    if args.len() == 1 { "was" } else { "were" }
                ),
                span,
            );
        }
        for (a, p) in args.iter_mut().zip(ps.iter()) {
            if !pod {
                self.check_against(a, p)?;
                continue;
            }
            let t = self.check_expr(a, Some(p))?;
            match (self.tt.resolve(&t), self.tt.resolve(p)) {
                (Ty::Future(inner), param) if !matches!(param, Ty::Future(_) | Ty::Var(_)) => {
                    if self.tt.unify(&inner, p).is_err() {
                        let (want, found) = (self.show(p), self.show(&Ty::Future(inner)));
                        return err(
                            format!("expected {want} (or a Future[{want}], which the pod waits for), found {found}"),
                            a.span,
                        );
                    }
                    wrap(a, ExprKind::PodWait);
                }
                _ => self.fit(a, &t, p)?,
            }
        }
        Ok(*r)
    }

    fn binary_type(&mut self, op: BinOp, ta: &Ty, tb: &Ty, span: Span) -> CResult<Ty> {
        let ra = self.tt.resolve(ta);
        let rb = self.tt.resolve(tb);
        // f32 only mixes with f32 (number literals are converted before this).
        if (ra == Ty::F32) != (rb == Ty::F32)
            && matches!(ra, Ty::Int | Ty::Float | Ty::F32)
            && matches!(rb, Ty::Int | Ty::Float | Ty::F32)
        {
            let other = if ra == Ty::F32 { &rb } else { &ra };
            return err(
                format!(
                    "can't mix f32 and {} in `{}`: convert one side, e.g. f32(x) or float(x)",
                    self.show(other),
                    op.symbol()
                ),
                span,
            );
        }
        if ra == Ty::F32
            && rb == Ty::F32
            && !matches!(
                op,
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
            )
        {
            return Ok(Ty::F32);
        }
        let is_num = |t: &Ty| matches!(t, Ty::Int | Ty::Float | Ty::F32);
        let fail = |this: &Self| {
            let hint = if matches!(ra, Ty::Future(_)) || matches!(rb, Ty::Future(_)) {
                " (did you forget `await`?)"
            } else if ra == Ty::Str || rb == Ty::Str {
                " (use str(x) to turn a value into a string)"
            } else {
                ""
            };
            FlockError::check(
                format!(
                    "cannot apply `{}` to {} and {}{hint}",
                    op.symbol(),
                    this.show(&ra),
                    this.show(&rb)
                ),
                span,
            )
        };
        match op {
            BinOp::Eq | BinOp::NotEq => {
                if is_num(&ra) && is_num(&rb) {
                    return Ok(Ty::Bool);
                }
                if self.tt.unify(&ra, &rb).is_err() {
                    return err(
                        format!(
                            "comparing {} with {} is always {}",
                            self.an(&ra),
                            self.an(&rb),
                            op == BinOp::NotEq
                        ),
                        span,
                    );
                }
                Ok(Ty::Bool)
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                if is_num(&ra) && is_num(&rb) {
                    return Ok(Ty::Bool);
                }
                if self.tt.unify(&ra, &rb).is_err() || self.tt.restrict(&ra, K_ORD).is_err() {
                    return err(
                        format!(
                            "cannot compare {} and {} with `{}`",
                            self.show(&ra),
                            self.show(&rb),
                            op.symbol()
                        ),
                        span,
                    );
                }
                Ok(Ty::Bool)
            }
            _ => {
                let allowed = if op == BinOp::Add { K_ADD } else { K_NUM };
                // Two numbers: int with int stays int (except `/`), otherwise float.
                if is_num(&ra) && is_num(&rb) {
                    return Ok(if op == BinOp::Div || ra == Ty::Float || rb == Ty::Float {
                        Ty::Float
                    } else {
                        Ty::Int
                    });
                }
                // An unknown type next to a number becomes that number type.
                match (&ra, &rb) {
                    (Ty::Var(_), t) | (t, Ty::Var(_)) if is_num(t) => {
                        let (v, t) = if matches!(ra, Ty::Var(_)) {
                            (&ra, &rb)
                        } else {
                            (&rb, &ra)
                        };
                        self.tt.unify(v, t).map_err(|_| fail(self))?;
                        return Ok(if op == BinOp::Div && *t != Ty::F32 {
                            Ty::Float
                        } else {
                            t.clone()
                        });
                    }
                    _ => {}
                }
                // `/` of two unknown types gives a float, so they can't turn
                // out to be f32s later.
                let allowed = if op == BinOp::Div {
                    allowed & !K_F32
                } else {
                    allowed
                };
                if self.tt.unify(&ra, &rb).is_err() || self.tt.restrict(&ra, allowed).is_err() {
                    return Err(fail(self));
                }
                if op == BinOp::Div {
                    return Ok(Ty::Float);
                }
                Ok(ra)
            }
        }
    }

    // ---------- built-in functions ----------

    /// The type of a built-in used as a value, e.g. `reduce(xs, max)`.
    fn builtin_value_type(&mut self, name: &str, expected: Option<&Ty>, span: Span) -> CResult<Ty> {
        let f = |ps: Vec<Ty>, r: Ty| Ty::Fn(ps, Box::new(r));
        // Where a function of an f32 is expected (`map(xs, sqrt)` over
        // [f32]), `sqrt` and `exp` return an f32.
        let f32_param = match expected.map(|t| self.tt.resolve(t)) {
            Some(Ty::Fn(ps, _)) => ps.len() == 1 && self.tt.resolve(&ps[0]) == Ty::F32,
            _ => false,
        };
        Ok(match name {
            "abs" => {
                let v = self.tt.fresh_with(K_NUM);
                f(vec![v.clone()], v)
            }
            "sqrt" | "exp" if f32_param => f(vec![Ty::F32], Ty::F32),
            "sqrt" | "exp" => {
                // Otherwise they return a float, so they take ints and floats.
                let v = self.tt.fresh_with(K_INT | K_FLOAT);
                f(vec![v], Ty::Float)
            }
            "min" | "max" | "pow" => {
                let v = self.tt.fresh_with(K_NUM);
                f(vec![v.clone(), v.clone()], v)
            }
            "str" => {
                let v = self.tt.fresh();
                f(vec![v], Ty::Str)
            }
            "int" => {
                let v = self.tt.fresh_with(K_TO_INT);
                f(vec![v], Ty::Int)
            }
            "float" => {
                let v = self.tt.fresh_with(K_TO_FLOAT);
                f(vec![v], Ty::Float)
            }
            "f32" => {
                let v = self.tt.fresh_with(K_TO_FLOAT);
                f(vec![v], Ty::F32)
            }
            "len" => {
                let v = self.tt.fresh_with(K_ITER);
                f(vec![v], Ty::Int)
            }
            "thread_id" => f(vec![], Ty::Int),
            "clock" => f(vec![], Ty::Float),
            "pod_id" => f(vec![], Ty::Int),
            "exit" => f(vec![Ty::Int], Ty::Unit),
            other => {
                return err(
                    format!(
                    "`{other}` can only be called directly; wrap it in a lambda to pass it around"
                ),
                    span,
                )
            }
        })
    }

    fn builtin_call(
        &mut self,
        name: &str,
        args: &mut [Expr],
        expected: Option<&Ty>,
        span: Span,
    ) -> CResult<Ty> {
        // Where an [f32] is expected, `map` and `zip_with` lambdas produce
        // f32s, so their number literals become f32s.
        let f32_elems = match expected.map(|t| self.tt.resolve(t)) {
            Some(Ty::Array(el)) => self.tt.resolve(&el) == Ty::F32,
            _ => false,
        };
        let arity = |n: usize| -> CResult<()> {
            if args.len() == n {
                Ok(())
            } else {
                err(
                    format!(
                        "`{name}` takes {n} argument{}, but {} {} given",
                        plural(n),
                        args.len(),
                        if args.len() == 1 { "was" } else { "were" }
                    ),
                    span,
                )
            }
        };
        let fnty = |ps: Vec<Ty>, r: Ty| Ty::Fn(ps, Box::new(r));
        match name {
            "show" => {
                for a in args.iter_mut() {
                    self.check_expr(a, None)?;
                }
                Ok(Ty::Unit)
            }
            "thread_id" => {
                arity(0)?;
                Ok(Ty::Int)
            }
            "clock" => {
                arity(0)?;
                Ok(Ty::Float)
            }
            "pod_id" => {
                arity(0)?;
                Ok(Ty::Int)
            }
            "exit" => {
                arity(1)?;
                self.check_against(&mut args[0], &Ty::Int)?;
                Ok(Ty::Unit)
            }
            "len" => {
                arity(1)?;
                let t = self.check_expr(&mut args[0], None)?;
                if let Ty::Var(_) = self.tt.resolve(&t) {
                    // Could still be an array, a string or a range.
                    self.tt
                        .restrict(&t, K_ITER)
                        .map_err(|m| FlockError::check(format!("`len`: {m}"), args[0].span))?;
                } else {
                    self.elem_of(&t, args[0].span, "take the length of")?;
                }
                Ok(Ty::Int)
            }
            "map" => {
                arity(2)?;
                let t = self.check_expr(&mut args[0], None)?;
                let a = self.elem_of(&t, args[0].span, "map over")?;
                let b = if f32_elems { Ty::F32 } else { self.tt.fresh() };
                self.check_against(&mut args[1], &fnty(vec![a], b.clone()))?;
                Ok(Ty::Array(Box::new(b)))
            }
            "filter" => {
                arity(2)?;
                let t = self.check_expr(&mut args[0], None)?;
                let a = self.elem_of(&t, args[0].span, "filter")?;
                self.check_against(&mut args[1], &fnty(vec![a.clone()], Ty::Bool))?;
                Ok(Ty::Array(Box::new(a)))
            }
            "reduce" => {
                arity(2)?;
                let t = self.check_expr(&mut args[0], None)?;
                let a = self.elem_of(&t, args[0].span, "reduce")?;
                self.check_against(&mut args[1], &fnty(vec![a.clone(), a.clone()], a.clone()))?;
                Ok(a)
            }
            "fold" => {
                arity(3)?;
                let t = self.check_expr(&mut args[0], None)?;
                let a = self.elem_of(&t, args[0].span, "fold")?;
                let b = self.check_expr(&mut args[1], None)?;
                self.check_against(&mut args[2], &fnty(vec![b.clone(), a], b.clone()))?;
                Ok(b)
            }
            "push" => {
                arity(2)?;
                let t = self.check_expr(&mut args[0], None)?;
                let el = match self.tt.resolve(&t) {
                    Ty::Array(el) => *el,
                    Ty::Var(_) => self.elem_of(&t, args[0].span, "push onto")?,
                    other => {
                        return err(
                            format!("`push` needs an array, found {}", self.show(&other)),
                            args[0].span,
                        )
                    }
                };
                self.check_against(&mut args[1], &el)?;
                Ok(Ty::Array(Box::new(el)))
            }
            "str" => {
                arity(1)?;
                self.check_expr(&mut args[0], None)?;
                Ok(Ty::Str)
            }
            "int" | "float" | "f32" => {
                arity(1)?;
                let t = self.check_expr(&mut args[0], None)?;
                let allowed = if name == "int" { K_TO_INT } else { K_TO_FLOAT };
                if self.tt.restrict(&t, allowed).is_err() {
                    return err(
                        format!("cannot convert {} to {name}", self.an(&t)),
                        args[0].span,
                    );
                }
                Ok(match name {
                    "int" => Ty::Int,
                    "float" => Ty::Float,
                    _ => Ty::F32,
                })
            }
            "zip_with" => {
                arity(3)?;
                let t1 = self.check_expr(&mut args[0], None)?;
                let a = self.elem_of(&t1, args[0].span, "zip")?;
                let t2 = self.check_expr(&mut args[1], None)?;
                let b = self.elem_of(&t2, args[1].span, "zip")?;
                let c = if f32_elems { Ty::F32 } else { self.tt.fresh() };
                self.check_against(&mut args[2], &fnty(vec![a, b], c.clone()))?;
                Ok(Ty::Array(Box::new(c)))
            }
            "abs" | "sqrt" | "exp" => {
                arity(1)?;
                let t = self.check_expr(&mut args[0], None)?;
                // An argument of a type not known yet: `sqrt`/`exp` give a
                // float, so it can't turn out to be an f32 later.
                let allowed = if name != "abs" && matches!(self.tt.resolve(&t), Ty::Var(_)) {
                    K_INT | K_FLOAT
                } else {
                    K_NUM
                };
                self.tt
                    .restrict(&t, allowed)
                    .map_err(|m| FlockError::check(format!("`{name}`: {m}"), args[0].span))?;
                Ok(if name == "abs" || self.tt.resolve(&t) == Ty::F32 {
                    t
                } else {
                    Ty::Float
                })
            }
            "min" | "max" | "pow" => {
                arity(2)?;
                let negative_literal = matches!(
                    &args[1].kind,
                    ExprKind::Unary(UnOp::Neg, inner) if matches!(inner.kind, ExprKind::Int(n) if n > 0)
                );
                let ta = self.check_expr(&mut args[0], None)?;
                let tb = self.check_expr(&mut args[1], None)?;
                // With an f32, a number literal becomes an f32; other numbers don't mix.
                if self.tt.resolve(&ta) == Ty::F32 || self.tt.resolve(&tb) == Ty::F32 {
                    let types = [ta.clone(), tb.clone()];
                    for (t, a) in types.iter().zip(args.iter_mut()) {
                        if self.tt.resolve(t) != Ty::F32 {
                            if is_number_literal(a) {
                                wrap(a, ExprKind::ToF32);
                            } else {
                                return err(
                                    format!(
                                        "`{name}` can't mix f32 and {}: convert with f32(x)",
                                        self.show(t)
                                    ),
                                    a.span,
                                );
                            }
                        }
                    }
                    return Ok(Ty::F32);
                }
                for (t, a) in [(&ta, &args[0]), (&tb, &args[1])] {
                    self.tt
                        .restrict(t, K_NUM)
                        .map_err(|m| FlockError::check(format!("`{name}`: {m}"), a.span))?;
                }
                let (ra, rb) = (self.tt.resolve(&ta), self.tt.resolve(&tb));
                if ra == Ty::Float || rb == Ty::Float {
                    return Ok(Ty::Float);
                }
                if ra == Ty::Int && rb == Ty::Int {
                    if name == "pow" && negative_literal {
                        return err(
                            "a negative power of an int isn't a whole number; use floats, e.g. pow(2.0, -1)",
                            args[1].span,
                        );
                    }
                    return Ok(Ty::Int);
                }
                let _ = self.tt.unify(&ta, &tb);
                Ok(ta)
            }
            other => err(format!("unknown function `{other}`"), span),
        }
    }
}

fn contains_future(t: &Ty) -> bool {
    match t {
        Ty::Future(_) => true,
        Ty::Array(e) => contains_future(e),
        _ => false,
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn is_builtin_type(name: &str) -> bool {
    matches!(name, "int" | "float" | "bool" | "str" | "range")
}

/// The last expression of a block, if it ends with one.
fn block_tail(b: &mut Block) -> Option<&mut Expr> {
    match b.stmts.last_mut() {
        Some(Stmt {
            kind: StmtKind::Expr(e),
            ..
        }) => Some(e),
        _ => None,
    }
}

/// `3`, `2.5`, `-1`: a literal number, which can become an f32.
fn is_number_literal(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(_) | ExprKind::Float(_) => true,
        ExprKind::Unary(UnOp::Neg, x) => matches!(x.kind, ExprKind::Int(_) | ExprKind::Float(_)),
        _ => false,
    }
}

/// Replace `e` with `make(e)`, e.g. a conversion node around it.
fn wrap(e: &mut Expr, make: fn(Box<Expr>) -> ExprKind) {
    let span = e.span;
    let inner = std::mem::replace(
        e,
        Expr {
            kind: ExprKind::Int(0),
            span,
        },
    );
    *e = Expr {
        kind: make(Box::new(inner)),
        span,
    };
}

fn wrap_to_float(e: &mut Expr) {
    let span = e.span;
    let inner = std::mem::replace(
        e,
        Expr {
            kind: ExprKind::Int(0),
            span,
        },
    );
    *e = Expr {
        kind: ExprKind::ToFloat(Box::new(inner)),
        span,
    };
}

/// Does this block return a value on every path?
fn always_returns(block: &Block) -> bool {
    match block.stmts.last().map(|s| &s.kind) {
        Some(StmtKind::Return(_)) => true,
        Some(StmtKind::Expr(e)) => expr_always_returns(e),
        _ => false,
    }
}

fn expr_always_returns(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::If {
            then,
            otherwise: Some(o),
            ..
        } => always_returns(then) && expr_always_returns(o),
        ExprKind::Block(b) => always_returns(b),
        _ => false,
    }
}
