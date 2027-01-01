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
use crate::builtins::{Builtin, Extern};
use crate::error::{FlockError, Span};
use crate::types::*;

type CResult<T> = Result<T, FlockError>;

fn err<T>(msg: impl Into<String>, span: Span) -> CResult<T> {
    Err(FlockError::check(msg, span))
}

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

/// Names the prelude defines, visible in every module.
const PRELUDE_NAMES: &[&str] = &["Option", "Result"];

/// Checker state. Kept between REPL entries so earlier definitions stay visible.
/// What an imported name in a module stands for.
#[derive(Clone, Debug)]
enum Imported {
    /// `import std.math`: `math.x` means the module's `x`.
    Module(String),
    /// `import std.math.{pi}`: `pi` means `math.pi`.
    Item(String),
}

/// A module as a program imports it: `std.math` for the standard library,
/// `game/util` for a project module (whose key is `game.util`).
/// Why a call with an effect can't be in GPU code (design rule 9).
fn gpu_effect_message(what: &str, effect: crate::builtins::Effect) -> String {
    format!(
        "{what} is not allowed in pod[gpu]: it's {} ({}), and GPU code can only compute",
        effect.word(),
        match effect {
            crate::builtins::Effect::Io => "it reaches the outside world",
            _ => "it can give a different answer on each run",
        }
    )
}

/// The GPU compiler looks up the functions GPU code calls here.
impl crate::gpu::FnLookup for Checker {
    fn function(&self, g: u32) -> Option<(Arc<FnDef>, Vec<Ty>, Ty)> {
        let def = self.fn_defs.get(&g)?.clone();
        let Ty::Fn(params, ret) = self.tt.zonk(self.fn_sigs.get(&g)?) else {
            return None;
        };
        Some((def, params, *ret))
    }

    fn effect(&self, g: u32, name: &str) -> Option<String> {
        let (inner, effect, _) = self.effect_of(g, &mut HashSet::new())?;
        Some(gpu_effect_message(
            &format!("`{name}` (which calls {inner})"),
            effect,
        ))
    }
}

fn shown_module(key: &str) -> String {
    if key.starts_with("std.") {
        key.to_string()
    } else {
        key.replace('.', "/")
    }
}

impl Imported {
    /// The module key or stored name it stands for.
    fn target(&self) -> &str {
        match self {
            Imported::Module(k) | Imported::Item(k) => k,
        }
    }

    fn describe(&self) -> String {
        match self {
            Imported::Module(k) => format!("module `{}`", shown_module(k)),
            Imported::Item(q) => format!("`{q}`"),
        }
    }
}

#[derive(Clone)]
pub struct Checker {
    pub tt: TypeTable,
    /// The module whose statements are being checked (`None`: the main
    /// program). Its top-level names are stored as `module.name`.
    module: Option<String>,
    /// What each module exports (`pub` names, as written).
    module_pubs: HashMap<String, Vec<String>>,
    /// Each module's imports, by the name used for them.
    imports: HashMap<Option<String>, HashMap<String, Imported>>,
    globals: HashMap<String, Global>,
    pub global_count: u32,
    top_vars: HashSet<String>,
    struct_ids: HashMap<String, u32>,
    enum_ids: HashMap<String, u32>,
    /// Variant name -> every (enum id, variant index) with that name.
    variant_names: HashMap<String, Vec<(u32, u32)>>,
    /// Type parameters visible while resolving written types (`T` inside
    /// `fn first[T](...)`), innermost last.
    type_scope: Vec<(String, u32)>,
    /// Type parameters of each generic function, by global slot.
    fn_type_params: HashMap<u32, Vec<(String, u32)>>,
    /// A generic function's bounds (`T: num`), as allowed kinds, by
    /// position.
    fn_type_bounds: HashMap<u32, Vec<u16>>,
    ctxs: Vec<Ctx>,
    repl: bool,
    /// Checking a trial copy of a REPL line whose original is kept to go
    /// back to: function definitions in it are still shared with that
    /// original, so `own_def` copies them before changing them.
    trial: bool,
    /// Types asked for by `type_of(...)`, in order; turned into names after checking.
    type_of_types: Vec<Ty>,
    /// Entries of `type_of_types` added by the checker (see
    /// `add_zero_type`), not written as `type_of`.
    type_of_hidden: HashSet<usize>,
    /// Type parameters used as a map key or set value (`{K: int}`), and
    /// every instantiation of a type parameter (see `note_params`).
    key_params: HashSet<u32>,
    param_uses: Vec<(u32, Ty, Span)>,
    /// Where each `type_of` call is, for its error.
    type_of_spans: Vec<Span>,
    /// Map key types not known yet when they were met.
    key_checks: Vec<(Ty, Span)>,
    /// The types of the values a pod call sends, filled in by
    /// `call_type_in` (after waiting for futures), for the isolated check.
    pod_arg_types: Vec<Ty>,
    /// Signature of each named function, by its global slot.
    fn_sigs: HashMap<u32, Ty>,
    /// Next lambda number (lambdas are numbered in the order they're checked).
    next_lambda: u32,
    /// Discarded values whose type wasn't known yet (e.g. a call to a
    /// function that is checked later). Checked at the end of the program.
    deferred_unused: Vec<DeferredUnused>,
    /// Loops and built-ins over a value whose type wasn't known yet
    /// (`(x) => { for e in x { ... } }`): the element type is worked out
    /// once the program is checked (see `solve_pending_elems`).
    pending_elems: Vec<PendingElem>,
    /// New variables in patterns for a value whose type wasn't known yet
    /// (`(r) => match r { Err(Full) => ... }`): see `check_pending_binds`.
    pending_binds: Vec<PendingBind>,
    /// The type of each `{...}` in a string, checked for futures again at
    /// the end (see `no_future_in_string`).
    interp_checks: Vec<(Ty, Span)>,
    /// Every checked function, by global slot (for compiling GPU functions).
    fn_defs: HashMap<u32, Arc<FnDef>>,
    /// `pod[gpu] f(...)` calls seen: (function slot, where).
    gpu_calls: Vec<(u32, Span)>,
    /// The functions given to `shared.update` and `update_get`, for
    /// `check_updates`.
    updates: Vec<(ExprKind, Span)>,
    /// The `update` functions given to `game.run` and `run_steps`, for
    /// `check_recorded`.
    game_updates: Vec<(ExprKind, Span)>,
    /// Every named function some `pod[...]` call runs (for `flock bench` and
    /// `check_windows`), and where.
    pod_fns: Vec<(u32, Span)>,
    /// Functions compiled for the GPU, by global slot.
    gpu_fns: HashMap<u32, Arc<crate::gpu::GpuFn>>,
    /// The value before the dot of a method call (`xs` in `xs.len()`),
    /// already checked when the call was rewritten to `len(xs)`: its span
    /// and type. The call's first `check_expr` of it returns this type
    /// instead of checking it again.
    prechecked: Option<(Span, Ty)>,
    /// The method's name while the call just rewritten from method syntax
    /// is checked, so its argument count leaves out the value before the dot.
    method_arity: Option<String>,
    /// The call `method_statement` is checking: its span, and, once
    /// `method_call` has rewritten that call from method syntax, the type of
    /// the value before the dot. Only that one call fills it in, so a call
    /// elsewhere with the same span (`Session::run` can get any text) can't be
    /// mistaken for it.
    statement_call: Option<(Span, Option<Ty>)>,
}

/// See `Checker::pending_elems`.
#[derive(Clone)]
struct PendingElem {
    container: Ty,
    elem: Ty,
    span: Span,
    what: &'static str,
}

/// See `Checker::pending_binds`.
#[derive(Clone)]
struct PendingBind {
    name: String,
    ty: Ty,
    span: Span,
    /// The module the pattern is in.
    module: Option<String>,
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

/// Something that can't be sent to or from an isolated pod.
enum Unsendable {
    Future,
    Handle(Handle),
}

impl Unsendable {
    fn a(&self) -> &'static str {
        match self {
            Unsendable::Future => "a future",
            Unsendable::Handle(Handle::Mailbox) => "a mailbox",
            Unsendable::Handle(Handle::Shared) => "a `Shared`",
        }
    }

    /// What to do about it, for the end of an error message.
    fn instead(&self) -> &'static str {
        match self {
            Unsendable::Future => "; await it first and pass the value",
            Unsendable::Handle(_) => ": use `pod[thread]`",
        }
    }
}

impl Checker {
    pub fn new(repl: bool) -> Checker {
        Checker {
            tt: TypeTable::default(),
            globals: HashMap::new(),
            global_count: 0,
            top_vars: HashSet::new(),
            struct_ids: HashMap::new(),
            enum_ids: HashMap::new(),
            variant_names: HashMap::new(),
            type_scope: Vec::new(),
            fn_type_params: HashMap::new(),
            fn_type_bounds: HashMap::new(),
            ctxs: vec![Ctx::new(CtxKind::Top, None, Ty::Unit)],
            repl,
            trial: false,
            type_of_types: Vec::new(),
            type_of_hidden: HashSet::new(),
            key_params: HashSet::new(),
            param_uses: Vec::new(),
            type_of_spans: Vec::new(),
            key_checks: Vec::new(),
            module: None,
            module_pubs: HashMap::new(),
            imports: HashMap::new(),
            pod_arg_types: Vec::new(),
            fn_sigs: HashMap::new(),
            next_lambda: 0,
            deferred_unused: Vec::new(),
            pending_elems: Vec::new(),
            pending_binds: Vec::new(),
            interp_checks: Vec::new(),
            fn_defs: HashMap::new(),
            gpu_calls: Vec::new(),
            updates: Vec::new(),
            game_updates: Vec::new(),
            pod_fns: Vec::new(),
            gpu_fns: HashMap::new(),
            prechecked: None,
            method_arity: None,
            statement_call: None,
        }
        .with_prelude()
    }

    /// `Option` and `Result`, available in every program.
    fn with_prelude(mut self) -> Checker {
        const PRELUDE: &str =
            "enum Option[T] { Some(T), None }\nenum Result[T, E] { Ok(T), Err(E) }\n";
        let program =
            crate::parser::parse(crate::lexer::lex(PRELUDE).expect("prelude")).expect("prelude");
        let defs: Vec<&EnumDef> = program
            .stmts
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Enum(d) => Some(d),
                _ => None,
            })
            .collect();
        let ids: Vec<u32> = defs.iter().map(|d| self.declare_enum_name(d)).collect();
        for (d, id) in defs.iter().zip(ids) {
            self.define_enum(d, id).expect("prelude");
        }
        self
    }

    /// The `Option` enum's id.
    fn option_id(&self) -> u32 {
        self.enum_ids["Option"]
    }

    fn result_id(&self) -> u32 {
        self.enum_ids["Result"]
    }

    /// Register an enum's name (its variants come later, once every type
    /// name is known).
    fn declare_enum_name(&mut self, def: &EnumDef) -> u32 {
        let id = self.tt.enums.len() as u32;
        let params = def.params.iter().map(|p| self.tt.new_param(p)).collect();
        self.tt.enums.push(EnumInfo {
            name: def.name.clone(),
            params,
            variants: Vec::new(),
        });
        self.enum_ids.insert(def.name.clone(), id);
        id
    }

    /// The variants of enum `id`, with their types.
    fn define_enum(&mut self, def: &EnumDef, id: u32) -> CResult<()> {
        let scope: Vec<(String, u32)> = def
            .params
            .iter()
            .cloned()
            .zip(self.tt.enums[id as usize].params.iter().copied())
            .collect();
        let saved = std::mem::replace(&mut self.type_scope, scope);
        let r = self.define_variants(def, id);
        self.type_scope = saved;
        r
    }

    fn define_variants(&mut self, def: &EnumDef, id: u32) -> CResult<()> {
        let mut variants = Vec::new();
        for (i, v) in def.variants.iter().enumerate() {
            let (fields, names) = match &v.fields {
                VariantFields::Unit => (Vec::new(), None),
                VariantFields::Positional(ts) => {
                    let mut fields = Vec::new();
                    for t in ts {
                        fields.push(self.resolve_type(t)?);
                    }
                    (fields, None)
                }
                VariantFields::Named(fs) => {
                    let mut fields = Vec::new();
                    for f in fs {
                        fields.push(self.resolve_type(&f.ty)?);
                    }
                    (fields, Some(fs.iter().map(|f| f.name.clone()).collect()))
                }
            };
            let stored = self.global_name(&v.name);
            if self.struct_ids.contains_key(&stored) {
                return err(
                    format!(
                        "variant `{}` has the same name as a struct; rename one of them",
                        v.name
                    ),
                    v.span,
                );
            }
            // A function, built-in or top-level variable with this name
            // (declared earlier in the REPL) would hide the variant.
            let clash = if Builtin::from_name(&v.name).is_some() {
                Some("a built-in function")
            } else if self.globals.get(&stored).is_some_and(|g| g.is_fn) {
                Some("a function")
            } else if self.globals.contains_key(&stored) || self.top_vars.contains(&stored) {
                Some("a top-level variable")
            } else {
                None
            };
            if let Some(what) = clash {
                return err(
                    format!(
                        "variant `{}` has the same name as {what}; rename one of them",
                        v.name
                    ),
                    v.span,
                );
            }
            let layout = Arc::new(VariantLayout {
                enum_id: id,
                enum_name: def.name.clone(),
                index: i as u32,
                name: v.name.clone(),
                field_names: names,
                arity: fields.len() as u32,
            });
            self.variant_names
                .entry(v.name.clone())
                .or_default()
                .push((id, i as u32));
            variants.push(VariantInfo {
                name: v.name.clone(),
                fields,
                layout,
            });
        }
        self.tt.enums[id as usize].variants = variants;
        Ok(())
    }

    /// Every enum variant layout, for rebuilding values sent between processes.
    pub fn variant_layouts(&self) -> Vec<Arc<VariantLayout>> {
        self.tt
            .enums
            .iter()
            .flat_map(|e| e.variants.iter().map(|v| v.layout.clone()))
            .collect()
    }

    /// The variant a bare name like `Circle` refers to, if any. Two enums
    /// with a variant of that name: an error asking for `Enum.Variant`.
    /// Only variants the current module can see count (`visible_variants`).
    fn variant_by_name(
        &self,
        name: &str,
        like: Option<&Ty>,
        span: Span,
    ) -> CResult<Option<(u32, u32)>> {
        self.one_variant(name, name, self.visible_variants(name), like, span)
    }

    /// The only one of `found`, the variants that `written` can mean. If
    /// there are several, the one of `like`, the type of the value a pattern
    /// is for. An error if that's not known either.
    fn one_variant(
        &self,
        written: &str,
        name: &str,
        found: Vec<(u32, u32)>,
        like: Option<&Ty>,
        span: Span,
    ) -> CResult<Option<(u32, u32)>> {
        if found.len() <= 1 {
            return Ok(found.first().copied());
        }
        match like.map(|t| self.tt.resolve(t)) {
            None | Some(Ty::Var(_)) => {}
            // If it's none of them, any will do: the pattern doesn't fit.
            Some(t) => {
                let fits = |(e, _): &&(u32, u32)| matches!(t, Ty::Enum(id, _) if id == *e);
                return Ok(found.iter().find(fits).or(found.first()).copied());
            }
        }
        let names: Vec<String> = found
            .iter()
            .map(|(e, _)| match self.how_to_write(*e, name) {
                Some(w) => format!("`{w}`"),
                None => format!("`{}.{name}`", self.tt.enums[*e as usize].name),
            })
            .collect();
        err(
            format!(
                "`{written}` is a variant of more than one enum: write {}",
                names.join(" or ")
            ),
            span,
        )
    }

    /// The error for a pattern `name`, which isn't a variant here, if the
    /// matched type `t` is another module's enum that has it.
    fn hidden_variant(&self, name: &str, t: &Ty) -> Option<String> {
        let Ty::Enum(e, _) = self.tt.resolve(t) else {
            return None;
        };
        let info = &self.tt.enums[e as usize];
        info.variants.iter().find(|v| v.name == name)?;
        let hint = match self.how_to_write(e, name) {
            Some(w) => format!(": write `{w}`"),
            None => ": a variable needs another name".into(),
        };
        Some(format!("`{name}` is a variant of `{}`{hint}", info.name))
    }

    /// How code in this module writes the variant `name` of enum `e` when the
    /// bare name isn't enough. `None` if it can't: the enum is private, or
    /// its module isn't imported.
    fn how_to_write(&self, e: u32, name: &str) -> Option<String> {
        let stored = &self.tt.enums[e as usize].name;
        let (module, short) = match stored.rsplit_once('.') {
            Some((module, short)) => (Some(module), short),
            None => (None, stored.as_str()),
        };
        if self.enum_visible(e) {
            return Some(format!("{short}.{name}"));
        }
        let imports = self.imports.get(&self.module)?;
        let alias = imports.iter().find_map(|(alias, i)| match i {
            Imported::Module(key) if Some(key.as_str()) == module => Some(alias),
            _ => None,
        })?;
        let found = self.module_variants(alias, name);
        found.iter().find(|(id, _)| *id == e)?;
        Some(match found.len() {
            1 => format!("{alias}.{name}"),
            _ => format!("{alias}.{short}.{name}"),
        })
    }

    /// The variants named `name` that code in the current module can use by
    /// that bare name: those of its own enums, of enums it imported with
    /// `.{Enum}`, and the prelude's. (Another module's are written
    /// `module.Variant` or `module.Enum.Variant`.)
    fn visible_variants(&self, name: &str) -> Vec<(u32, u32)> {
        let Some(all) = self.variant_names.get(name) else {
            return Vec::new();
        };
        all.iter()
            .copied()
            .filter(|(e, _)| self.enum_visible(*e))
            .collect()
    }

    fn enum_visible(&self, e: u32) -> bool {
        let stored = &self.tt.enums[e as usize].name;
        if PRELUDE_NAMES.contains(&stored.as_str()) {
            return true;
        }
        let module = stored.rfind('.').map(|i| &stored[..i]);
        module == self.module.as_deref()
            || self.imports.get(&self.module).is_some_and(|i| {
                i.values()
                    .any(|imp| matches!(imp, Imported::Item(q) if q == stored))
            })
    }

    /// Is `q` a top-level name (function, global, struct or enum)?
    fn defined(&self, q: &str) -> bool {
        self.globals.contains_key(q)
            || self.struct_ids.contains_key(q)
            || self.enum_ids.contains_key(q)
    }

    /// The stored name of top-level `name` as seen from the current module:
    /// the module's own `module.name`, an imported `.{name}`, or `name`.
    ///
    /// Inside a module, the main program's own top-level names aren't
    /// visible: a name the module doesn't define or import is a built-in,
    /// a prelude name (`Option`, `Result`), or unknown. (Its stored name is
    /// then `module.name`, which isn't defined, so lookups fail.)
    fn global_name(&self, name: &str) -> String {
        // A dotted name is one already resolved to its stored form (a
        // program can't write one as a plain name: `a.b` is a field or
        // module access). Prefixing it with this module's key could make
        // another module's name look like one of ours.
        if name.contains('.') {
            return name.to_string();
        }
        if let Some(m) = &self.module {
            let q = format!("{m}.{name}");
            if self.defined(&q) {
                return q;
            }
            if let Some(Imported::Item(q)) =
                self.imports.get(&self.module).and_then(|i| i.get(name))
            {
                return q.clone();
            }
            if self.is_main_name(name) {
                return q;
            }
            return name.to_string();
        }
        if let Some(Imported::Item(q)) = self.imports.get(&self.module).and_then(|i| i.get(name)) {
            return q.clone();
        }
        name.to_string()
    }

    /// Is `name` a top-level definition of the main program? (Modules'
    /// names are stored as `module.name`; the prelude's are shared.)
    fn is_main_name(&self, name: &str) -> bool {
        !name.contains('.') && !PRELUDE_NAMES.contains(&name) && self.defined(name)
    }

    /// `name` as stored when the current module defines it: `module.name`
    /// in a module, `name` in the main program.
    fn own_name(&self, name: &str) -> String {
        match &self.module {
            Some(m) => format!("{m}.{name}"),
            None => name.to_string(),
        }
    }

    /// `alias.name` where `alias` is an imported module: the stored name,
    /// after checking that the module exports it. `None` if `alias` isn't a
    /// module here.
    fn module_member(&self, alias: &str, name: &str, span: Span) -> CResult<Option<String>> {
        let Some(Imported::Module(key)) = self.imports.get(&self.module).and_then(|i| i.get(alias))
        else {
            return Ok(None);
        };
        let q = format!("{key}.{name}");
        if !self
            .module_pubs
            .get(key)
            .is_some_and(|p| p.iter().any(|n| n == name))
        {
            return if self.defined(&q) {
                err(
                    format!(
                        "`{name}` in module `{}` isn't public: mark it `pub` there to use it here",
                        shown_module(key)
                    ),
                    span,
                )
            } else {
                err(
                    format!("module `{}` has no `{name}`", shown_module(key)),
                    span,
                )
            };
        }
        Ok(Some(q))
    }

    /// Is `alias` an imported module here?
    fn is_module_alias(&self, alias: &str) -> bool {
        matches!(
            self.imports.get(&self.module).and_then(|i| i.get(alias)),
            Some(Imported::Module(_))
        )
    }

    /// `alias.Variant` where `alias` is an imported module with a public
    /// enum that has that variant. If several have it, the one of `like`,
    /// the type of the value a pattern is for; otherwise that's an error.
    fn module_variant(
        &self,
        alias: &str,
        name: &str,
        like: Option<&Ty>,
        span: Span,
    ) -> CResult<Option<(u32, u32)>> {
        let written = format!("{alias}.{name}");
        self.one_variant(
            &written,
            name,
            self.module_variants(alias, name),
            like,
            span,
        )
    }

    fn module_variants(&self, alias: &str, name: &str) -> Vec<(u32, u32)> {
        let Some(Imported::Module(key)) = self.imports.get(&self.module).and_then(|i| i.get(alias))
        else {
            return Vec::new();
        };
        let (Some(pubs), Some(all)) = (self.module_pubs.get(key), self.variant_names.get(name))
        else {
            return Vec::new();
        };
        all.iter()
            .copied()
            .filter(|(e, _)| {
                let enum_name = &self.tt.enums[*e as usize].name;
                enum_name
                    .strip_prefix(key.as_str())
                    .and_then(|n| n.strip_prefix('.'))
                    .is_some_and(|n| pubs.iter().any(|p| p == n))
            })
            .collect()
    }

    /// A type or struct name as written: `Point`, or `geo.Point` from an
    /// imported module. Returns the stored name.
    ///
    /// A written `a.B` is only ever a module's `B` through an import named
    /// `a`: otherwise it names nothing here (the empty name), whatever
    /// another module's stored names look like.
    fn type_name(&self, name: &str, span: Span) -> CResult<String> {
        if let Some((alias, rest)) = name.split_once('.') {
            if let Some(q) = self.module_member(alias, rest, span)? {
                return Ok(q);
            }
            return Ok(String::new());
        }
        Ok(self.global_name(name))
    }

    /// Track module markers and imports at statement `stmt` of a pass.
    fn enter(&mut self, stmt: &Stmt) -> CResult<()> {
        match &stmt.kind {
            StmtKind::Module { key, pubs } => {
                self.module = key.clone();
                if let Some(k) = key {
                    self.module_pubs.insert(k.clone(), pubs.clone());
                }
            }
            StmtKind::Import(imp) => {
                let mut names = vec![(
                    imp.alias.clone(),
                    Imported::Module(imp.key.clone()),
                    imp.span,
                )];
                for (n, span) in &imp.names {
                    if !self
                        .module_pubs
                        .get(&imp.key)
                        .is_some_and(|p| p.contains(n))
                    {
                        return err(
                            format!(
                                "module `{}` has no public `{n}` (only names marked `pub` can be imported)",
                                shown_module(&imp.key)
                            ),
                            *span,
                        );
                    }
                    names.push((n.clone(), Imported::Item(format!("{}.{n}", imp.key)), *span));
                }
                // Two imports with one name: the second would silently
                // replace the first.
                let here = self.imports.entry(self.module.clone()).or_default();
                for (n, what, span) in names {
                    if let Some(old) = here.get(&n) {
                        if old.target() != what.target() {
                            return err(
                                format!(
                                    "`{n}` is already imported here ({}): give this one another name with `as`{}",
                                    old.describe(),
                                    if matches!(what, Imported::Item(_)) {
                                        ", or leave it out of `.{...}`"
                                    } else {
                                        ""
                                    }
                                ),
                                span,
                            );
                        }
                    }
                    here.insert(n, what);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// A top-level definition with the name of an import in the same module
    /// (`let player = player.new()`, or `fn dist` after `.{dist}`): one
    /// would silently hide the other, so it's an error at the definition.
    fn check_import_clashes(&mut self, program: &Program) -> CResult<()> {
        fn pattern_names<'a>(p: &'a LetPattern, out: &mut Vec<(&'a str, Span)>) {
            match p {
                LetPattern::Name { name, span, .. } => out.push((name, *span)),
                LetPattern::Skip => {}
                LetPattern::Tuple(ps, _) => ps.iter().for_each(|p| pattern_names(p, out)),
            }
        }
        self.module = None;
        for stmt in &program.stmts {
            let mut defs: Vec<(&str, Span)> = Vec::new();
            match &stmt.kind {
                StmtKind::Module { key, .. } => self.module = key.clone(),
                StmtKind::Fn(def) => defs.extend(def.name.as_deref().map(|n| (n, def.span))),
                StmtKind::Struct(def) => defs.push((&def.name, def.span)),
                StmtKind::Enum(def) => defs.push((&def.name, def.span)),
                StmtKind::Let { name, .. } if name != "_" => defs.push((name, stmt.span)),
                StmtKind::LetTuple { pattern, .. } => pattern_names(pattern, &mut defs),
                // In the REPL, an earlier entry's definition.
                StmtKind::Import(imp) if self.repl => {
                    for (n, span) in std::iter::once((&imp.alias, imp.span))
                        .chain(imp.names.iter().map(|(n, s)| (n, *s)))
                    {
                        let own = self.own_name(n);
                        if self.defined(&own) && !PRELUDE_NAMES.contains(&n.as_str()) {
                            return err(
                                format!(
                                    "`{n}` is already defined here: import it `as` another name"
                                ),
                                span,
                            );
                        }
                    }
                }
                _ => {}
            }
            for (stored, span) in defs {
                // A module's names are stored as `module.name` by now.
                let bare = match &self.module {
                    Some(m) => stored.strip_prefix(&format!("{m}.")).unwrap_or(stored),
                    None => stored,
                };
                let Some(imp) = self.imports.get(&self.module).and_then(|i| i.get(bare)) else {
                    continue;
                };
                let msg = match imp {
                    Imported::Module(k) => format!(
                        "`{bare}` is already the name of an imported module (`{}`): pick another name, or import the module `as` something else",
                        shown_module(k)
                    ),
                    Imported::Item(q) => format!(
                        "`{bare}` is already imported (`{q}`, with `.{{{bare}}}`): pick another name, or leave it out of the import"
                    ),
                };
                return err(msg, span);
            }
        }
        self.module = None;
        Ok(())
    }

    /// A type parameter named like a struct or enum would hide it inside
    /// the definition. Checked once every type name is known.
    fn type_params_hide_nothing(&self, names: &[String], span: Span) -> CResult<()> {
        for n in names {
            let stored = self.global_name(n);
            let what = if self.struct_ids.contains_key(&stored) {
                "a struct"
            } else if self.enum_ids.contains_key(&stored) {
                "an enum"
            } else {
                continue;
            };
            return err(
                format!("`{n}` is already {what}, so it can't be a type parameter's name: use a new name like `T`"),
                span,
            );
        }
        Ok(())
    }

    /// `Shape.Circle`: the variant `Circle` of enum `Shape`. (`like`: see
    /// `module_variant`.)
    fn qualified_variant(
        &self,
        enum_name: &str,
        name: &str,
        like: Option<&Ty>,
        span: Span,
    ) -> CResult<(u32, u32)> {
        // `geo.Ring`: `geo` is a module, not an enum.
        if let Some(v) = self.module_variant(enum_name, name, like, span)? {
            return Ok(v);
        }
        let Some(&e) = self.enum_ids.get(&self.type_name(enum_name, span)?) else {
            return err(
                if enum_name.contains('.') {
                    format!("unknown enum `{enum_name}`")
                } else {
                    format!("`{enum_name}` is neither an enum nor a module this file imports, so `{enum_name}.{name}` names nothing here")
                },
                span,
            );
        };
        let info = &self.tt.enums[e as usize];
        match info.variants.iter().position(|v| v.name == name) {
            Some(i) => Ok((e, i as u32)),
            None => {
                let names: Vec<&str> = info.variants.iter().map(|v| v.name.as_str()).collect();
                err(
                    format!(
                        "`{enum_name}` has no variant `{name}` (variants: {})",
                        names.join(", ")
                    ),
                    span,
                )
            }
        }
    }

    /// The type a variant builds and the types of its fields, with fresh
    /// type variables for the enum's type parameters.
    fn variant_types(&mut self, e: u32, v: u32, span: Span) -> (Ty, Vec<Ty>) {
        let info = self.tt.enums[e as usize].clone();
        let map = self.tt.instantiate(&info.params);
        self.note_params(&map, span);
        let fields = info.variants[v as usize]
            .fields
            .iter()
            .map(|t| self.tt.subst(t, &map))
            .collect();
        (
            Ty::Enum(e, map.into_iter().map(|(_, t)| t).collect()),
            fields,
        )
    }

    /// A variant written as a value or callee: `Circle`, `Shape.Circle`.
    /// Rewrites `Shape.Circle` (a field of a name that is an enum) into a
    /// resolved variable.
    fn resolve_qualified(&mut self, e: &mut Expr) -> CResult<()> {
        let ExprKind::Field { target, name, .. } = &e.kind else {
            return Ok(());
        };
        // `geo.Shape.Circle`: a variant of a module's public enum.
        if let ExprKind::Field {
            target: inner,
            name: enum_name,
            ..
        } = &target.kind
        {
            if let ExprKind::Var { name: alias, .. } = &inner.kind {
                if !self.is_local(alias) && self.is_module_alias(alias) {
                    let (en, v) = self.qualified_variant(
                        &format!("{alias}.{enum_name}"),
                        name,
                        None,
                        e.span,
                    )?;
                    e.kind = ExprKind::Var {
                        name: name.clone(),
                        res: Res::Variant(en, v),
                    };
                }
            }
            return Ok(());
        }
        let ExprKind::Var { name: qual, .. } = &target.kind else {
            return Ok(());
        };
        // `math.sqrt`: a name from an imported module.
        if !self.is_local(qual) {
            // `geo.Ring`: a variant of a public enum of the module.
            if let Some(v) = self.module_variant(qual, name, None, e.span)? {
                e.kind = ExprKind::Var {
                    name: name.clone(),
                    res: Res::Variant(v.0, v.1),
                };
                return Ok(());
            }
            if let Some(q) = self.module_member(qual, name, e.span)? {
                e.kind = ExprKind::Var {
                    name: q,
                    res: Res::Unresolved,
                };
                return Ok(());
            }
        }
        if !self.enum_ids.contains_key(&self.global_name(qual))
            || self.is_local(qual)
            || self.globals.contains_key(&self.global_name(qual))
        {
            return Ok(());
        }
        let (en, v) = self.qualified_variant(qual, name, None, e.span)?;
        e.kind = ExprKind::Var {
            name: name.clone(),
            res: Res::Variant(en, v),
        };
        Ok(())
    }

    /// Method syntax: `x.f(a, b)` is the call `f(x, a, b)`. Rewrites the
    /// call in place, unless `x` is a struct with a field `f` (then it calls
    /// the function stored there) or `x.f` names a module's function or an
    /// enum's variant. `f` is looked for in the module that defines `x`'s
    /// type, if this file imports it (`std.list` for arrays, `std.string`
    /// for strings, `std.map` for maps, a module's own structs and enums),
    /// then among the names in scope.
    fn method_call(&mut self, callee: &mut Expr, args: &mut Vec<Expr>, span: Span) -> CResult<()> {
        self.resolve_qualified(callee)?;
        let ExprKind::Field { target, name, .. } = &mut callee.kind else {
            return Ok(());
        };
        if name.parse::<usize>().is_ok() {
            return Ok(());
        }
        let name = name.clone();
        let tt = self.check_expr(target, None)?;
        let resolved = self.tt.resolve(&tt);
        if let Ty::Struct(id, _) = &resolved {
            if self.tt.structs[*id as usize]
                .fields
                .iter()
                .any(|(n, _)| *n == name)
            {
                // A field holding a function: checked as a field below.
                self.prechecked = Some((target.span, tt));
                return Ok(());
            }
        }
        let home = self.home_module(&resolved);
        let imported = home.as_ref().and_then(|key| {
            self.imports.get(&self.module).and_then(|i| {
                i.values()
                    .any(|imp| matches!(imp, Imported::Module(k) if k == key))
                    .then_some(key)
            })
        });
        let from_home = imported.filter(|key| {
            self.module_pubs
                .get(*key)
                .is_some_and(|p| p.contains(&name))
        });
        let qname = if let Some(key) = from_home {
            format!("{key}.{name}")
        } else if self.is_local(&name)
            || self.globals.contains_key(&self.global_name(&name))
            || Builtin::from_name(&name).is_some()
        {
            name.clone()
        } else if let [key] = &self.importers_of(&name)[..] {
            // E.g. `parts.join(",")`: `std.string`'s function on an array.
            format!("{key}.{name}")
        } else if let [a, b, ..] = &self.importers_of(&name)[..] {
            return err(
                format!(
                    "`{name}` is in both `{}` and `{}`, so `x.{name}(...)` doesn't say which: write `{}.{name}(x, ...)` or `{}.{name}(x, ...)`",
                    shown_module(a),
                    shown_module(b),
                    self.alias_of(a).unwrap_or_default(),
                    self.alias_of(b).unwrap_or_default()
                ),
                callee.span,
            );
        } else {
            let modules: Vec<String> = self
                .imports
                .get(&self.module)
                .into_iter()
                .flat_map(|i| i.values())
                .filter_map(|imp| match imp {
                    Imported::Module(k) => Some(k.clone()),
                    Imported::Item(_) => None,
                })
                .collect();
            if let Some(key) = modules
                .iter()
                .find(|k| self.defined(&format!("{k}.{name}")))
            {
                return err(
                    format!(
                        "`{name}` in module `{}` isn't public: mark it `pub` there to call it here",
                        shown_module(key)
                    ),
                    callee.span,
                );
            }
            let hint = match &home {
                Some(key) if imported.is_none() && crate::modules::exports(key, &name) => {
                    format!(
                        ": it's in `{}`, so add `import {}`",
                        shown_module(key),
                        shown_module(key)
                    )
                }
                _ => String::new(),
            };
            let msg = match &resolved {
                Ty::Struct(id, _) => format!(
                    "`{}` has no field `{name}`, and there's no function `{name}` to call on it{hint} (`x.{name}(...)` calls `{name}(x, ...)`)",
                    self.tt.structs[*id as usize].name
                ),
                other => format!(
                    "there's no function `{name}` to call on {}{hint} (`x.{name}(...)` calls `{name}(x, ...)`)",
                    self.an(other)
                ),
            };
            return err(msg, callee.span);
        };
        let ExprKind::Field { target, .. } = std::mem::replace(
            &mut callee.kind,
            ExprKind::Var {
                name: qname,
                res: Res::Unresolved,
            },
        ) else {
            unreachable!()
        };
        self.prechecked = Some((target.span, tt.clone()));
        self.method_arity = Some(name);
        if let Some((s, slot)) = &mut self.statement_call {
            if *s == span {
                *slot = Some(tt);
            }
        }
        args.insert(0, *target);
        Ok(())
    }

    /// The modules this file imports (by module name) that export `name`,
    /// sorted.
    fn importers_of(&self, name: &str) -> Vec<String> {
        let mut keys: Vec<String> = self
            .imports
            .get(&self.module)
            .into_iter()
            .flat_map(|i| i.values())
            .filter_map(|imp| match imp {
                Imported::Module(k) => Some(k.clone()),
                Imported::Item(_) => None,
            })
            .filter(|k| {
                self.module_pubs
                    .get(k)
                    .is_some_and(|p| p.iter().any(|n| n == name))
            })
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// The name this file imports module `key` by.
    fn alias_of(&self, key: &str) -> Option<String> {
        self.imports
            .get(&self.module)?
            .iter()
            .find_map(|(a, imp)| match imp {
                Imported::Module(k) if k == key => Some(a.clone()),
                _ => None,
            })
    }

    /// The module whose functions are methods of values of type `t`:
    /// `std.list` for arrays, `std.string` for strings, `std.map` for maps,
    /// `std.mailbox` for mailboxes, `std.shared` for a `Shared`,
    /// and the module that declares a struct or enum.
    fn home_module(&self, t: &Ty) -> Option<String> {
        let declared = |name: &str| name.rsplit_once('.').map(|(m, _)| m.to_string());
        match t {
            Ty::Array(_) => Some("std.list".into()),
            Ty::Str => Some("std.string".into()),
            Ty::Coll(crate::types::Coll::Map, _) => Some("std.map".into()),
            Ty::Handle(Handle::Mailbox, _) => Some("std.mailbox".into()),
            Ty::Handle(Handle::Shared, _) => Some("std.shared".into()),
            Ty::Struct(id, _) => declared(&self.tt.structs[*id as usize].name),
            Ty::Enum(id, _) => declared(&self.tt.enums[*id as usize].name),
            _ => None,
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
        self.lookup_local(ci, name).is_none() && !self.globals.contains_key(&self.global_name(name))
    }

    /// A value going into a string (`"{x}"`) can't be or hold a future.
    fn no_future_in_string(&self, t: &Ty, span: Span) -> CResult<()> {
        match self.tt.resolve(t) {
            Ty::Future(_) => err(
                "this is a future, not its value: `await` it to put the value in the string",
                span,
            ),
            _ if self.holds_future(t) => err(
                format!(
                    "this holds a future ({}): `await` it to put the value in the string",
                    self.show(t)
                ),
                span,
            ),
            _ => Ok(()),
        }
    }

    /// Is a future in a value of type `t`?
    fn holds_future(&self, t: &Ty) -> bool {
        self.find_in(t, |t| matches!(t, Ty::Future(_))).is_some()
    }

    /// What's in a value of type `t` that can't be sent to another process,
    /// if anything.
    fn unsendable(&self, t: &Ty) -> Option<Unsendable> {
        let cant = |t: &Ty| matches!(t, Ty::Future(_) | Ty::Handle(..));
        self.find_in(t, cant).map(|t| match t {
            Ty::Handle(h, _) => Unsendable::Handle(h),
            _ => Unsendable::Future,
        })
    }

    /// The first type for which `is` holds anywhere in a value of type `t`:
    /// itself, in an array, tuple, type argument, struct field or enum
    /// variant.
    fn find_in(&self, t: &Ty, is: impl Fn(&Ty) -> bool) -> Option<Ty> {
        fn go(
            c: &Checker,
            t: &Ty,
            is: &dyn Fn(&Ty) -> bool,
            seen: &mut Vec<(bool, u32)>,
        ) -> Option<Ty> {
            let t = c.tt.resolve(t);
            if is(&t) {
                return Some(t);
            }
            match t {
                Ty::Array(e) => go(c, &e, is, seen),
                Ty::Tuple(ts) | Ty::Coll(_, ts) => ts.iter().find_map(|t| go(c, t, is, seen)),
                Ty::Struct(id, ref args) | Ty::Enum(id, ref args) => {
                    let is_enum = matches!(t, Ty::Enum(..));
                    if let Some(found) = args.iter().find_map(|a| go(c, a, is, seen)) {
                        return Some(found);
                    }
                    // Each declaration once: recursive types stop here.
                    if seen.contains(&(is_enum, id)) {
                        return None;
                    }
                    seen.push((is_enum, id));
                    let fields: Vec<Ty> = if is_enum {
                        c.tt.enums[id as usize]
                            .variants
                            .iter()
                            .flat_map(|v| v.fields.iter().cloned())
                            .collect()
                    } else {
                        c.tt.structs[id as usize]
                            .fields
                            .iter()
                            .map(|(_, t)| t.clone())
                            .collect()
                    };
                    fields.iter().find_map(|f| go(c, f, is, seen))
                }
                _ => None,
            }
        }
        go(self, t, &is, &mut Vec::new())
    }

    /// Can values of these types be equal? Like `unify`, but ints and
    /// floats match anywhere inside (`1 == 1.0` is true, so `[1] == [1.0]`
    /// can be too).
    fn eq_compatible(&mut self, a: &Ty, b: &Ty) -> bool {
        let int_or_float = |t: &Ty| matches!(t, Ty::Int | Ty::Float);
        let pairwise = |this: &mut Self, xs: &[Ty], ys: &[Ty]| {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| this.eq_compatible(x, y))
        };
        match (self.tt.resolve(a), self.tt.resolve(b)) {
            (x, y) if int_or_float(&x) && int_or_float(&y) => true,
            (Ty::Array(x), Ty::Array(y)) => self.eq_compatible(&x, &y),
            (Ty::Tuple(xs), Ty::Tuple(ys)) => pairwise(self, &xs, &ys),
            (Ty::Coll(a, xs), Ty::Coll(b, ys)) if a == b => pairwise(self, &xs, &ys),
            (Ty::Struct(i, xs), Ty::Struct(j, ys)) | (Ty::Enum(i, xs), Ty::Enum(j, ys))
                if i == j =>
            {
                pairwise(self, &xs, &ys)
            }
            _ => self.tt.unify(a, b).is_ok(),
        }
    }

    /// Inside a generic function, `T` is a different type at each call, and
    /// `type_of`'s name is fixed when the program is checked, so it can't
    /// name a type parameter. Checked when `type_of` is reached and again at
    /// the end, for types worked out later in the function.
    /// `list.sum(xs)` and `list.product(xs)` of an empty `[float]` must give
    /// `0.0`, not `0`, but nothing at run time says what an empty array
    /// holds. So the call gets a hidden last argument: the name of its
    /// result type, filled in after checking like `type_of`'s.
    fn add_zero_type(&mut self, callee: &Expr, args: &mut Vec<Expr>, t: &Ty, span: Span) {
        let ExprKind::Var {
            name,
            res: Res::Global(_),
        } = &callee.kind
        else {
            return;
        };
        if !matches!(
            self.global_name(name).as_str(),
            "std.list.sum" | "std.list.product"
        ) {
            return;
        }
        self.type_of_types.push(t.clone());
        self.type_of_spans.push(span);
        self.type_of_hidden.insert(self.type_of_types.len() - 1);
        args.push(Expr {
            kind: ExprKind::TypeOf {
                arg: Box::new(Expr {
                    kind: ExprKind::Int(0),
                    span,
                }),
                id: self.type_of_types.len() as u32 - 1,
            },
            span,
        });
    }

    /// `list.sum` used as a value (`map(xss, list.sum)`, `let g = list.sum`)
    /// becomes `(#xs) => list.sum(#xs)`, so its call gets the hidden type
    /// argument of `add_zero_type` like any direct call.
    fn wrap_zero_typed_value(&mut self, e: &mut Expr) {
        let ExprKind::Var { name, res } = &e.kind else {
            return;
        };
        if matches!(res, Res::Variant(..)) || self.is_local(name) {
            return;
        }
        let stored = self.global_name(name);
        if !matches!(stored.as_str(), "std.list.sum" | "std.list.product")
            || !self.globals.contains_key(&stored)
        {
            return;
        }
        let span = e.span;
        let var = |name: &str| Expr {
            kind: ExprKind::Var {
                name: name.to_string(),
                res: Res::Unresolved,
            },
            span,
        };
        let call = Expr {
            kind: ExprKind::Call {
                callee: Box::new(var(&stored)),
                args: vec![var("#xs")],
            },
            span,
        };
        e.kind = ExprKind::Lambda(std::sync::Arc::new(FnDef {
            name: None,
            type_params: Vec::new(),
            bounds: Vec::new(),
            intrinsic: false,
            native: None,
            code: Default::default(),
            params: vec![Param {
                name: "#xs".into(),
                ty: None,
                span,
            }],
            ret: None,
            body: Block {
                stmts: vec![Stmt {
                    kind: StmtKind::Expr(call),
                    span,
                }],
                span,
            },
            span,
            frame_size: 0,
            captures: Vec::new(),
            global: 0,
            lambda_id: 0,
            globals_used: Default::default(),
        }));
    }

    fn type_of_check(&self, t: &Ty, span: Span) -> CResult<()> {
        match self.first_param(t) {
            Some(p) => err(
                format!(
                    "`type_of` can't name `{}` here: `{}` is a type parameter, a different type at each call. Call `type_of` where the function is used instead",
                    self.show(t),
                    self.show(&Ty::Param(p))
                ),
                span,
            ),
            None => Ok(()),
        }
    }

    /// Map keys and set values must be ints, strings, bools or tuples of
    /// those: they're kept in sorted order. Checked now when the type is
    /// known, otherwise at the end of checking.
    fn key_type(&mut self, t: &Ty, span: Span) -> CResult<()> {
        fn ok(c: &Checker, t: &Ty) -> Option<bool> {
            match c.tt.resolve(t) {
                Ty::Int | Ty::Str | Ty::Bool => Some(true),
                // A type parameter: checked where real types are used.
                Ty::Param(_) => Some(true),
                Ty::Tuple(ts) => {
                    let mut all = true;
                    for t in &ts {
                        all &= ok(c, t)?;
                    }
                    Some(all)
                }
                Ty::Var(_) => None,
                _ => Some(false),
            }
        }
        // `{K: int}` with a type parameter `K`: each use of the generic
        // function, struct or enum must give `K` a type that can be a key.
        self.mark_key_params(t);
        match ok(self, t) {
            Some(true) => Ok(()),
            Some(false) => err(
                format!(
                    "{} can't be a map key or set value: use an int, str, bool, or a tuple of those",
                    self.an(t)
                ),
                span,
            ),
            None => {
                self.key_checks.push((t.clone(), span));
                Ok(())
            }
        }
    }

    /// Records the type parameters used as (part of) a map key in `t`.
    fn mark_key_params(&mut self, t: &Ty) {
        match self.tt.resolve(t) {
            Ty::Param(p) => {
                self.key_params.insert(p);
            }
            Ty::Tuple(ts) => ts.iter().for_each(|t| self.mark_key_params(t)),
            _ => {}
        }
    }

    /// One use of a generic function, struct or enum: what its type
    /// parameters stand for here. Checked at the end against `key_params`,
    /// once every key use is known.
    fn note_params(&mut self, map: &[(u32, Ty)], span: Span) {
        for (p, t) in map {
            self.param_uses.push((*p, t.clone(), span));
        }
    }

    /// The first type parameter (`T`) inside `t`, if any.
    fn first_param(&self, t: &Ty) -> Option<u32> {
        match self.tt.resolve(t) {
            Ty::Param(p) => Some(p),
            Ty::Array(e) | Ty::Future(e) | Ty::Handle(_, e) => self.first_param(&e),
            Ty::Fn(ps, r) => ps
                .iter()
                .chain(std::iter::once(&*r))
                .find_map(|t| self.first_param(t)),
            Ty::Struct(_, ts) | Ty::Enum(_, ts) | Ty::Tuple(ts) | Ty::Coll(_, ts) => {
                ts.iter().find_map(|t| self.first_param(t))
            }
            _ => None,
        }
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
        self.type_of_check(&t, span)?;
        self.type_of_types.push(t);
        self.type_of_spans.push(span);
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

    /// Declare the variable a `let` / `var` creates (a global for a
    /// top-level `let`), returning where its value goes.
    /// A variable, parameter or loop variable named like a variant would
    /// hide it, so that's an error.
    fn not_a_variant(&self, name: &str, what: &str, span: Span) -> CResult<()> {
        match self.visible_variants(name).first() {
            Some(&(e, _)) => err(
                format!(
                    "`{name}` is a variant of `{}`, so {what} can't use that name: pick another one",
                    self.tt.enums[e as usize].name
                ),
                span,
            ),
            None => Ok(()),
        }
    }

    fn declare_let(&mut self, name: &str, mutable: bool, t: Ty, span: Span) -> CResult<Res> {
        if name == "_" {
            return Ok(Res::Unresolved);
        }
        self.not_a_variant(name, "a variable", span)?;
        if !self.at_top_scope() {
            return Ok(Res::Local(self.declare_local(name, t, mutable)));
        }
        if self.globals.get(name).is_some_and(|g| g.is_fn) {
            return err(
                format!(
                    "`{name}` is already a function; a top-level `let`/`var` can't reuse its name"
                ),
                span,
            );
        }
        if mutable {
            self.globals.retain(|n, g| n != name || g.is_fn);
            self.top_vars.insert(name.to_string());
            return Ok(Res::Local(self.declare_local(name, t, true)));
        }
        self.top_vars.remove(name);
        self.ctxs[0].scopes[0].remove(name);
        let slot = self.global_count;
        self.global_count += 1;
        self.globals.insert(
            name.to_string(),
            Global {
                slot,
                ty: t,
                is_fn: false,
            },
        );
        Ok(Res::Global(slot))
    }

    /// `let (a, (b, _)) = value` where `value` has type `t`: check the
    /// shape and declare each name.
    fn unpack(&mut self, pattern: &mut LetPattern, t: &Ty, mutable: bool) -> CResult<()> {
        match pattern {
            LetPattern::Skip => Ok(()),
            LetPattern::Name { name, span, target } => {
                *target = self.declare_let(name, mutable, t.clone(), *span)?;
                Ok(())
            }
            LetPattern::Tuple(parts, span) => {
                let ts = match self.tt.resolve(t) {
                    Ty::Tuple(ts) => ts,
                    Ty::Var(_) => {
                        let ts: Vec<Ty> = parts.iter().map(|_| self.tt.fresh()).collect();
                        if self.tt.unify(t, &Ty::Tuple(ts.clone())).is_err() {
                            return err("can't unpack this: it isn't a tuple", *span);
                        }
                        ts
                    }
                    other => {
                        return err(
                            format!(
                            "can't unpack {}: only tuples can be unpacked with `let (a, b) = ...`",
                            self.an(&other)
                        ),
                            *span,
                        )
                    }
                };
                if ts.len() != parts.len() {
                    return err(
                        format!(
                            "this unpacks {} values, but the value is a tuple of {}: `{}`",
                            parts.len(),
                            ts.len(),
                            self.show(&Ty::Tuple(ts.clone()))
                        ),
                        *span,
                    );
                }
                for (p, t) in parts.iter_mut().zip(ts.iter()) {
                    self.unpack(p, t, mutable)?;
                }
                Ok(())
            }
        }
    }

    /// For a REPL entry that failed while running: back to `before` it, so
    /// its names can't be used. Its numbers (of functions, lambdas, types)
    /// stay used up: a value it made can still be in a variable, and is sent
    /// to isolated pods by number (#77).
    pub fn forget_names(&mut self, before: Checker) {
        let failed = std::mem::replace(self, before);
        let known = self.type_of_types.len();
        self.type_of_hidden = failed.type_of_hidden;
        // Checked already.
        self.type_of_hidden
            .extend(known..failed.type_of_types.len());
        self.type_of_types = failed.type_of_types;
        self.type_of_spans = failed.type_of_spans;
        self.global_count = failed.global_count;
        self.next_lambda = failed.next_lambda;
        self.gpu_fns = failed.gpu_fns;
        // Also what it found out about the types of older variables: it may
        // have changed their values already (`var xs = []`, then `xs = [1]`).
        self.tt = failed.tt;
    }

    /// Number of slots the top-level frame needs.
    pub fn top_slots(&self) -> u32 {
        self.ctxs[0].next_slot
    }

    pub fn check_program(&mut self, program: &mut Program) -> CResult<CheckOutput> {
        // 0. Modules: what each exports and imports (see `modules.rs`). Every
        //    pass below follows the module markers, so names are looked up
        //    in the right module.
        self.module = None;
        for stmt in &program.stmts {
            self.enter(stmt)?;
        }
        self.check_import_clashes(program)?;
        // 1. Structs: register names first so fields can refer to any struct.
        let mut new_structs = Vec::new();
        self.module = None;
        for stmt in &program.stmts {
            self.enter(stmt)?;
            if let StmtKind::Struct(def) = &stmt.kind {
                if self.struct_ids.contains_key(&def.name) && !self.repl {
                    return err(format!("struct `{}` is declared twice", def.name), def.span);
                }
                if is_builtin_type(&def.name) {
                    return err(format!("`{}` is a built-in type name", def.name), def.span);
                }
                if let Some(&e) = self.enum_ids.get(&def.name) {
                    let what = if e == self.option_id() || e == self.result_id() {
                        "a built-in enum"
                    } else {
                        "an enum"
                    };
                    return err(
                        format!(
                            "`{}` is already {what}: pick another name for the struct",
                            def.name
                        ),
                        def.span,
                    );
                }
                let bare = def.name.rsplit('.').next().unwrap_or(&def.name);
                if let Some(&(e, _)) = self.visible_variants(bare).first() {
                    return err(
                        format!(
                            "`{}` is already a variant of `{}`: pick another name for the struct",
                            def.name, self.tt.enums[e as usize].name
                        ),
                        def.span,
                    );
                }
                check_type_params(&def.params, def.span)?;
                let id = self.tt.structs.len() as u32;
                let params = def.params.iter().map(|p| self.tt.new_param(p)).collect();
                self.tt.structs.push(StructInfo {
                    name: def.name.clone(),
                    params,
                    fields: Vec::new(),
                    layout: Arc::new(StructLayout {
                        id,
                        name: def.name.clone(),
                        fields: def.fields.iter().map(|f| f.name.clone()).collect(),
                    }),
                });
                self.struct_ids.insert(def.name.clone(), id);
                new_structs.push((id, def, self.module.clone()));
            }
        }
        // Enums: names first too (a struct can hold an enum and the other way round).
        let mut new_enums = Vec::new();
        self.module = None;
        for stmt in &program.stmts {
            self.enter(stmt)?;
            if let StmtKind::Enum(def) = &stmt.kind {
                if (self.enum_ids.contains_key(&def.name) && !self.repl)
                    || matches!(def.name.as_str(), "Option" | "Result")
                {
                    return err(
                        format!(
                            "enum `{}` is declared twice{}",
                            def.name,
                            if matches!(def.name.as_str(), "Option" | "Result") {
                                " (it's built in)"
                            } else {
                                ""
                            }
                        ),
                        def.span,
                    );
                }
                if self.struct_ids.contains_key(&def.name) || is_builtin_type(&def.name) {
                    return err(format!("`{}` is already a type name", def.name), def.span);
                }
                // Declared again in the REPL: the old variants go away.
                if let Some(old) = self.enum_ids.get(&def.name).copied() {
                    for list in self.variant_names.values_mut() {
                        list.retain(|(e, _)| *e != old);
                    }
                }
                check_type_params(&def.params, def.span)?;
                let id = self.declare_enum_name(def);
                new_enums.push((id, def, self.module.clone()));
            }
        }
        for (id, def, module) in new_structs {
            self.module = module;
            self.type_params_hide_nothing(&def.params, def.span)?;
            let scope: Vec<(String, u32)> = def
                .params
                .iter()
                .cloned()
                .zip(self.tt.structs[id as usize].params.iter().copied())
                .collect();
            let saved = std::mem::replace(&mut self.type_scope, scope);
            let mut fields = Vec::new();
            let mut failed = None;
            for f in &def.fields {
                match self.resolve_type(&f.ty) {
                    Ok(t) => fields.push((f.name.clone(), t)),
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
            self.type_scope = saved;
            if let Some(e) = failed {
                return Err(e);
            }
            self.tt.structs[id as usize].fields = fields;
        }
        for (id, def, module) in new_enums {
            self.module = module;
            self.type_params_hide_nothing(&def.params, def.span)?;
            self.define_enum(def, id)?;
        }

        // 2. Functions: compute every signature first so calls can come
        //    before definitions.
        let mut main = None;
        let mut seen = HashSet::new();
        self.module = None;
        for stmt in &mut program.stmts {
            self.enter(stmt)?;
            if let StmtKind::Fn(def) = &mut stmt.kind {
                let def = Arc::get_mut(def).expect("unshared AST");
                let name = def.name.clone().unwrap_or_default();
                if !seen.insert(name.clone()) {
                    return err(format!("function `{name}` is declared twice"), def.span);
                }
                let bare = name.rsplit('.').next().unwrap_or(&name);
                if let Some(&(e, _)) = self.visible_variants(bare).first() {
                    return err(
                        format!(
                            "`{name}` is already a variant of `{}`: pick another name for the function",
                            self.tt.enums[e as usize].name
                        ),
                        def.span,
                    );
                }
                check_type_params(&def.type_params, def.span)?;
                self.type_params_hide_nothing(&def.type_params, def.span)?;
                let tparams: Vec<(String, u32)> = def
                    .type_params
                    .iter()
                    .map(|p| (p.clone(), self.tt.new_param(p)))
                    .collect();
                self.type_scope = tparams.clone();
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
                    // A generic function's return type is never inferred:
                    // its uses can come before its body is checked, and each
                    // use needs its own copy of the type. Without `-> T` it
                    // returns ().
                    None if !tparams.is_empty() => Ty::Unit,
                    None => self.tt.fresh(),
                };
                self.type_scope.clear();
                if !tparams.is_empty() {
                    self.fn_type_params.insert(self.global_count, tparams);
                    let kinds = def
                        .bounds
                        .iter()
                        .map(|b| match b.as_deref() {
                            Some("num") => K_NUM,
                            Some("ord") => K_ORD,
                            _ => K_ANY,
                        })
                        .collect();
                    self.fn_type_bounds.insert(self.global_count, kinds);
                }
                if def.intrinsic && Extern::stored(&name).is_none() {
                    return err(
                        format!("`extern fn {name}`: there is no built-in implementation with that name"),
                        def.span,
                    );
                }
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
        self.module = None;
        for stmt in &mut program.stmts {
            self.enter(stmt)?;
            self.check_stmt(stmt, true)?;
        }
        self.module = None;
        if !self.repl {
            crate::place::mark_write_backs(&mut program.stmts);
        }

        // 4. Element types of values that weren't known when they were
        //    looped over, then values discarded before their type was known.
        self.solve_pending_elems()?;
        self.check_pending_binds()?;
        for (t, span) in std::mem::take(&mut self.interp_checks) {
            self.no_future_in_string(&t, span)?;
        }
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
        for (i, (t, span)) in self
            .type_of_types
            .iter()
            .zip(self.type_of_spans.iter())
            .enumerate()
        {
            if !self.type_of_hidden.contains(&i) {
                self.type_of_check(t, *span)?;
            }
        }
        // A type parameter used as a map key: each use must give it a type
        // that can be one (`single(1.5)` with `{K: int}` inside `single`).
        for (p, t, span) in std::mem::take(&mut self.param_uses) {
            if self.key_params.contains(&p) && !matches!(self.tt.resolve(&t), Ty::Var(_)) {
                self.key_type(&t, span)?;
            }
        }
        for (t, span) in std::mem::take(&mut self.key_checks) {
            if let Ty::Var(_) = self.tt.resolve(&t) {
                return err(
                    "can't tell what type this map's keys (or this set's values) are: add a type, e.g. `let m: {str: int} = {:}`",
                    span,
                );
            }
            self.key_type(&t, span)?;
        }
        // 5. Functions run with pod[gpu]: compile them for the GPU now that
        //    every type is known.
        for stmt in &program.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                self.fn_defs.insert(def.global, def.clone());
            }
        }
        self.compile_gpu_calls()?;
        self.check_updates()?;
        self.check_windows()?;
        self.check_recorded()?;
        Ok(CheckOutput { main })
    }

    /// `shared.update(s, f)` and `game.run(w, s, f, d)`: `f` is checked at the
    /// end, when every function it calls is known.
    fn note_update(&mut self, callee: &Expr, args: &[Expr], span: Span) {
        let ExprKind::Var { name, .. } = &callee.kind else {
            return;
        };
        match (self.global_name(name).as_str(), args) {
            ("std.shared.update" | "std.shared.update_get", [_, f, ..]) => {
                self.updates.push((f.kind.clone(), span));
            }
            ("std.game.run" | "std.game.run_steps", [_, _, f, _])
                if self.module.as_deref() != Some("std.game") =>
            {
                self.game_updates.push((f.kind.clone(), span));
            }
            _ => {}
        }
    }

    /// An update of a `Shared` can't wait for other pods, which may wait for
    /// the update to end. Found here when the code shows it; the rest (a
    /// function in a variable, a lambda that `f` calls) when it runs.
    fn check_updates(&mut self) -> CResult<()> {
        // Each function once, for all updates: the first problem ends this.
        let mut seen = HashSet::new();
        for (f, span) in std::mem::take(&mut self.updates) {
            let found = match &f {
                ExprKind::Lambda(def) => self.waits_in(def, &mut seen),
                ExprKind::Var {
                    res: Res::Global(g),
                    ..
                } => match self.fn_defs.get(g) {
                    Some(def) if seen.insert(*g) => self.waits_in(def, &mut seen),
                    _ => None,
                },
                _ => None,
            };
            if let Some((what, at)) = found {
                let mut e = FlockError::check(crate::interp::in_update_message(&what), at);
                if at.line != span.line {
                    e.notes.push(format!(
                        "the update is at line {}",
                        crate::modules::line_text(span)
                    ));
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// With `flock run --record`, a game's `update` must give the same result
    /// for the same input. Found here when the code shows the function; a
    /// replay that ends differently gives a warning too.
    fn check_recorded(&mut self) -> CResult<()> {
        for (f, span) in std::mem::take(&mut self.game_updates) {
            if !crate::game::record::is_recording() {
                continue;
            }
            let mut seen = HashSet::new();
            let found = match &f {
                ExprKind::Lambda(def) => self.effect_in(def, &mut seen),
                ExprKind::Var {
                    res: Res::Global(g),
                    ..
                } => self.effect_of(*g, &mut seen),
                _ => None,
            };
            if let Some((what, effect, at)) = found {
                let why = match effect {
                    crate::builtins::Effect::Io => "it reaches the outside world",
                    _ => "its result changes from run to run",
                };
                let mut e = FlockError::check(
                    format!("this game can't be recorded: its `update` uses {what}, and {why}"),
                    at,
                );
                if at.line != span.line {
                    let line = crate::modules::line_text(span);
                    e.notes.push(format!("the game runs at line {line}"));
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Only the main program can open a window (`game.run`): macOS wants it on
    /// the main thread, and a program has one. Found here when the code shows
    /// it, else when it runs.
    fn check_windows(&self) -> CResult<()> {
        let mut seen = HashSet::new();
        for &(slot, pod) in &self.pod_fns {
            if let Some(at) = self.opens_a_window(slot, pod, &mut seen) {
                let mut e = FlockError::check(crate::interp::WINDOW_IN_A_POD, at);
                if at.line != pod.line {
                    let line = crate::modules::line_text(pod);
                    e.notes.push(format!("it runs in the pod at line {line}"));
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// The first call in function `slot`, called at `span`, that opens a
    /// window.
    fn opens_a_window(&self, slot: u32, span: Span, seen: &mut HashSet<u32>) -> Option<Span> {
        let def = self.fn_defs.get(&slot)?;
        if def.intrinsic {
            let native = Extern::stored(def.name.as_deref()?);
            return (native == Some(Extern::GameOpen)).then_some(span);
        }
        if !seen.insert(slot) {
            return None;
        }
        let mut d = Defs {
            collect_calls: true,
            ..Defs::default()
        };
        d.add_body(&def.body);
        // In the standard library: show the call to it, not its insides.
        let in_std = def.name.as_deref().is_some_and(|n| n.starts_with("std."));
        d.calls.iter().find_map(|(res, _, at)| match res {
            Res::Global(g) => self.opens_a_window(*g, *at, seen).map(|at| match in_std {
                true => span,
                false => at,
            }),
            _ => None,
        })
    }

    /// The first thing in `f`, or in a function it calls, that an update
    /// can't do.
    fn waits_in(&self, f: &FnDef, seen: &mut HashSet<u32>) -> Option<(String, Span)> {
        let in_std = |f: &FnDef| f.name.as_deref().is_some_and(|n| n.starts_with("std."));
        let mut d = Defs {
            collect_calls: true,
            pods: Some(Vec::new()),
            lambdas_run: in_std(f), // `pods.pmap` starts its pods in one
            ..Defs::default()
        };
        d.add_body(&f.body);
        if let Some((is_await, span)) = d.pods.iter().flatten().next() {
            let what = if *is_await {
                "`await` a pod"
            } else {
                "start a pod"
            };
            return Some((what.into(), *span));
        }
        d.calls.iter().find_map(|(res, _, span)| {
            let Res::Global(g) = res else { return None };
            let def = self.fn_defs.get(g)?;
            if def.intrinsic {
                let native = Extern::stored(def.name.as_deref()?)?;
                return Some((native.not_in_an_update()?.into(), *span));
            }
            if !seen.insert(*g) {
                return None;
            }
            let (what, at) = self.waits_in(def, seen)?;
            // In the standard library: show the call to it, not its insides.
            Some((what, if in_std(def) { *span } else { at }))
        })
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
            let gf = match crate::gpu::compile(&def, &params, &ret, &*self) {
                Ok(gf) => gf,
                Err(mut e) => {
                    // Effects (design rule 9): GPU code can only compute. When
                    // what the GPU can't run is a call with an effect, say so.
                    if let Some((what, effect, at)) = self.effect_of(slot, &mut HashSet::new()) {
                        // The GPU compiler's error is about that call (it
                        // points at the call or just after the callee).
                        if at.line == e.span.line && e.span.col >= at.col {
                            e.message = gpu_effect_message(&what, effect);
                        }
                    }
                    e.notes.push(format!(
                        "`{}` runs on the GPU because of `pod[gpu]` at line {}",
                        def.name.as_deref().unwrap_or("?"),
                        crate::modules::line_text(span)
                    ));
                    return Err(e);
                }
            };
            self.gpu_fns.insert(slot, Arc::new(gf));
        }
        Ok(())
    }

    /// The first call that makes function `slot` not pure, with the effect:
    /// a built-in that does I/O or reads something that changes, or a
    /// function that calls one. `None` if the function only computes.
    fn effect_of(
        &self,
        slot: u32,
        seen: &mut HashSet<u32>,
    ) -> Option<(String, crate::builtins::Effect, Span)> {
        if !seen.insert(slot) {
            return None;
        }
        self.effect_in(self.fn_defs.get(&slot)?, seen)
    }

    /// The same for a function that may be a lambda.
    fn effect_in(
        &self,
        def: &FnDef,
        seen: &mut HashSet<u32>,
    ) -> Option<(String, crate::builtins::Effect, Span)> {
        use crate::builtins::Effect;
        let mut d = Defs {
            collect_calls: true,
            ..Defs::default()
        };
        d.add_body(&def.body);
        for (res, name, span) in d.calls {
            let found = match res {
                Res::Builtin(b) => Some((format!("`{b}`"), b.effect())),
                Res::Global(g) => match self.fn_defs.get(&g) {
                    Some(f) if f.intrinsic => {
                        let stored = f.name.clone().unwrap_or_default();
                        // Shown as a program writes it: `fs.read_file`.
                        Extern::stored(&stored).map(|f| (format!("`{f}`"), f.effect()))
                    }
                    Some(_) => self
                        .effect_of(g, seen)
                        .map(|(inner, e, _)| (format!("`{name}` (which calls {inner})"), e)),
                    None => None,
                },
                _ => None,
            };
            if let Some((what, e)) = found {
                if e != Effect::Pure {
                    return Some((what, e, span));
                }
            }
        }
        None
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
        for (slot, _) in self.pod_fns.clone() {
            if fns.contains_key(&slot) {
                continue;
            }
            let def = self.fn_defs[&slot].clone();
            let name = def.name.clone().unwrap_or_default();
            let Ty::Fn(params, ret) = self.tt.zonk(&self.fn_sigs[&slot]) else {
                continue;
            };
            match crate::gpu::compile(&def, &params, &ret, &*self) {
                Ok(gf) => {
                    fns.insert(slot, Arc::new(gf));
                }
                Err(e) => {
                    reasons.insert(
                        name,
                        format!("{} (line {})", e.message, crate::modules::line_text(e.span)),
                    );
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
                other => match self.named_type(other, &[], t.span)? {
                    Some(t) => t,
                    None => {
                        let hint = match other {
                            "string" | "String" => " (did you mean `str`?)",
                            "i64" | "integer" => " (did you mean `int`?)",
                            "f64" | "double" => " (did you mean `float`?)",
                            "boolean" => " (did you mean `bool`?)",
                            "Shared" => " without the type of its value: write `Shared[int]`",
                            "Mailbox" => " without the type of its messages: write `Mailbox[int]`",
                            _ => "",
                        };
                        return err(format!("unknown type `{other}`{hint}"), t.span);
                    }
                },
            },
            TypeExprKind::Generic(name, args) => match (name.as_str(), args.as_slice()) {
                ("Future", [inner]) => Ty::Future(Box::new(self.resolve_type(inner)?)),
                ("Future", _) => return err("`Future` takes one type, e.g. `Future[int]`", t.span),
                (other, _) => {
                    let mut tys = Vec::new();
                    for a in args {
                        tys.push(self.resolve_type(a)?);
                    }
                    match self.named_type(other, &tys, t.span)? {
                        Some(t) => t,
                        // After the program's own types: it may have one
                        // with this name.
                        None if Handle::from_name(other).is_some() => {
                            let handle = Handle::from_name(other).expect("just checked");
                            let Ok([inner]) = <[Ty; 1]>::try_from(tys) else {
                                return err(
                                    format!("`{other}` takes one type, e.g. `{other}[int]`"),
                                    t.span,
                                );
                            };
                            Ty::Handle(handle, Box::new(inner))
                        }
                        None => return err(format!("unknown type `{other}[...]`"), t.span),
                    }
                }
            },
            TypeExprKind::Array(inner) => Ty::Array(Box::new(self.resolve_type(inner)?)),
            TypeExprKind::Map(k, v) => {
                let k = self.resolve_type(k)?;
                self.key_type(&k, t.span)?;
                Ty::Coll(Coll::Map, vec![k, self.resolve_type(v)?])
            }
            TypeExprKind::Set(e) => {
                let e = self.resolve_type(e)?;
                self.key_type(&e, t.span)?;
                Ty::Coll(Coll::Set, vec![e])
            }
            TypeExprKind::Tuple(items) if items.is_empty() => Ty::Unit,
            TypeExprKind::Tuple(items) => {
                let mut ts = Vec::new();
                for i in items {
                    ts.push(self.resolve_type(i)?);
                }
                Ty::Tuple(ts)
            }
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

    /// A type parameter in scope, a struct or an enum called `name`, with
    /// `args` as its type arguments.
    fn named_type(&mut self, name: &str, args: &[Ty], span: Span) -> CResult<Option<Ty>> {
        if let Some((_, p)) = self.type_scope.iter().rev().find(|(n, _)| n == name) {
            if !args.is_empty() {
                return err(
                    format!("type parameter `{name}` doesn't take type arguments"),
                    span,
                );
            }
            return Ok(Some(Ty::Param(*p)));
        }
        enum Kind {
            Struct(u32),
            Enum(u32),
        }
        let stored = self.type_name(name, span)?;
        let (params, kind) = if let Some(&id) = self.struct_ids.get(&stored) {
            (self.tt.structs[id as usize].params.len(), Kind::Struct(id))
        } else if let Some(&id) = self.enum_ids.get(&stored) {
            (self.tt.enums[id as usize].params.len(), Kind::Enum(id))
        } else {
            return Ok(None);
        };
        if params != args.len() {
            let example = (0..params)
                .map(|i| ["int", "str", "float", "bool"][i % 4])
                .collect::<Vec<_>>()
                .join(", ");
            return err(
                if params == 0 {
                    format!("`{name}` doesn't take type arguments")
                } else {
                    format!(
                        "`{name}` takes {params} type{}, e.g. `{name}[{example}]`",
                        plural(params)
                    )
                },
                span,
            );
        }
        // `Index[float]` written as a type: its arguments are uses too.
        let ids = match kind {
            Kind::Struct(id) => self.tt.structs[id as usize].params.clone(),
            Kind::Enum(id) => self.tt.enums[id as usize].params.clone(),
        };
        let uses: Vec<(u32, Ty)> = ids.into_iter().zip(args.iter().cloned()).collect();
        self.note_params(&uses, span);
        Ok(Some(match kind {
            Kind::Struct(id) => Ty::Struct(id, args.to_vec()),
            Kind::Enum(id) => Ty::Enum(id, args.to_vec()),
        }))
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
        if self.tt.is_endless(expected, found) {
            return FlockError::check(
                format!("a value of type {f} can't hold itself: its type would never end"),
                span,
            );
        }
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
        // A module's own top-level `var` (stored as `module.name`).
        if self.module.is_some() {
            if let Some(l) = self.lookup_local(ci, &self.own_name(name)) {
                return Ok((Res::Local(l.slot), l.ty.clone(), Some(l)));
            }
        }
        if let Some(g) = self.globals.get(&self.global_name(name)) {
            let (slot, ty) = (g.slot, g.ty.clone());
            // A generic function: fresh type variables for each use.
            let ty = match self.fn_type_params.get(&slot) {
                Some(params) => {
                    let ids: Vec<u32> = params.iter().map(|(_, p)| *p).collect();
                    let map = self.tt.instantiate(&ids);
                    self.note_params(&map, span);
                    // `T: num`: this use's `T` must be a number.
                    if let Some(kinds) = self.fn_type_bounds.get(&slot) {
                        for ((_, t), k) in map.iter().zip(kinds.iter()) {
                            let _ = self.tt.restrict(t, *k);
                        }
                    }
                    self.tt.subst(&ty, &map)
                }
                None => ty,
            };
            return Ok((Res::Global(slot), ty, None));
        }
        if let Some(b) = Builtin::from_name(name) {
            return Ok((Res::Builtin(b), Ty::Unit, None));
        }
        if let Some((e, v)) = self.variant_by_name(name, None, span)? {
            return Ok((Res::Variant(e, v), Ty::Unit, None));
        }
        if self.top_vars.contains(&self.own_name(name)) {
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
        let all = self.variant_names.get(name).cloned().unwrap_or_default();
        if let Some(&(e, _)) = all.first() {
            // Another module's variant: it needs the module's name.
            let en = &self.tt.enums[e as usize].name;
            if let Some((module, _)) = en.rsplit_once('.') {
                let public = self
                    .module_pubs
                    .get(module)
                    .is_some_and(|p| p.iter().any(|n| en.ends_with(&format!(".{n}"))));
                let hint = match self.how_to_write(e, name) {
                    Some(_) if all.len() > 1 => {
                        let ways = all.iter().filter_map(|(e, _)| self.how_to_write(*e, name));
                        let ways: Vec<String> = ways.map(|w| format!("`{w}`")).collect();
                        return err(
                            format!("unknown name `{name}` here: write {}", ways.join(" or ")),
                            span,
                        );
                    }
                    Some(w) => format!(": write `{w}`"),
                    None if public => {
                        format!(": import module `{}` to use it", shown_module(module))
                    }
                    None => {
                        format!(", which is private to module `{}`", shown_module(module))
                    }
                };
                return err(
                    format!("unknown name `{name}` here (it's a variant of `{en}`{hint})"),
                    span,
                );
            }
        }
        err(format!("unknown name `{name}`"), span)
    }

    // ---------- statements ----------

    fn check_stmt(&mut self, stmt: &mut Stmt, discard: bool) -> CResult<()> {
        let span = stmt.span;
        let repl = self.repl && self.at_top_scope();
        if (discard || repl) && self.method_statement(stmt, None, !discard || repl)? {
            return Ok(());
        }
        match &mut stmt.kind {
            StmtKind::Let {
                name,
                mutable,
                ty,
                value,
                target,
                ..
            } => {
                let t = match ty {
                    Some(ann) => {
                        let t = self.resolve_type(ann)?;
                        self.check_against(value, &t)?;
                        t
                    }
                    None => self.check_expr(value, None)?,
                };
                *target = self.declare_let(name, *mutable, t, span)?;
                Ok(())
            }
            StmtKind::LetTuple {
                mutable,
                ty,
                pattern,
                value,
            } => {
                let t = match ty {
                    Some(ann) => {
                        let t = self.resolve_type(ann)?;
                        self.check_against(value, &t)?;
                        t
                    }
                    None => self.check_expr(value, None)?,
                };
                let mut names = Vec::new();
                let_names(pattern, &mut names);
                for (i, (name, span)) in names.iter().enumerate() {
                    if names[..i].iter().any(|(n, _)| n == name) {
                        return err(
                            format!("`{name}` is unpacked twice: give each value its own name (or `_` to skip it)"),
                            *span,
                        );
                    }
                }
                self.unpack(pattern, &t, *mutable)
            }
            StmtKind::Assign {
                target,
                value,
                grows,
            } => {
                let t = self.check_assign_target(target)?;
                self.check_against(value, &t)?;
                *grows = self.grows(&t, target, value);
                Ok(())
            }
            StmtKind::Fn(def) => {
                let def = self.own_def(def);
                self.check_fn(def)
            }
            StmtKind::Struct(_) | StmtKind::Enum(_) => Ok(()),
            // Handled when the program's passes walk the statements.
            StmtKind::Import(_) | StmtKind::Module { .. } => Ok(()),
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
                                let what = name
                                    .as_ref()
                                    .map_or("this lambda".to_string(), |n| format!("`{n}`"));
                                let hint = if name.is_some() && !self.type_scope.is_empty() {
                                    " (a generic function must write its return type, e.g. `-> T`)"
                                } else {
                                    ""
                                };
                                return err(
                                    format!("{what} doesn't declare a return type, so it can't return {}{hint}", self.an(&t)),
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
                let elem = match self.tt.resolve(&it) {
                    // The messages until it's closed. (Only loops: `map` and
                    // others take a value, which this isn't.)
                    Ty::Handle(Handle::Mailbox, message) => *message,
                    _ => self.elem_of(&it, iter.span, "loop over")?,
                };
                self.not_a_variant(var, "a loop variable", stmt.span)?;
                self.ctx().scopes.push(HashMap::new());
                *slot = self.declare_local(var, elem, false);
                self.ctx().loop_depth += 1;
                let r = self.check_block(body, false, None, None);
                self.ctx().loop_depth -= 1;
                self.ctx().scopes.pop();
                r.map(|_| ())
            }
            StmtKind::Expr(e) => {
                let repl = self.repl && self.at_top_scope();
                // At the REPL's top level, an `if` or `match` with a branch
                // ending in a method call may be an update, as in a file:
                // try it as a statement. If it isn't one (the call returns
                // another type, or its place can't change), go back and
                // show its value.
                if repl
                    && discard
                    && matches!(e.kind, ExprKind::If { .. } | ExprKind::Match { .. })
                    && ends_in_method(e)
                {
                    // `line` shares each lambda's `FnDef` with `e`, so while
                    // `e` is checked (`trial`), they're copied before being
                    // changed and `line` stays as it was.
                    let (checker, line) = (self.clone(), e.clone());
                    self.trial = true;
                    let tried = self.check_discarded(e, None);
                    self.trial = false;
                    if tried.is_ok() {
                        return Ok(());
                    }
                    *self = checker;
                    *e = line;
                    return self.check_expr(e, None).map(|_| ());
                }
                if !discard || repl {
                    self.check_expr(e, None).map(|_| ())
                } else {
                    self.check_discarded(e, None)
                }
            }
        }
    }

    /// The function definition `def`, to be filled in by the checker. Outside
    /// a REPL trial nothing else holds it; in one, the kept original may
    /// still share it, so it's copied first.
    fn own_def<'a>(&self, def: &'a mut Arc<FnDef>) -> &'a mut FnDef {
        if self.trial {
            Arc::make_mut(def)
        } else {
            Arc::get_mut(def).expect("unshared AST")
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
            ExprKind::Match { value, arms } => {
                let span = e.span;
                self.check_match(value, arms, span, None, Some(fn_name))
                    .map(|_| ())
            }
            // `Some(v) => xs.push(v)`: a statement, as in a block.
            ExprKind::Call { callee, .. } if is_method_syntax(callee) => {
                let span = e.span;
                let call = std::mem::replace(
                    e,
                    Expr {
                        kind: ExprKind::Bool(false),
                        span,
                    },
                );
                e.kind = ExprKind::Block(Block {
                    stmts: vec![Stmt {
                        kind: StmtKind::Expr(call),
                        span,
                    }],
                    span,
                });
                let ExprKind::Block(b) = &mut e.kind else {
                    unreachable!()
                };
                self.check_block(b, false, None, fn_name).map(|_| ())
            }
            _ => {
                let t = self.check_expr(e, None)?;
                self.discarded_value(e, &t, fn_name)
            }
        }
    }

    /// `e`, already checked as type `t`, is a statement: only `()` may be
    /// thrown away.
    fn discarded_value(&mut self, e: &Expr, t: &Ty, fn_name: Option<&str>) -> CResult<()> {
        if self.tt.is_unit(t) {
            return Ok(());
        }
        if let Ty::Var(_) = self.tt.resolve(t) {
            // E.g. a call to a function checked later: decide at the end.
            let callee = match &e.kind {
                ExprKind::Call { callee, .. } => match &callee.kind {
                    ExprKind::Var { name, .. } => Some(name.clone()),
                    _ => None,
                },
                _ => None,
            };
            self.deferred_unused.push(DeferredUnused {
                ty: t.clone(),
                span: e.span,
                fn_name: fn_name.map(str::to_string),
                callee,
            });
            return Ok(());
        }
        Err(self.unused_error(e, t, fn_name))
    }

    /// A method call on its own line, `place.f(args)`, changes the value
    /// it's called on: it means `place = f(place, args)`, so `xs.push(x)`
    /// and `p.items.push(x)` add to the array in place. (Its result would
    /// otherwise be unused, which is an error.) Returns `false` if `stmt`
    /// isn't a method call; otherwise checks it, rewriting it to that
    /// assignment when the function returns a value. `repl`: a line typed
    /// at the REPL's top level, whose value is shown when it isn't an
    /// update.
    fn method_statement(
        &mut self,
        stmt: &mut Stmt,
        fn_name: Option<&str>,
        repl: bool,
    ) -> CResult<bool> {
        let StmtKind::Expr(e) = &mut stmt.kind else {
            return Ok(false);
        };
        let ExprKind::Call { callee, .. } = &e.kind else {
            return Ok(false);
        };
        let ExprKind::Field { name, .. } = &callee.kind else {
            return Ok(false);
        };
        if !is_method_syntax(callee) {
            return Ok(false);
        }
        let method = name.clone();
        // A statement inside the arguments (a lambda's block) saves and
        // restores this, so nested statements don't mix up their calls.
        let outer = self.statement_call.replace((e.span, None));
        let t = self.check_expr(e, None);
        let rewritten = std::mem::replace(&mut self.statement_call, outer).and_then(|(_, tt)| tt);
        let t = t?;
        let Some(tt) = rewritten else {
            // A function stored in a field, or a module's function.
            if !repl {
                self.discarded_value(e, &t, fn_name)?;
            }
            return Ok(true);
        };
        if self.tt.is_unit(&t) {
            return Ok(true);
        }
        let ExprKind::Call { args, .. } = &e.kind else {
            unreachable!("still a call")
        };
        match update_place(&args[0]) {
            Some(true) => {}
            _ if repl => return Ok(true),
            None => return Err(self.unused_error(e, &t, fn_name)),
            Some(false) => {
                return err(
                    format!("`.{method}(...)` on its own line changes the value it's called on, but its index calls a function here, which could pick a different element after the call: put the index in a variable first (`let i = ...`)"),
                    args[0].span,
                )
            }
        }
        if self.tt.unify(&t, &tt).is_err() {
            if repl {
                return Ok(true);
            }
            let (got, want) = (self.show(&t), self.show(&tt));
            return err(
                format!("the result of `.{method}(...)` ({got}) is unused: use it, or discard it with `let _ = ...` (on its own line, a method call changes the value it's called on only when it returns the same type, here {want})"),
                e.span,
            );
        }
        let mut target = args[0].clone();
        let pt = match self.check_assign_target(&mut target) {
            Ok(pt) => pt,
            // At the REPL, a value that can't be changed (a `let`) is shown.
            Err(_) if repl => return Ok(true),
            Err(mut err) => {
                err.notes.push(format!(
                    "on its own line, `.{method}(...)` changes the value it's called on: it's the same as `x = {method}(x, ...)`"
                ));
                return Err(err);
            }
        };
        let span = e.span;
        let mut value = std::mem::replace(
            e,
            Expr {
                kind: ExprKind::Bool(false),
                span,
            },
        );
        self.fit(&mut value, &t, &pt)?;
        let grows = self.grows(&pt, &target, &value);
        stmt.kind = StmtKind::Assign {
            target,
            value,
            grows,
        };
        Ok(true)
    }

    /// Can `target = value` grow an array in place? (`t`: its type)
    fn grows(&self, t: &Ty, target: &Expr, value: &Expr) -> bool {
        let is_concat = |name: &str, _| self.global_name(name) == "std.list.concat";
        matches!(self.tt.resolve(t), Ty::Array(_))
            && crate::place::growth(target, value, is_concat).is_some()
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
                res: Res::Builtin(b),
            } = &callee.kind
            {
                if b.only_computes() {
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
                if let Ty::Coll(Coll::Map, args) = self.tt.resolve(&t) {
                    // `m[k] = v` adds the key or replaces its value.
                    self.check_against(index, &args[0])?;
                    return Ok(args[1].clone());
                }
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
            Ty::Enum(id, _) => err(
                format!(
                    "`{}` is an enum: use `match` to get at the data inside its variants",
                    self.tt.enums[id as usize].name
                ),
                span,
            ),
            Ty::Struct(id, args) => {
                let s = &self.tt.structs[id as usize];
                let map: Vec<(u32, Ty)> = s.params.iter().copied().zip(args).collect();
                match s.fields.iter().position(|(n, _)| n == name) {
                    Some(i) => Ok((i as u32, self.tt.subst(&s.fields[i].1, &map))),
                    None => {
                        let names: Vec<&str> = s.fields.iter().map(|(n, _)| n.as_str()).collect();
                        err(
                            format!("`{}` has no field `{name}` (fields: {})", s.name, names.join(", ")),
                            span,
                        )
                    }
                }
            }
            Ty::Tuple(ts) => match name.parse::<usize>() {
                Ok(i) if i < ts.len() => Ok((i as u32, ts[i].clone())),
                Ok(_) => err(
                    format!(
                        "`{}` has {} values, so `.{name}` doesn't exist (use `.0` to `.{}`)",
                        self.show(&Ty::Tuple(ts.clone())),
                        ts.len(),
                        ts.len() - 1
                    ),
                    span,
                ),
                Err(_) => err(
                    format!(
                        "`{}` is a tuple: get its values with `.0`, `.1`, ... or `let (a, b) = ...`",
                        self.show(&Ty::Tuple(ts.clone()))
                    ),
                    span,
                ),
            },
            Ty::Var(_) => err(
                format!("can't tell what type this is, so `.{name}` can't be checked; add a type annotation"),
                span,
            ),
            other if name.parse::<usize>().is_ok() => err(
                format!("{} isn't a tuple, so it has no `.{name}`", self.an(&other)),
                span,
            ),
            other => err(format!("{} has no fields", self.an(&other)), span),
        }
    }

    /// Element type when looping over / mapping an array, string or range.
    fn elem_of(&mut self, t: &Ty, span: Span, what: &'static str) -> CResult<Ty> {
        match self.tt.resolve(t) {
            Ty::Array(e) => Ok(*e),
            Ty::Str => Ok(Ty::Str),
            Ty::Range => Ok(Ty::Int),
            // A map gives its `(key, value)` pairs, a set its values.
            Ty::Coll(Coll::Map, args) => Ok(Ty::Tuple(args)),
            Ty::Coll(Coll::Set, mut args) => Ok(args.remove(0)),
            // Not known yet, e.g. a lambda's parameter: it may still turn out
            // to be a map or a string, whose elements differ, so the element
            // type is settled once the whole program is checked.
            Ty::Var(_) if what != "index into" && what != "push onto" => {
                self.tt
                    .restrict(t, K_ITER)
                    .map_err(|m| FlockError::check(format!("cannot {what} this: {m}"), span))?;
                let elem = self.tt.fresh();
                self.pending_elems.push(PendingElem {
                    container: t.clone(),
                    elem: elem.clone(),
                    span,
                    what,
                });
                Ok(elem)
            }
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
                    "cannot {what} {} (use an array, range, string, map or set)",
                    self.an(&other)
                ),
                span,
            ),
        }
    }

    /// Settles the element types `elem_of` left open: once the value's type
    /// is known, its elements must fit how they were used. One still
    /// unknown at the end is taken to be an array, as before.
    fn solve_pending_elems(&mut self) -> CResult<()> {
        let mut pending = std::mem::take(&mut self.pending_elems);
        while !pending.is_empty() {
            // Known ones first: settling one can make another known.
            let i = pending
                .iter()
                .position(|p| !matches!(self.tt.resolve(&p.container), Ty::Var(_)))
                .unwrap_or(0);
            let p = pending.remove(i);
            let found = match self.tt.resolve(&p.container) {
                Ty::Var(_) => {
                    let arr = Ty::Array(Box::new(p.elem.clone()));
                    self.tt
                        .unify(&p.container, &arr)
                        .map_err(|_| FlockError::check("expected an array", p.span))?;
                    continue;
                }
                known => self.elem_of(&known, p.span, p.what)?,
            };
            if self.tt.unify(&found, &p.elem).is_err() {
                let (c, f, u) = (self.an(&p.container), self.show(&found), self.show(&p.elem));
                return err(
                    format!("this is {c}, whose elements are {f}, but they're used as {u} here"),
                    p.span,
                );
            }
        }
        Ok(())
    }

    /// The check for another module's variants (`hidden_variant`), for the
    /// patterns whose type wasn't known when they were checked. In the REPL a
    /// later entry can still settle it.
    fn check_pending_binds(&mut self) -> CResult<()> {
        for p in std::mem::take(&mut self.pending_binds) {
            if let Ty::Var(_) = self.tt.resolve(&p.ty) {
                if self.repl {
                    self.pending_binds.push(p);
                }
                continue;
            }
            self.module = p.module;
            let found = self.hidden_variant(&p.name, &p.ty);
            self.module = None;
            if let Some(what) = found {
                return err(what, p.span);
            }
        }
        Ok(())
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
        // A block that always leaves (by `return`, `break` or `continue`)
        // never produces a value, so it fits whatever type is expected (like
        // `if c { return 1 } else { x }` or `None => { break }`).
        if r.is_ok() && used && always_leaves(block) {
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
                StmtKind::Expr(_) if last => {
                    if !self.method_statement(stmt, fn_name, false)? {
                        let StmtKind::Expr(e) = &mut stmt.kind else {
                            unreachable!()
                        };
                        self.check_discarded(e, fn_name)?;
                    }
                }
                _ => {
                    self.check_stmt(stmt, true)?;
                }
            }
        }
        // In the REPL, a runtime error keeps the top level's variables for
        // the next entry, so a value moved out of one must not be left
        // behind: no write-backs there.
        if !(self.repl && self.ctxs.len() == 1) {
            crate::place::mark_write_backs(&mut block.stmts);
        }
        Ok(ty)
    }

    fn check_fn(&mut self, def: &mut FnDef) -> CResult<()> {
        let name = def.name.clone().unwrap_or_default();
        if def.intrinsic {
            // Implemented in Rust: nothing to check but its signature.
            def.native = Extern::stored(&name);
            def.frame_size = def.params.len() as u32;
            return Ok(());
        }
        let Some(Ty::Fn(params, ret)) = self.fn_sigs.get(&def.global).cloned() else {
            unreachable!("every function's signature is computed before its body")
        };
        let mut ctx = Ctx::new(CtxKind::Fn, Some(name.clone()), (*ret).clone());
        // `T` in annotations inside a generic function.
        self.type_scope = self
            .fn_type_params
            .get(&def.global)
            .cloned()
            .unwrap_or_default();
        for (p, t) in def.params.iter().zip(params.iter()) {
            self.not_a_variant(&p.name, "a parameter", p.span)?;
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
        self.type_scope.clear();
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
            self.not_a_variant(&p.name, "a parameter", p.span)?;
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
        if self.prechecked.as_ref().is_some_and(|(s, _)| *s == e.span) {
            return Ok(self.prechecked.take().expect("checked above").1);
        }
        if self.is_builtin_call(e, "type_of") {
            return self.check_type_of(e);
        }
        self.resolve_qualified(e)?;
        self.wrap_zero_typed_value(e);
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
                let r = match *res {
                    // `Shape.Circle`, already resolved.
                    Res::Variant(e, v) => Res::Variant(e, v),
                    _ => {
                        let (r, t, _) = self.lookup(name, span)?;
                        *res = r;
                        if !matches!(r, Res::Variant(..)) {
                            if let Res::Builtin(b) = r {
                                return self.builtin_value_type(b.name(), expected, span);
                            }
                            return Ok(t);
                        }
                        r
                    }
                };
                let Res::Variant(e, v) = r else {
                    unreachable!()
                };
                let (t, fields) = self.variant_types(e, v, span);
                if !fields.is_empty() {
                    let vi = &self.tt.enums[e as usize].variants[v as usize];
                    let example = match &vi.layout.field_names {
                        Some(names) => format!(
                            "{name} {{ {} }}",
                            names
                                .iter()
                                .map(|n| format!("{n}: ..."))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        None => format!("{name}({})", vec!["..."; fields.len()].join(", ")),
                    };
                    return err(
                        format!("`{name}` holds data: build one with `{example}`"),
                        span,
                    );
                }
                Ok(t)
            }
            ExprKind::Interp(pieces) => {
                // Any value can go in a string, printed as `show` prints it,
                // except a future anywhere in it: that's almost always a
                // missing `await`. (`show(f)` and `str(f)` still print one.)
                for p in pieces.iter_mut() {
                    let t = self.check_expr(p, None)?;
                    self.no_future_in_string(&t, p.span)?;
                    // A type not known yet (a lambda's parameter) is checked
                    // again once the whole program is.
                    self.interp_checks.push((t, p.span));
                }
                Ok(Ty::Str)
            }
            ExprKind::MapLit(entries) => {
                if let Some(Ty::Coll(Coll::Map, args)) = expected.map(|t| self.tt.resolve(t)) {
                    let (k, v) = (args[0].clone(), args[1].clone());
                    for (key, value) in entries.iter_mut() {
                        self.check_against(key, &k)?;
                        self.check_against(value, &v)?;
                    }
                    self.key_type(&k, span)?;
                    return Ok(Ty::Coll(Coll::Map, vec![k, v]));
                }
                let k = self.tt.fresh();
                let mut types = Vec::with_capacity(entries.len());
                for (key, value) in entries.iter_mut() {
                    self.check_against(key, &k)?;
                    types.push(self.check_expr(value, None)?);
                }
                self.key_type(&k, span)?;
                // Mixing int and float values gives float values, as in an
                // array literal.
                let has_float = types.iter().any(|t| self.tt.resolve(t) == Ty::Float);
                let v = match types.first() {
                    _ if has_float => Ty::Float,
                    Some(t) => t.clone(),
                    None => self.tt.fresh(),
                };
                for ((_, value), t) in entries.iter_mut().zip(types.iter()) {
                    if has_float && self.tt.resolve(t) == Ty::Int {
                        wrap_to_float(value);
                    } else if self.tt.unify(t, &v).is_err() {
                        return Err(self.mismatch(&v, t, value.span));
                    }
                }
                Ok(Ty::Coll(Coll::Map, vec![k, v]))
            }
            ExprKind::Tuple(items) => {
                // Where a tuple type is expected, each value is checked
                // against its part (so ints become floats where needed).
                if let Some(Ty::Tuple(ts)) = expected.map(|t| self.tt.resolve(t)) {
                    if ts.len() == items.len() {
                        for (item, t) in items.iter_mut().zip(ts.iter()) {
                            self.check_against(item, t)?;
                        }
                        return Ok(Ty::Tuple(ts));
                    }
                }
                let mut ts = Vec::new();
                for item in items.iter_mut() {
                    ts.push(self.check_expr(item, None)?);
                }
                Ok(Ty::Tuple(ts))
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
                if let Ty::Coll(c, args) = self.tt.resolve(&t) {
                    return match c {
                        Coll::Map => {
                            self.check_against(index, &args[0])?;
                            Ok(args[1].clone())
                        }
                        Coll::Set => err(
                            "sets have no order to index by: use `contains(s, x)`, or loop over the set",
                            span,
                        ),
                    };
                }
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
                variant,
            } => {
                // `geo.Rect { ... }` (a module's variant) and
                // `geo.Shape.Rect { ... }` aren't structs.
                let struct_id = match name.split_once('.') {
                    Some((_, rest)) if rest.contains('.') => None,
                    Some((alias, rest))
                        if !self.is_local(alias)
                            && !self.module_variants(alias, rest).is_empty() =>
                    {
                        None
                    }
                    _ => self.struct_ids.get(&self.type_name(name, span)?).copied(),
                };
                let Some(id) = struct_id else {
                    // An enum variant with named fields: `Rect { width: 4.0, ... }`.
                    let found = match name.rsplit_once('.') {
                        Some((q, v)) => Some(self.qualified_variant(q, v, None, span)?),
                        None => self.variant_by_name(name, None, span)?,
                    };
                    let Some((en, v)) = found else {
                        return err(format!("unknown struct `{name}`"), span);
                    };
                    let (t, ftys) = self.variant_types(en, v, span);
                    self.expect_result(&t, expected);
                    let vl = self.tt.enums[en as usize].variants[v as usize]
                        .layout
                        .clone();
                    let Some(names) = vl.field_names.clone() else {
                        return err(
                            format!(
                                "`{}` holds unnamed values: build one with `{}({})`",
                                vl.name,
                                vl.name,
                                vec!["..."; vl.arity as usize].join(", ")
                            ),
                            span,
                        );
                    };
                    for (fname, _, fspan) in fields.iter() {
                        if !names.contains(fname) {
                            return err(format!("`{}` has no field `{fname}`", vl.name), *fspan);
                        }
                    }
                    for fname in &names {
                        if !fields.iter().any(|(n, _, _)| n == fname) {
                            return err(format!("missing field `{fname}` in `{}`", vl.name), span);
                        }
                    }
                    positions.clear();
                    for (fname, value, _) in fields.iter_mut() {
                        let pos = names.iter().position(|n| n == fname).expect("checked");
                        self.check_against(value, &ftys[pos])?;
                        positions.push(pos as u32);
                    }
                    *variant = Some(vl);
                    return Ok(t);
                };
                let info = self.tt.structs[id as usize].clone();
                let map = self.tt.instantiate(&info.params);
                self.note_params(&map, span);
                let t = Ty::Struct(id, map.iter().map(|(_, t)| t.clone()).collect());
                self.expect_result(&t, expected);
                let info = StructInfo {
                    fields: info
                        .fields
                        .iter()
                        .map(|(n, t)| (n.clone(), self.tt.subst(t, &map)))
                        .collect(),
                    ..info
                };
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
                Ok(t)
            }
            ExprKind::Call { callee, args } => {
                self.method_call(callee, args, span)?;
                let t = self.check_call(callee, args, expected, span);
                self.prechecked = None;
                self.method_arity = None;
                let t = t?;
                self.add_zero_type(callee, args, &t, span);
                self.note_update(callee, args, span);
                Ok(t)
            }
            ExprKind::Pod { kind, callee, args } => {
                // `pod[thread] xs.sum()`: the method's function.
                self.method_call(callee, args, span)?;
                // `pod[gpu] geo.f(x)`: find the module's function first.
                self.resolve_qualified(callee)?;
                if let ExprKind::Var { name, .. } = &callee.kind {
                    if !self.is_local(name) {
                        if let Some(g) = self
                            .globals
                            .get(&self.global_name(name))
                            .filter(|g| g.is_fn)
                        {
                            self.pod_fns.push((g.slot, span));
                        }
                    }
                }
                if *kind == PodKind::Gpu {
                    // The function itself is compiled for the GPU once the
                    // whole program is checked (see `compile_gpu_calls`).
                    if let ExprKind::Var { name, .. } = &callee.kind {
                        if self.is_local(name) {
                            return err(
                                format!("pod[gpu] runs a function declared with `fn`, but `{name}` here is a local variable{}", if self.globals.get(&self.global_name(name)).is_some_and(|g| g.is_fn) { format!(" (it hides the function `{name}`; rename one of them)") } else { String::new() }),
                                callee.span,
                            );
                        }
                    }
                    let slot = match &callee.kind {
                        ExprKind::Var { name, .. } => self
                            .globals
                            .get(&self.global_name(name))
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
                        self.type_of_check(&t, span)?;
                        self.type_of_types.push(t);
                        self.type_of_spans.push(span);
                        let arg_span = arg.span;
                        args.push(Expr {
                            kind: ExprKind::TypeOf {
                                arg: Box::new(arg),
                                id: self.type_of_types.len() as u32 - 1,
                            },
                            span: arg_span,
                        });
                        *name = "str".to_string();
                        *res = Res::Builtin(Builtin::Str);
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
                let t = self.check_call_in(callee, args, None, span, true);
                self.prechecked = None;
                self.method_arity = None;
                let t = t.map_err(|mut e| {
                    // Only calls of functions wait for future arguments.
                    if builtin && e.message.contains("Future[") {
                        e.notes.push(
                            "a pod waits for future arguments only when it calls a function: `await` the future first, or put the call in a function (`fn f(xs: [int]) -> [int] { return map(xs, ...) }`) and run `pod[...] f(future)`".into(),
                        );
                    }
                    e
                })?;
                // `pod[thread] list.sum(xs)` needs the hidden type argument too.
                // (Not on the GPU: there `list.sum` isn't allowed anyway.)
                if *kind != PodKind::Gpu {
                    self.add_zero_type(callee, args, &t, span);
                }
                if *kind == PodKind::Isolated {
                    // What is actually sent: generic parameters are known now.
                    let sent = std::mem::take(&mut self.pod_arg_types);
                    for (ty, a) in sent.iter().zip(args.iter()) {
                        if let Some(what) = self.unsendable(ty) {
                            return err(
                                format!(
                                    "this value ({}) holds {}, which can't be sent to an isolated pod{}",
                                    self.show(ty),
                                    what.a(),
                                    what.instead()
                                ),
                                a.span,
                            );
                        }
                    }
                    if let Some(what) = self.unsendable(&t) {
                        return err(
                            format!(
                                "this pod's result ({}) holds {}, which can't come back from an isolated pod",
                                self.show(&t),
                                what.a()
                            ),
                            span,
                        );
                    }
                }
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
                let def = self.own_def(def);
                self.check_lambda(def, expected, span)
            }
            ExprKind::Match { value, arms } => self.check_match(value, arms, span, expected, None),
            ExprKind::Try(inner) => self.check_try(inner, span),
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
    /// can't contain a future, a mailbox or a `Shared`. (For lambdas and other values this is
    /// checked when the pod starts.)
    fn check_sendable_call(&mut self, callee: &Expr, args: &[Expr]) -> CResult<()> {
        let ExprKind::Var { name, .. } = &callee.kind else {
            return Ok(());
        };
        // A local (a lambda) can hide a global of the same name; its types
        // are checked after the call, from what is actually sent.
        if self.is_local(name) {
            return Ok(());
        }
        let Some(g) = self.globals.get(&self.global_name(name)) else {
            return Ok(());
        };
        let Ty::Fn(params, ret) = self.tt.zonk(&g.ty) else {
            return Ok(());
        };
        for (p, a) in params.iter().zip(args) {
            if let Some(what) = self.unsendable(p) {
                return err(
                    format!(
                        "{} can't be sent to an isolated pod{}",
                        what.a(),
                        what.instead()
                    ),
                    a.span,
                );
            }
        }
        if let Some(what) = self.unsendable(&ret) {
            return err(
                format!(
                    "`{name}` returns {}, which can't come back from an isolated pod",
                    what.a()
                ),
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
        self.resolve_qualified(callee)?;
        if let ExprKind::Var { name, res } = &mut callee.kind {
            let r = match *res {
                Res::Variant(e, v) => Res::Variant(e, v),
                _ => {
                    let (r, t, _) = self.lookup(name, callee.span)?;
                    *res = r;
                    if let Res::Variant(..) = r {
                        r
                    } else {
                        if let Res::Builtin(b) = r {
                            let t = self.builtin_call(b.name(), args, expected, span);
                            // `pod_arg_types` must describe this call, not
                            // the last pod call inside its arguments. Built-in
                            // argument types aren't recorded.
                            self.pod_arg_types.clear();
                            return t;
                        }
                        let what = format!("`{name}`");
                        return self.call_type_in(&t, args, expected, span, &what, pod);
                    }
                }
            };
            let Res::Variant(e, v) = r else {
                unreachable!()
            };
            let name = name.clone();
            if pod {
                return err(
                    format!("`{name}(...)` builds a value, there's nothing to run in a pod: remove `pod[...]`"),
                    span,
                );
            }
            return self.variant_call(e, v, &name, args, expected, span);
        }
        let t = self.check_expr(callee, None)?;
        self.call_type_in(&t, args, expected, span, "this function", pod)
    }

    /// `match value { arms }`. `discard`: the result isn't used (`Some(fn
    /// name)` when it ends a function body), so arms may be statements.
    fn check_match(
        &mut self,
        value: &mut Expr,
        arms: &mut [Arm],
        span: Span,
        expected: Option<&Ty>,
        discard: Option<Option<&str>>,
    ) -> CResult<Ty> {
        let vt = self.check_expr(value, None)?;
        // Each arm's type; the first arm's type is the hint for the rest.
        let mut types: Vec<Ty> = Vec::new();
        for arm in arms.iter_mut() {
            self.ctx().scopes.push(HashMap::new());
            let hint = expected.cloned().or_else(|| types.first().cloned());
            let r = self.check_arm(arm, &vt, hint.as_ref(), discard);
            self.ctx().scopes.pop();
            if let Some(t) = r? {
                types.push(t);
            }
        }
        self.check_exhaustive(&vt, arms, span)?;
        if discard.is_some() || types.is_empty() {
            return Ok(Ty::Unit);
        }
        let is = |this: &Self, t: &Ty, want: Ty| this.tt.resolve(t) == want;
        // As with `if`: next to an f32 arm (or where an f32 is expected),
        // number literals become f32s.
        let f32_arm = types.iter().position(|t| is(self, t, Ty::F32));
        if f32_arm.is_some() || expected.is_some_and(|t| is(self, t, Ty::F32)) {
            let literal = |body: &mut Expr| -> bool {
                match &mut body.kind {
                    ExprKind::Block(b) => block_tail(b).is_some_and(|e| is_number_literal(e)),
                    _ => is_number_literal(body),
                }
            };
            let all = arms
                .iter_mut()
                .zip(types.iter())
                .all(|(a, t)| self.tt.resolve(t) == Ty::F32 || literal(&mut a.body));
            if all {
                for (arm, t) in arms.iter_mut().zip(types.iter()) {
                    if self.tt.resolve(t) != Ty::F32 {
                        let tail = match &mut arm.body.kind {
                            ExprKind::Block(b) => block_tail(b),
                            _ => Some(&mut arm.body),
                        };
                        wrap(tail.expect("a literal"), ExprKind::ToF32);
                    }
                }
                return Ok(Ty::F32);
            }
        }
        // All arms give the same type, except that int arms next to a float
        // arm (or where a float is expected) become floats, as with `if`.
        let numeric = types
            .iter()
            .all(|t| matches!(self.tt.resolve(t), Ty::Int | Ty::Float | Ty::Var(_)));
        let wants_float = numeric
            && (expected.is_some_and(|t| is(self, t, Ty::Float))
                || types.iter().any(|t| is(self, t, Ty::Float)));
        let target_arm = if wants_float {
            types.iter().position(|t| is(self, t, Ty::Float))
        } else {
            None
        }
        .unwrap_or(0);
        let target = if wants_float {
            Ty::Float
        } else {
            types[0].clone()
        };
        let target_line = crate::modules::real_line(arms[target_arm].span);
        for (arm, t) in arms.iter_mut().zip(types.iter()) {
            if self.fit(&mut arm.body, t, &target).is_err() {
                return err(
                    format!(
                        "this arm gives {}, but the arm on line {} gives {}: every arm of a `match` must give the same type",
                        self.an(t),
                        target_line,
                        self.an(&target)
                    ),
                    arm.body.span,
                );
            }
        }
        Ok(target)
    }

    /// Checks one arm: its pattern, guard and body. Returns the body's type,
    /// or `None` when the `match` is a statement whose value is unused.
    fn check_arm(
        &mut self,
        arm: &mut Arm,
        vt: &Ty,
        hint: Option<&Ty>,
        discard: Option<Option<&str>>,
    ) -> CResult<Option<Ty>> {
        self.check_pattern(&mut arm.pattern, vt)?;
        let mut names = Vec::new();
        bound_names(&arm.pattern, &mut names);
        for (i, (name, span)) in names.iter().enumerate() {
            if names[..i].iter().any(|(n, _)| n == name) {
                return err(
                    format!("`{name}` is bound twice in this pattern: give each value its own name (or `_` to skip it)"),
                    *span,
                );
            }
        }
        if let Some(g) = &mut arm.guard {
            self.check_cond(g, "a `match` guard (`if ...`)")?;
        }
        if let Some(fn_name) = discard {
            self.check_discarded(&mut arm.body, fn_name)?;
            return Ok(None);
        }
        Ok(Some(self.check_expr(&mut arm.body, hint)?))
    }

    /// Check a pattern against the type of the value being matched, and
    /// declare the names it binds.
    fn check_pattern(&mut self, p: &mut Pattern, t: &Ty) -> CResult<()> {
        let span = p.span;
        // A bare name that is a variant without data: a variant pattern.
        if let PatternKind::Bind { name, .. } = &p.kind {
            if let Some((e, v)) = self.variant_by_name(name, Some(t), span)? {
                let vi = &self.tt.enums[e as usize].variants[v as usize];
                if vi.layout.arity > 0 {
                    let example = match &vi.layout.field_names {
                        Some(_) => format!("{name} {{ .. }}"),
                        None => {
                            format!("{name}({})", vec!["_"; vi.layout.arity as usize].join(", "))
                        }
                    };
                    return err(
                        format!("`{name}` holds data: match it with `{example}`"),
                        span,
                    );
                }
                p.kind = PatternKind::Variant {
                    qualifier: None,
                    name: name.clone(),
                    args: VariantPats::Unit,
                    resolved: (e, v),
                };
            } else if let Some(what) = self.hidden_variant(name, t) {
                // As a new variable it would match everything.
                return err(what, span);
            } else if let Ty::Var(_) = self.tt.resolve(t) {
                self.pending_binds.push(PendingBind {
                    name: name.clone(),
                    ty: t.clone(),
                    span,
                    module: self.module.clone(),
                });
            }
        }
        let simple = |this: &mut Self, want: Ty, what: &str| -> CResult<()> {
            if this.tt.unify(t, &want).is_err() {
                return err(
                    format!(
                        "this pattern is {what}, but the value being matched is {}",
                        this.an(t)
                    ),
                    span,
                );
            }
            Ok(())
        };
        match &mut p.kind {
            PatternKind::Wildcard => Ok(()),
            PatternKind::Bind { name, slot } => {
                *slot = self.declare_local(name, t.clone(), false);
                Ok(())
            }
            PatternKind::Int(_) => simple(self, Ty::Int, "an int"),
            PatternKind::Range(a, b) => {
                if a >= b {
                    return err(
                        format!("the range `{a}..{b}` is empty (the end is excluded)"),
                        span,
                    );
                }
                simple(self, Ty::Int, "a range of ints")
            }
            PatternKind::Str(_) => simple(self, Ty::Str, "a str"),
            PatternKind::Bool(_) => simple(self, Ty::Bool, "a bool"),
            PatternKind::Tuple(parts) => {
                let ts = match self.tt.resolve(t) {
                    Ty::Tuple(ts) => ts,
                    Ty::Var(_) => {
                        let ts: Vec<Ty> = parts.iter().map(|_| self.tt.fresh()).collect();
                        if self.tt.unify(t, &Ty::Tuple(ts.clone())).is_err() {
                            return err(
                                "this pattern is a tuple, but the value being matched isn't",
                                span,
                            );
                        }
                        ts
                    }
                    other => {
                        return err(
                            format!(
                                "this pattern is a tuple, but the value being matched is {}",
                                self.an(&other)
                            ),
                            span,
                        )
                    }
                };
                if ts.len() != parts.len() {
                    return err(
                        format!(
                            "this pattern has {} parts, but the tuple has {}",
                            parts.len(),
                            ts.len()
                        ),
                        span,
                    );
                }
                for (p, t) in parts.iter_mut().zip(ts.iter()) {
                    self.check_pattern(p, t)?;
                }
                Ok(())
            }
            PatternKind::Or(alts) => {
                for a in alts.iter_mut() {
                    self.check_pattern(a, t)?;
                    if binds_names(a) {
                        return err(
                            "patterns joined with `|` can't name values (use `_`, or write separate arms)",
                            a.span,
                        );
                    }
                }
                Ok(())
            }
            PatternKind::Variant {
                qualifier,
                name,
                args,
                resolved,
            } => {
                let (e, v) = match qualifier {
                    Some(q) => self.qualified_variant(q, name, Some(t), span)?,
                    None => match self.variant_by_name(name, Some(t), span)? {
                        Some(found) => found,
                        None if self.struct_ids.contains_key(name.as_str()) => {
                            return err(
                                format!("`{name}` is a struct: a pattern can't take it apart (use a name, e.g. `p`, and read `p.field`)"),
                                span,
                            )
                        }
                        None => {
                            let what = self.hidden_variant(name, t);
                            let what = what.unwrap_or(format!("unknown variant `{name}`"));
                            return err(what, span);
                        }
                    },
                };
                *resolved = (e, v);
                let (et, ftys) = self.variant_types(e, v, span);
                if self.tt.unify(t, &et).is_err() {
                    let en = self.tt.enums[e as usize].name.clone();
                    return err(
                        format!(
                            "`{name}` is a variant of `{en}`, but the value being matched is {}",
                            self.an(t)
                        ),
                        span,
                    );
                }
                let vl = self.tt.enums[e as usize].variants[v as usize]
                    .layout
                    .clone();
                match args {
                    VariantPats::Unit => {
                        if vl.arity > 0 {
                            let example = match &vl.field_names {
                                Some(_) => format!("{name} {{ .. }}"),
                                None => {
                                    format!("{name}({})", vec!["_"; vl.arity as usize].join(", "))
                                }
                            };
                            return err(
                                format!("`{name}` holds data: match it with `{example}`"),
                                span,
                            );
                        }
                        Ok(())
                    }
                    VariantPats::Positional(pats) => {
                        if let Some(names) = &vl.field_names {
                            return err(
                                format!(
                                    "`{name}` has named fields: match it with `{name} {{ {} }}`",
                                    names.join(", ")
                                ),
                                span,
                            );
                        }
                        if pats.len() != ftys.len() {
                            return err(
                                format!(
                                    "`{name}` holds {} value{}, but this pattern has {}",
                                    ftys.len(),
                                    plural(ftys.len()),
                                    pats.len()
                                ),
                                span,
                            );
                        }
                        for (sub, ft) in pats.iter_mut().zip(ftys.iter()) {
                            self.check_pattern(sub, ft)?;
                        }
                        Ok(())
                    }
                    VariantPats::Named { fields, rest } => {
                        let Some(names) = vl.field_names.clone() else {
                            return err(
                                format!(
                                    "`{name}` holds unnamed values: match it with `{name}({})`",
                                    vec!["_"; vl.arity as usize].join(", ")
                                ),
                                span,
                            );
                        };
                        for (fname, sub, index) in fields.iter_mut() {
                            let Some(i) = names.iter().position(|n| n == fname) else {
                                return err(
                                    format!(
                                        "`{name}` has no field `{fname}` (fields: {})",
                                        names.join(", ")
                                    ),
                                    sub.span,
                                );
                            };
                            *index = i as u32;
                            self.check_pattern(sub, &ftys[i])?;
                        }
                        if !*rest {
                            let missing: Vec<&String> = names
                                .iter()
                                .filter(|n| !fields.iter().any(|(f, _, _)| f == *n))
                                .collect();
                            if !missing.is_empty() {
                                let m: Vec<String> =
                                    missing.iter().map(|n| format!("`{n}`")).collect();
                                return err(
                                    format!(
                                        "this pattern doesn't mention {} of `{name}` (add {}, or end with `..` to skip the rest)",
                                        m.join(", "),
                                        if missing.len() == 1 { "it" } else { "them" }
                                    ),
                                    span,
                                );
                            }
                        }
                        Ok(())
                    }
                }
            }
        }
    }

    /// Every possible value must fit some arm, and no arm may come after
    /// arms that already cover everything it could match.
    fn check_exhaustive(&self, t: &Ty, arms: &[Arm], span: Span) -> CResult<()> {
        // An arm after one that matches anything is never reached.
        let mut all_at: Option<usize> = None;
        for arm in arms {
            if let Some(line) = all_at {
                return err(
                    format!("this arm is never reached: the arm on line {line} already matches everything"),
                    arm.span,
                );
            }
            if arm.guard.is_none() && self.irrefutable(&arm.pattern) {
                all_at = Some(crate::modules::real_line(arm.span));
            }
        }
        let resolved = self.tt.resolve(t);
        // A variant handled twice in full is unreachable the second time.
        if let Ty::Enum(e, _) = &resolved {
            let info = &self.tt.enums[*e as usize];
            let mut done = vec![None::<usize>; info.variants.len()];
            for arm in arms.iter().filter(|a| a.guard.is_none()) {
                let covered = self.covered_variants(&arm.pattern);
                // Only when the arm adds nothing: every alternative is a
                // whole variant that's already handled. (`Red | Green`
                // after `Red` still handles `Green`; `None | Some(1)` after
                // `None` handles `Some(1)`. `useful` below judges those.)
                let mut alts = Vec::new();
                flatten_or(&arm.pattern, &mut alts);
                let whole = alts.iter().all(|a| !self.covered_variants(a).is_empty());
                // `Red | Red`: the second one is never used.
                let mut in_arm: Vec<u32> = Vec::new();
                for alt in &alts {
                    for v in self.covered_variants(alt) {
                        if in_arm.contains(&v) {
                            return err(
                                format!(
                                    "`{}` is listed twice in this arm",
                                    info.variants[v as usize].name
                                ),
                                alt.span,
                            );
                        }
                        in_arm.push(v);
                    }
                }
                if let Some(line) = covered
                    .iter()
                    .map(|v| done[*v as usize])
                    .collect::<Option<Vec<usize>>>()
                    .and_then(|lines| lines.first().copied())
                    .filter(|_| whole)
                {
                    return err(
                        format!(
                            "this arm is never reached: `{}` is already handled on line {line}",
                            info.variants[covered[0] as usize].name
                        ),
                        arm.span,
                    );
                }
                for v in covered {
                    done[v as usize].get_or_insert(crate::modules::real_line(arm.span));
                }
            }
        }
        // Any other arm that only matches values earlier arms already take.
        // (Arms with a guard don't take anything for sure.)
        for (i, arm) in arms.iter().enumerate() {
            let earlier: Vec<Vec<Option<&Pattern>>> = arms[..i]
                .iter()
                .filter(|a| a.guard.is_none())
                .map(|a| vec![Some(&a.pattern)])
                .collect();
            if !earlier.is_empty()
                && !self.useful(
                    earlier,
                    vec![Some(&arm.pattern)],
                    std::slice::from_ref(&resolved),
                )
            {
                return err(
                    "this arm is never reached: the arms before it already handle every value it matches",
                    arm.span,
                );
            }
        }
        if all_at.is_some() {
            return Ok(());
        }
        let rows: Vec<Vec<Option<&Pattern>>> = arms
            .iter()
            .filter(|a| a.guard.is_none())
            .map(|a| vec![Some(&a.pattern)])
            .collect();
        let Some(w) = self.witness(rows, std::slice::from_ref(&resolved)) else {
            return Ok(());
        };
        let guards = if arms.iter().any(|a| a.guard.is_some()) {
            "; arms with an `if` guard don't count"
        } else {
            ""
        };
        match resolved {
            Ty::Enum(..) | Ty::Bool | Ty::Tuple(_) => err(
                format!(
                    "this `match` doesn't handle `{}` (add an arm for it, or `_ => ...` at the end for everything else{guards})",
                    w[0]
                ),
                span,
            ),
            other => err(
                format!(
                    "this `match` doesn't handle every {}: add `_ => ...` at the end for everything else{guards}",
                    self.show(&other)
                ),
                span,
            ),
        }
    }

    /// A value (as text, one per column) that no row of patterns matches,
    /// or None if the rows cover every value. `None` in a row is a wildcard.
    /// (The usual pattern-matrix check: split on each enum variant, recurse
    /// into its fields.)
    fn witness(&self, rows: Vec<Vec<Option<&Pattern>>>, tys: &[Ty]) -> Option<Vec<String>> {
        if tys.is_empty() {
            return if rows.is_empty() {
                Some(Vec::new())
            } else {
                None
            };
        }
        // Spread `a | b` in the first column into separate rows.
        let mut flat: Vec<Vec<Option<&Pattern>>> = Vec::new();
        for row in rows {
            match row[0].map(|p| &p.kind) {
                Some(PatternKind::Or(alts)) => {
                    for a in alts {
                        let mut r = row.clone();
                        r[0] = Some(a);
                        flat.push(r);
                    }
                }
                _ => flat.push(row),
            }
        }
        let is_wild = |p: &Option<&Pattern>| {
            matches!(
                p.map(|p| &p.kind),
                None | Some(PatternKind::Wildcard) | Some(PatternKind::Bind { .. })
            )
        };
        let rest_tys = &tys[1..];
        // No row looks inside this column: it doesn't matter what it holds
        // (this also stops the split on a recursive enum like a tree).
        if flat.iter().all(|row| is_wild(&row[0])) {
            let rest: Vec<Vec<Option<&Pattern>>> =
                flat.iter().map(|row| row[1..].to_vec()).collect();
            return self.witness(rest, rest_tys).map(|w| {
                let mut out = vec!["_".to_string()];
                out.extend(w);
                out
            });
        }
        match self.tt.resolve(&tys[0]) {
            Ty::Enum(e, args) => {
                let info = &self.tt.enums[e as usize];
                let map: Vec<(u32, Ty)> = info.params.iter().copied().zip(args).collect();
                for (vi, variant) in info.variants.iter().enumerate() {
                    let n = variant.fields.len();
                    let mut spec = Vec::new();
                    for row in &flat {
                        let head: Option<Vec<Option<&Pattern>>> = match row[0].map(|p| &p.kind) {
                            _ if is_wild(&row[0]) => Some(vec![None; n]),
                            Some(PatternKind::Variant {
                                resolved: (_, v),
                                args,
                                ..
                            }) if *v as usize == vi => Some(match args {
                                VariantPats::Unit => Vec::new(),
                                VariantPats::Positional(ps) => ps.iter().map(Some).collect(),
                                VariantPats::Named { fields, .. } => {
                                    let mut cols = vec![None; n];
                                    for (_, p, i) in fields {
                                        cols[*i as usize] = Some(p);
                                    }
                                    cols
                                }
                            }),
                            _ => None,
                        };
                        if let Some(mut h) = head {
                            h.extend(row[1..].iter().copied());
                            spec.push(h);
                        }
                    }
                    let mut sub_tys: Vec<Ty> = variant
                        .fields
                        .iter()
                        .map(|t| self.tt.subst(t, &map))
                        .collect();
                    sub_tys.extend(rest_tys.iter().cloned());
                    if let Some(w) = self.witness(spec, &sub_tys) {
                        let (inside, rest) = w.split_at(n);
                        let shown = match (&variant.layout.field_names, n) {
                            (_, 0) => variant.name.clone(),
                            (Some(names), _) => {
                                let parts: Vec<String> = names
                                    .iter()
                                    .zip(inside)
                                    .filter(|(_, v)| *v != "_")
                                    .map(|(n, v)| format!("{n}: {v}"))
                                    .collect();
                                if parts.is_empty() {
                                    format!("{} {{ .. }}", variant.name)
                                } else {
                                    format!("{} {{ {}, .. }}", variant.name, parts.join(", "))
                                }
                            }
                            (None, _) => format!("{}({})", variant.name, inside.join(", ")),
                        };
                        let mut out = vec![shown];
                        out.extend(rest.iter().cloned());
                        return Some(out);
                    }
                }
                None
            }
            Ty::Tuple(parts) => {
                // One shape: split the column into one column per part.
                let n = parts.len();
                let spec: Vec<Vec<Option<&Pattern>>> = flat
                    .iter()
                    .map(|row| {
                        let mut h: Vec<Option<&Pattern>> = match row[0].map(|p| &p.kind) {
                            Some(PatternKind::Tuple(ps)) => ps.iter().map(Some).collect(),
                            _ => vec![None; n],
                        };
                        h.extend(row[1..].iter().copied());
                        h
                    })
                    .collect();
                let mut sub_tys = parts.clone();
                sub_tys.extend(rest_tys.iter().cloned());
                self.witness(spec, &sub_tys).map(|w| {
                    let (inside, rest) = w.split_at(n);
                    let mut out = vec![format!("({})", inside.join(", "))];
                    out.extend(rest.iter().cloned());
                    out
                })
            }
            Ty::Bool => {
                for b in [true, false] {
                    let spec: Vec<Vec<Option<&Pattern>>> = flat
                        .iter()
                        .filter(|row| {
                            is_wild(&row[0])
                                || matches!(row[0].map(|p| &p.kind), Some(PatternKind::Bool(x)) if *x == b)
                        })
                        .map(|row| row[1..].to_vec())
                        .collect();
                    if let Some(w) = self.witness(spec, rest_tys) {
                        let mut out = vec![b.to_string()];
                        out.extend(w);
                        return Some(out);
                    }
                }
                None
            }
            _ => {
                // Ints, strings, ...: too many values to list, so only rows
                // that match anything here count.
                let rest: Vec<Vec<Option<&Pattern>>> = flat
                    .iter()
                    .filter(|row| is_wild(&row[0]))
                    .map(|row| row[1..].to_vec())
                    .collect();
                self.witness(rest, rest_tys).map(|w| {
                    let mut out = vec!["_".to_string()];
                    out.extend(w);
                    out
                })
            }
        }
    }

    /// Is there a value that row `q` matches but none of `rows` do? (The
    /// usual pattern-matrix usefulness check, like `witness`.) It may answer
    /// yes when unsure, so an arm is only reported as unreachable for sure.
    fn useful<'p>(
        &self,
        rows: Vec<Vec<Option<&'p Pattern>>>,
        q: Vec<Option<&'p Pattern>>,
        tys: &[Ty],
    ) -> bool {
        if tys.is_empty() {
            return rows.is_empty();
        }
        // `a | b` in q: useful if either alternative is.
        if let Some(PatternKind::Or(alts)) = q[0].map(|p| &p.kind) {
            return alts.iter().any(|a| {
                let mut q = q.clone();
                q[0] = Some(a);
                self.useful(rows.clone(), q, tys)
            });
        }
        let mut flat: Vec<Vec<Option<&Pattern>>> = Vec::new();
        for row in rows {
            match row[0].map(|p| &p.kind) {
                Some(PatternKind::Or(alts)) => {
                    for a in alts {
                        let mut r = row.clone();
                        r[0] = Some(a);
                        flat.push(r);
                    }
                }
                _ => flat.push(row),
            }
        }
        let is_wild = |p: &Option<&Pattern>| {
            matches!(
                p.map(|p| &p.kind),
                None | Some(PatternKind::Wildcard) | Some(PatternKind::Bind { .. })
            )
        };
        let rest_tys = &tys[1..];
        let drop_first = |rows: &[Vec<Option<&'p Pattern>>]| -> Vec<Vec<Option<&'p Pattern>>> {
            rows.iter()
                .filter(|r| is_wild(&r[0]))
                .map(|r| r[1..].to_vec())
                .collect()
        };
        // Nothing looks inside this column: skip it.
        if is_wild(&q[0]) && flat.iter().all(|r| is_wild(&r[0])) {
            return self.useful(drop_first(&flat), q[1..].to_vec(), rest_tys);
        }
        match self.tt.resolve(&tys[0]) {
            Ty::Enum(e, args) => {
                let info = &self.tt.enums[e as usize];
                let map: Vec<(u32, Ty)> = info.params.iter().copied().zip(args).collect();
                // The fields of variant `vi` in a pattern, or None if the
                // pattern is another variant.
                let fields = |p: &Option<&'p Pattern>, vi: usize, n: usize| {
                    if is_wild(p) {
                        return Some(vec![None; n]);
                    }
                    match p.map(|p| &p.kind) {
                        Some(PatternKind::Variant {
                            resolved: (_, v),
                            args,
                            ..
                        }) if *v as usize == vi => Some(match args {
                            VariantPats::Unit => Vec::new(),
                            VariantPats::Positional(ps) => ps.iter().map(Some).collect(),
                            VariantPats::Named { fields, .. } => {
                                let mut cols = vec![None; n];
                                for (_, p, i) in fields {
                                    cols[*i as usize] = Some(p);
                                }
                                cols
                            }
                        }),
                        _ => None,
                    }
                };
                info.variants.iter().enumerate().any(|(vi, variant)| {
                    let n = variant.fields.len();
                    let Some(mut q2) = fields(&q[0], vi, n) else {
                        return false;
                    };
                    q2.extend(q[1..].iter().copied());
                    let spec: Vec<Vec<Option<&Pattern>>> = flat
                        .iter()
                        .filter_map(|r| {
                            let mut h = fields(&r[0], vi, n)?;
                            h.extend(r[1..].iter().copied());
                            Some(h)
                        })
                        .collect();
                    let mut sub_tys: Vec<Ty> = variant
                        .fields
                        .iter()
                        .map(|t| self.tt.subst(t, &map))
                        .collect();
                    sub_tys.extend(rest_tys.iter().cloned());
                    self.useful(spec, q2, &sub_tys)
                })
            }
            Ty::Tuple(parts) => {
                let n = parts.len();
                let split = |p: &Option<&'p Pattern>| -> Vec<Option<&'p Pattern>> {
                    match p.map(|p| &p.kind) {
                        Some(PatternKind::Tuple(ps)) => ps.iter().map(Some).collect(),
                        _ => vec![None; n],
                    }
                };
                let mut q2 = split(&q[0]);
                q2.extend(q[1..].iter().copied());
                let spec: Vec<Vec<Option<&Pattern>>> = flat
                    .iter()
                    .map(|r| {
                        let mut h = split(&r[0]);
                        h.extend(r[1..].iter().copied());
                        h
                    })
                    .collect();
                let mut sub_tys = parts.clone();
                sub_tys.extend(rest_tys.iter().cloned());
                self.useful(spec, q2, &sub_tys)
            }
            Ty::Bool => [true, false].iter().any(|&b| {
                let takes = |p: &Option<&Pattern>| {
                    is_wild(p)
                        || matches!(p.map(|p| &p.kind), Some(PatternKind::Bool(x)) if *x == b)
                };
                if !takes(&q[0]) {
                    return false;
                }
                let spec: Vec<_> = flat
                    .iter()
                    .filter(|r| takes(&r[0]))
                    .map(|r| r[1..].to_vec())
                    .collect();
                self.useful(spec, q[1..].to_vec(), rest_tys)
            }),
            _ => {
                // Ints, strings, ...: a literal in q is taken by a row with
                // a wildcard, the same literal, or a range around it. A
                // wildcard or range in q always has values left over.
                let covers = |r: &Option<&Pattern>| -> bool {
                    if is_wild(r) {
                        return true;
                    }
                    match (q[0].map(|p| &p.kind), r.map(|p| &p.kind)) {
                        (Some(PatternKind::Int(a)), Some(PatternKind::Int(b))) => a == b,
                        (Some(PatternKind::Int(a)), Some(PatternKind::Range(lo, hi))) => {
                            lo <= a && a < hi
                        }
                        (Some(PatternKind::Range(a, b)), Some(PatternKind::Range(lo, hi))) => {
                            lo <= a && b <= hi
                        }
                        (Some(PatternKind::Str(a)), Some(PatternKind::Str(b))) => a == b,
                        _ => false,
                    }
                };
                let spec: Vec<_> = if is_wild(&q[0]) {
                    drop_first(&flat)
                } else {
                    flat.iter()
                        .filter(|r| covers(&r[0]))
                        .map(|r| r[1..].to_vec())
                        .collect()
                };
                self.useful(spec, q[1..].to_vec(), rest_tys)
            }
        }
    }

    /// Does this pattern match every value of its type?
    fn irrefutable(&self, p: &Pattern) -> bool {
        match &p.kind {
            PatternKind::Wildcard | PatternKind::Bind { .. } => true,
            PatternKind::Or(alts) => alts.iter().any(|a| self.irrefutable(a)),
            PatternKind::Tuple(parts) => parts.iter().all(|p| self.irrefutable(p)),
            PatternKind::Variant {
                resolved: (e, _),
                args,
                ..
            } => {
                self.tt.enums[*e as usize].variants.len() == 1 && self.subpatterns_irrefutable(args)
            }
            _ => false,
        }
    }

    fn subpatterns_irrefutable(&self, args: &VariantPats) -> bool {
        match args {
            VariantPats::Unit => true,
            VariantPats::Positional(ps) => ps.iter().all(|p| self.irrefutable(p)),
            VariantPats::Named { fields, .. } => fields.iter().all(|(_, p, _)| self.irrefutable(p)),
        }
    }

    /// The variants a pattern handles completely (e.g. `Some(_)`, not `Some(3)`).
    fn covered_variants(&self, p: &Pattern) -> Vec<u32> {
        match &p.kind {
            PatternKind::Variant {
                resolved: (_, v),
                args,
                ..
            } if self.subpatterns_irrefutable(args) => vec![*v],
            PatternKind::Or(alts) => alts.iter().flat_map(|a| self.covered_variants(a)).collect(),
            _ => Vec::new(),
        }
    }

    /// `expr?`: the value inside `Some`/`Ok`, or return the `None`/`Err`.
    fn check_try(&mut self, inner: &mut Expr, span: Span) -> CResult<Ty> {
        let t = self.check_expr(inner, None)?;
        if self.ctx().kind == CtxKind::Top {
            return err(
                "`?` only works inside a function (it returns early from it)",
                span,
            );
        }
        let ret = self.ctx().ret.clone();
        let (opt, res) = (self.option_id(), self.result_id());
        let what = |this: &Self| {
            let name = this.ctxs.last().and_then(|c| c.name.clone());
            name.map_or("this lambda".to_string(), |n| format!("`{n}`"))
        };
        match self.tt.resolve(&t) {
            Ty::Enum(e, args) if e == opt => {
                let want = Ty::Enum(opt, vec![self.tt.fresh()]);
                if self.tt.unify(&ret, &want).is_err() {
                    return err(
                        format!(
                            "`?` on an Option returns `None` early, so {} must return an Option (it returns {})",
                            what(self),
                            self.an(&ret)
                        ),
                        span,
                    );
                }
                Ok(args[0].clone())
            }
            Ty::Enum(e, args) if e == res => {
                let want = Ty::Enum(res, vec![self.tt.fresh(), args[1].clone()]);
                if self.tt.unify(&ret, &want).is_err() {
                    return err(
                        format!(
                            "`?` on {} returns the `Err` early, so {} must return a Result with the same error type (it returns {})",
                            self.an(&t),
                            what(self),
                            self.an(&ret)
                        ),
                        span,
                    );
                }
                Ok(args[0].clone())
            }
            Ty::Var(_) => err(
                "`?` needs a Result or an Option, and the type here isn't known yet (add a type annotation)",
                span,
            ),
            other => err(
                format!("`?` needs a Result or an Option, found {}", self.an(&other)),
                span,
            ),
        }
    }

    /// Before checking the arguments of a call, variant or struct literal,
    /// use the type the context expects to fill in its type arguments, so
    /// `Some(3)` where an `Option[float]` is expected checks `3` against
    /// float (and converts it) instead of fixing `Option[int]`. A mismatch is
    /// ignored here: the caller reports it with the usual message.
    ///
    /// A result that is just a type variable (`-> T`) is left alone: there
    /// the arguments decide `T` and the result is converted afterwards, so
    /// `let y: float = first(ints)` still works.
    fn expect_result(&mut self, t: &Ty, expected: Option<&Ty>) {
        if let Some(x) = expected {
            if !matches!(self.tt.resolve(t), Ty::Var(_)) && self.tt.has_vars(t) {
                let _ = self.tt.unify(t, x);
            }
        }
    }

    /// `Circle(1.0)`: build an enum value.
    fn variant_call(
        &mut self,
        e: u32,
        v: u32,
        name: &str,
        args: &mut [Expr],
        expected: Option<&Ty>,
        span: Span,
    ) -> CResult<Ty> {
        let (t, fields) = self.variant_types(e, v, span);
        let vl = self.tt.enums[e as usize].variants[v as usize]
            .layout
            .clone();
        if let Some(names) = &vl.field_names {
            return err(
                format!(
                    "`{name}` has named fields: build one with `{name} {{ {} }}`",
                    names
                        .iter()
                        .map(|n| format!("{n}: ..."))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                span,
            );
        }
        if fields.is_empty() {
            return err(
                format!("`{name}` holds no data: write just `{name}`, without `()`"),
                span,
            );
        }
        let ft = Ty::Fn(fields, Box::new(t));
        self.call_type_in(&ft, args, expected, span, &format!("`{name}`"), false)
    }

    /// `pod`: the call is `pod[...] f(args)`, where an argument can also be a
    /// future of what the function takes: the pod waits for it.
    fn call_type_in(
        &mut self,
        t: &Ty,
        args: &mut [Expr],
        expected: Option<&Ty>,
        span: Span,
        what: &str,
        pod: bool,
    ) -> CResult<Ty> {
        let method = std::mem::take(&mut self.method_arity);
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
        if !pod {
            self.expect_result(&r, expected);
        }
        if ps.len() != args.len() {
            return err(
                arity_message(what, ps.len(), args.len(), method.as_deref()),
                span,
            );
        }
        if !pod {
            for (a, p) in args.iter_mut().zip(ps.iter()) {
                self.check_against(a, p)?;
            }
            return Ok(*r);
        }
        // A pod waits for a future argument, and its parameter gets the
        // value. To tell what a generic `T` is, look at all the arguments
        // first: the ones that aren't futures decide it, then each future
        // either fits a parameter that really is a `Future` (passed as it
        // is) or is waited for.
        let mut types = Vec::with_capacity(args.len());
        for (a, p) in args.iter_mut().zip(ps.iter()) {
            types.push(self.check_expr(a, Some(p))?);
        }
        let is_future = |this: &Self, t: &Ty| matches!(this.tt.resolve(t), Ty::Future(_));
        for ((a, p), t) in args.iter_mut().zip(ps.iter()).zip(types.iter()) {
            if !is_future(self, t) {
                self.fit(a, t, p)?;
            }
        }
        for ((a, p), t) in args.iter_mut().zip(ps.iter()).zip(types.iter()) {
            let Ty::Future(inner) = self.tt.resolve(t) else {
                continue;
            };
            if is_future(self, p) {
                self.fit(a, t, p)?;
                continue;
            }
            if self.tt.unify(&inner, p).is_err() {
                let (want, found) = (self.show(p), self.show(&Ty::Future(inner)));
                return err(
                    format!("expected {want} (or a Future[{want}], which the pod waits for), found {found}"),
                    a.span,
                );
            }
            wrap(a, ExprKind::PodWait);
        }
        if pod {
            self.pod_arg_types = ps.clone();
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
            } else if matches!(ra, Ty::Param(_)) || matches!(rb, Ty::Param(_)) {
                " (a type parameter can be any type, so only things every type supports work on it: passing it around, `==`, putting it in arrays)"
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
                if !self.eq_compatible(&ra, &rb) {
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
        let method = std::mem::take(&mut self.method_arity);
        let arity = |n: usize| -> CResult<()> {
            if args.len() == n {
                Ok(())
            } else {
                err(
                    arity_message(&format!("`{name}`"), n, args.len(), method.as_deref()),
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
                    // Could still be an array, a string, a range, a map or a set.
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
            "#format" => {
                // `"{x:>10.2}"`: the format is checked by the lexer already.
                // Width and alignment work on any value; a number format
                // (`.2`, `e`, `.2e`, `full`) needs a number.
                let t = self.check_expr(&mut args[0], None)?;
                // The same rule as `"{x}"`: no future in a string. The
                // interpolation piece is this call, whose type is `str`, so
                // the value is checked here (and again at the end, for a
                // lambda's parameter whose type isn't known yet).
                self.no_future_in_string(&t, args[0].span)?;
                self.interp_checks.push((t.clone(), args[0].span));
                let number_format = match &args[1].kind {
                    ExprKind::Str(spec) => crate::value::Format::parse(spec)
                        .map(|f| f.number != crate::value::NumFormat::Default)
                        .unwrap_or(true),
                    _ => true,
                };
                if !number_format {
                    return Ok(Ty::Str);
                }
                self.tt.restrict(&t, K_NUM).map_err(|_| {
                    FlockError::check(
                        format!(
                            "a number format like `:.2` only works on a number, and this is {}",
                            self.an(&t)
                        ),
                        args[0].span,
                    )
                })?;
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
            "assert" => {
                arity(1)?;
                self.check_against(&mut args[0], &Ty::Bool)?;
                Ok(Ty::Unit)
            }
            "assert_eq" => {
                arity(2)?;
                let t = self.check_expr(&mut args[0], None)?;
                let u = self.check_expr(&mut args[1], None)?;
                if !self.eq_compatible(&t, &u) {
                    return err(
                        format!(
                            "`assert_eq` compares {} with {}: they can never be equal",
                            self.an(&t),
                            self.an(&u)
                        ),
                        args[1].span,
                    );
                }
                Ok(Ty::Unit)
            }
            "set" => {
                arity(1)?;
                let t = self.check_expr(&mut args[0], None)?;
                let e = self.elem_of(&t, args[0].span, "make a set from")?;
                self.key_type(&e, args[0].span)?;
                Ok(Ty::Coll(Coll::Set, vec![e]))
            }
            "get" => {
                arity(2)?;
                let (_, ts) = self.coll_arg(&mut args[0], name, Some(Coll::Map))?;
                self.check_against(&mut args[1], &ts[0])?;
                let option = self.option_id();
                Ok(Ty::Enum(option, vec![ts[1].clone()]))
            }
            "insert" => {
                // `insert(m, k, v)` for a map, `insert(s, x)` for a set.
                let want = if args.len() == 3 {
                    Coll::Map
                } else {
                    Coll::Set
                };
                arity(if want == Coll::Map { 3 } else { 2 })?;
                let (_, ts) = self.coll_arg(&mut args[0], name, Some(want))?;
                self.check_against(&mut args[1], &ts[0])?;
                if want == Coll::Map {
                    self.check_against(&mut args[2], &ts[1])?;
                }
                Ok(Ty::Coll(want, ts))
            }
            "remove" => {
                arity(2)?;
                let (c, ts) = self.coll_arg(&mut args[0], name, None)?;
                self.check_against(&mut args[1], &ts[0])?;
                Ok(Ty::Coll(c, ts))
            }
            "contains" => {
                arity(2)?;
                let t = self.check_expr(&mut args[0], None)?;
                let item = match self.tt.resolve(&t) {
                    // A map's keys, a set's values.
                    Ty::Coll(_, ts) => ts[0].clone(),
                    // A piece of a string.
                    Ty::Str => Ty::Str,
                    Ty::Array(e) => *e,
                    Ty::Var(_) => {
                        return err(
                            "`contains`: can't tell what type this is yet (a map, set, array or string); add a type",
                            args[0].span,
                        )
                    }
                    other => {
                        return err(
                            format!("`contains` needs a map, set, array or string, found {}", self.an(&other)),
                            args[0].span,
                        )
                    }
                };
                self.check_against(&mut args[1], &item)?;
                Ok(Ty::Bool)
            }
            "keys" | "values" => {
                arity(1)?;
                let (_, ts) = self.coll_arg(&mut args[0], name, Some(Coll::Map))?;
                let i = if name == "keys" { 0 } else { 1 };
                Ok(Ty::Array(Box::new(ts[i].clone())))
            }
            "union" | "intersect" | "difference" => {
                arity(2)?;
                let (_, ts) = self.coll_arg(&mut args[0], name, Some(Coll::Set))?;
                let t = Ty::Coll(Coll::Set, ts);
                self.check_against(&mut args[1], &t)?;
                Ok(t)
            }
            other => err(format!("unknown function `{other}`"), span),
        }
    }

    /// The map or set argument of `get`, `insert`, ...: its kind and type
    /// arguments (`[K, V]` or `[T]`). `want` is the kind it must be, if only
    /// one works.
    fn coll_arg(
        &mut self,
        arg: &mut Expr,
        name: &str,
        want: Option<Coll>,
    ) -> CResult<(Coll, Vec<Ty>)> {
        let t = self.check_expr(arg, None)?;
        let what = match want {
            Some(Coll::Map) => "a map",
            Some(Coll::Set) => "a set",
            None => "a map or a set",
        };
        match self.tt.resolve(&t) {
            Ty::Coll(c, ts) if want.is_none_or(|w| w == c) => Ok((c, ts)),
            Ty::Var(_) => err(
                format!("`{name}` needs {what}, but this value's type isn't known yet: add a type, e.g. `let m: {{str: int}} = {{:}}`"),
                arg.span,
            ),
            other => err(
                format!("`{name}` needs {what}, found {}", self.an(&other)),
                arg.span,
            ),
        }
    }
}

/// Does a pattern (or a part of it) bind a name?
fn binds_names(p: &Pattern) -> bool {
    match &p.kind {
        PatternKind::Bind { .. } => true,
        PatternKind::Or(alts) | PatternKind::Tuple(alts) => alts.iter().any(binds_names),
        PatternKind::Variant { args, .. } => match args {
            VariantPats::Unit => false,
            VariantPats::Positional(ps) => ps.iter().any(binds_names),
            VariantPats::Named { fields, .. } => fields.iter().any(|(_, p, _)| binds_names(p)),
        },
        _ => false,
    }
}

/// The alternatives of `a | (b | c)`: `a`, `b`, `c`.
fn flatten_or<'a>(p: &'a Pattern, out: &mut Vec<&'a Pattern>) {
    match &p.kind {
        PatternKind::Or(alts) => alts.iter().for_each(|a| flatten_or(a, out)),
        _ => out.push(p),
    }
}

/// The names `let (a, (b, _))` declares, with where each is.
fn let_names<'a>(p: &'a LetPattern, out: &mut Vec<(&'a str, Span)>) {
    match p {
        LetPattern::Name { name, span, .. } => out.push((name, *span)),
        LetPattern::Skip => {}
        LetPattern::Tuple(parts, _) => parts.iter().for_each(|p| let_names(p, out)),
    }
}

/// The names a pattern binds, in order, with where each is bound.
fn bound_names<'a>(p: &'a Pattern, out: &mut Vec<(&'a str, Span)>) {
    match &p.kind {
        PatternKind::Bind { name, .. } => out.push((name, p.span)),
        PatternKind::Or(alts) | PatternKind::Tuple(alts) => {
            alts.iter().for_each(|a| bound_names(a, out))
        }
        PatternKind::Variant { args, .. } => match args {
            VariantPats::Unit => {}
            VariantPats::Positional(ps) => ps.iter().for_each(|p| bound_names(p, out)),
            VariantPats::Named { fields, .. } => {
                fields.iter().for_each(|(_, p, _)| bound_names(p, out))
            }
        },
        _ => {}
    }
}

/// Does some branch of `e` end in a call written as `x.f(...)`? (For an
/// `if` or `match` typed at the REPL: such a branch is an update.)
fn ends_in_method(e: &Expr) -> bool {
    let block = |b: &Block| match b.stmts.last().map(|s| &s.kind) {
        Some(StmtKind::Expr(x)) => ends_in_method(x),
        _ => false,
    };
    match &e.kind {
        ExprKind::Call { callee, .. } => is_method_syntax(callee),
        ExprKind::Block(b) => block(b),
        ExprKind::If {
            then, otherwise, ..
        } => block(then) || otherwise.as_deref().is_some_and(ends_in_method),
        ExprKind::Match { arms, .. } => arms.iter().any(|a| ends_in_method(&a.body)),
        _ => false,
    }
}

/// Is `callee` written as `x.f`? (It may still turn out to be a module's
/// function or a field holding one; `t.0` is a tuple element.)
fn is_method_syntax(callee: &Expr) -> bool {
    matches!(&callee.kind, ExprKind::Field { name, .. } if name.parse::<usize>().is_err())
}

/// Can `e` be updated by a method call on its own line? `Some(true)` for
/// a variable, or a field or element of one whose indexes are pure (see
/// [`crate::place::pure`]: variables, literals, fields, indexes and
/// arithmetic, no calls), so the place is found the same way before and
/// after the call, the same rule `x = push(x, v)` uses to grow in place;
/// `Some(false)` for a place whose index calls something (`grid[f(i)]`);
/// `None` if it isn't a place at all.
fn update_place(e: &Expr) -> Option<bool> {
    match &e.kind {
        ExprKind::Var { .. } => Some(true),
        ExprKind::Field { target, .. } => update_place(target),
        ExprKind::Index { target, index } => {
            let inner = update_place(target)?;
            Some(inner && crate::place::pure(index))
        }
        _ => None,
    }
}

/// "`f` takes 2 arguments, but 1 was given". For a method call
/// (`method`: its name) the value before the dot isn't counted:
/// "`.push(...)` takes 1 argument, but 2 were given".
fn arity_message(what: &str, want: usize, given: usize, method: Option<&str>) -> String {
    let (what, want, given) = match method {
        Some(m) if want > 0 && given > 0 => (format!("`.{m}(...)`"), want - 1, given - 1),
        _ => (what.to_string(), want, given),
    };
    if want == 0 && method.is_some() {
        return format!(
            "{what} takes no arguments, but {given} {} given",
            if given == 1 { "was" } else { "were" }
        );
    }
    format!(
        "{what} takes {want} argument{}, but {given} {} given",
        plural(want),
        if given == 1 { "was" } else { "were" }
    )
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Type parameter names (`[T, U]`) must be new: not a built-in type, which
/// they couldn't replace. (The parser rejects a repeated name.)
fn check_type_params(names: &[String], span: Span) -> CResult<()> {
    for n in names {
        if is_builtin_type(n) || n == "f32" {
            return err(
                format!("`{n}` is a built-in type, so it can't be a type parameter's name: use a new name like `T`"),
                span,
            );
        }
    }
    Ok(())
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

/// Does this block leave on every path, by `return`, `break` or `continue`,
/// so that it never produces a value?
fn always_leaves(block: &Block) -> bool {
    match block.stmts.last().map(|s| &s.kind) {
        Some(StmtKind::Return(_) | StmtKind::Break | StmtKind::Continue) => true,
        Some(StmtKind::Expr(e)) => expr_always_leaves(e),
        _ => false,
    }
}

fn expr_always_leaves(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::If {
            then,
            otherwise: Some(o),
            ..
        } => always_leaves(then) && expr_always_leaves(o),
        ExprKind::Block(b) => always_leaves(b),
        ExprKind::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| expr_always_leaves(&a.body))
        }
        _ => false,
    }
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
        // The checker makes sure a `match` handles every value, so it
        // returns on every path when every arm does. (A guarded arm counts:
        // whichever arm runs, it returns.)
        ExprKind::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| expr_always_returns(&a.body))
        }
        _ => false,
    }
}
