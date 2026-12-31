//! Types and unification (Hindley–Milner style).
//!
//! Lambdas can leave parameter types out; they are inferred from how the
//! lambda is used. A type variable can carry a constraint such as "must be
//! a number" (e.g. the parameters of `(a, b) => a * b`).

use std::sync::Arc;

use crate::ast::{StructLayout, VariantLayout};

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Int,
    Float,
    /// 32-bit float: what GPUs compute with.
    F32,
    Bool,
    Str,
    Unit,
    Range,
    Array(Box<Ty>),
    Fn(Vec<Ty>, Box<Ty>),
    /// A struct, with its type arguments (`Pair[int, str]`; none for a
    /// struct without type parameters).
    Struct(u32, Vec<Ty>),
    /// An enum, with its type arguments (`Option[int]`).
    Enum(u32, Vec<Ty>),
    /// A tuple, `(int, str)`: two or more values of fixed types.
    Tuple(Vec<Ty>),
    /// A map `{K: V}` (args `[K, V]`) or a set `{T}` (args `[T]`).
    Coll(Coll, Vec<Ty>),
    /// A type parameter (`T` in `fn first[T](...)`), inside the generic
    /// declaration: it stands for any type, so only operations that work on
    /// every type are allowed on it.
    Param(u32),
    /// The result of a `pod[...]` call: `await` turns it into the value.
    Future(Box<Ty>),
    /// `Mailbox[int]`, `Shared[int]`: something pods use together. Copying one gives the
    /// same mailbox, not a new one.
    Handle(Handle, Box<Ty>),
    /// An unknown type, to be inferred.
    Var(u32),
}

/// What a [`Ty::Handle`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    Mailbox,
    Shared,
}

impl Handle {
    /// The type's name in programs.
    pub fn name(self) -> &'static str {
        match self {
            Handle::Mailbox => "Mailbox",
            Handle::Shared => "Shared",
        }
    }

    pub fn from_name(name: &str) -> Option<Handle> {
        [Handle::Mailbox, Handle::Shared]
            .into_iter()
            .find(|h| h.name() == name)
    }
}

// Kind bits, used to constrain type variables.
/// The built-in collections besides arrays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coll {
    Map,
    Set,
}

pub const K_INT: u16 = 1;
pub const K_FLOAT: u16 = 2;
pub const K_STR: u16 = 4;
pub const K_ARRAY: u16 = 8;
pub const K_OTHER: u16 = 16;
pub const K_RANGE: u16 = 32;
pub const K_BOOL: u16 = 64;
pub const K_F32: u16 = 128;
pub const K_MAP_SET: u16 = 256;
pub const K_ANY: u16 = u16::MAX;
pub const K_NUM: u16 = K_INT | K_FLOAT | K_F32;
/// Types `<` works on.
pub const K_ORD: u16 = K_NUM | K_STR;
/// Types `+` works on.
pub const K_ADD: u16 = K_NUM | K_STR | K_ARRAY;

fn kind_of(t: &Ty) -> u16 {
    match t {
        Ty::Int => K_INT,
        Ty::Float => K_FLOAT,
        Ty::F32 => K_F32,
        Ty::Str => K_STR,
        Ty::Array(_) => K_ARRAY,
        Ty::Range => K_RANGE,
        Ty::Bool => K_BOOL,
        Ty::Coll(..) => K_MAP_SET,
        _ => K_OTHER,
    }
}

/// Words for what a constrained type variable may become.
pub fn describe_kinds(k: u16) -> &'static str {
    match k {
        K_NUM => "a number",
        K_ORD => "a number or a string",
        K_ADD => "a number, string or array",
        K_ITER => "an array, string, range, map or set",
        K_TO_INT => "a number, string or bool",
        x if x == K_INT | K_FLOAT => "an int or a float",
        _ => "a different type",
    }
}

/// Types `len` accepts.
pub const K_ITER: u16 = K_STR | K_ARRAY | K_RANGE | K_MAP_SET;
/// Types `int(x)` accepts.
pub const K_TO_INT: u16 = K_NUM | K_STR | K_BOOL;
/// Types `float(x)` accepts.
pub const K_TO_FLOAT: u16 = K_NUM | K_STR;

/// Two types that can't be made equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mismatch;

#[derive(Debug, Clone)]
struct VarSlot {
    bound: Option<Ty>,
    allowed: u16,
}

#[derive(Debug, Clone)]
pub struct StructInfo {
    pub name: String,
    /// Type parameters (`Param` ids), in order.
    pub params: Vec<u32>,
    pub fields: Vec<(String, Ty)>,
    pub layout: Arc<StructLayout>,
}

#[derive(Debug, Clone)]
pub struct VariantInfo {
    pub name: String,
    /// The types it holds, in order (written with the enum's `Param`s).
    pub fields: Vec<Ty>,
    pub layout: Arc<VariantLayout>,
}

#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub name: String,
    pub params: Vec<u32>,
    pub variants: Vec<VariantInfo>,
}

/// All type variables, structs, enums and type parameters of a program.
#[derive(Debug, Clone, Default)]
pub struct TypeTable {
    vars: Vec<VarSlot>,
    pub structs: Vec<StructInfo>,
    pub enums: Vec<EnumInfo>,
    /// Names of type parameters, by `Param` id.
    pub params: Vec<String>,
}

impl TypeTable {
    pub fn fresh(&mut self) -> Ty {
        self.fresh_with(K_ANY)
    }

    pub fn fresh_with(&mut self, allowed: u16) -> Ty {
        self.vars.push(VarSlot {
            bound: None,
            allowed,
        });
        Ty::Var(self.vars.len() as u32 - 1)
    }

    /// A new type parameter called `name`.
    pub fn new_param(&mut self, name: &str) -> u32 {
        self.params.push(name.to_string());
        self.params.len() as u32 - 1
    }

    /// `t` with each type parameter in `map` replaced.
    pub fn subst(&self, t: &Ty, map: &[(u32, Ty)]) -> Ty {
        if map.is_empty() {
            return t.clone();
        }
        let go = |x: &Ty| self.subst(x, map);
        match self.resolve(t) {
            Ty::Param(p) => map
                .iter()
                .find(|(q, _)| *q == p)
                .map(|(_, t)| t.clone())
                .unwrap_or(Ty::Param(p)),
            Ty::Array(e) => Ty::Array(Box::new(go(&e))),
            Ty::Future(e) => Ty::Future(Box::new(go(&e))),
            Ty::Handle(h, e) => Ty::Handle(h, Box::new(go(&e))),
            Ty::Fn(ps, r) => Ty::Fn(ps.iter().map(go).collect(), Box::new(go(&r))),
            Ty::Struct(id, args) => Ty::Struct(id, args.iter().map(go).collect()),
            Ty::Enum(id, args) => Ty::Enum(id, args.iter().map(go).collect()),
            Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(go).collect()),
            Ty::Coll(c, ts) => Ty::Coll(c, ts.iter().map(go).collect()),
            other => other,
        }
    }

    /// Fresh type variables for the parameters `params` (a new use of a
    /// generic function, struct or enum).
    pub fn instantiate(&mut self, params: &[u32]) -> Vec<(u32, Ty)> {
        params.iter().map(|p| (*p, self.fresh())).collect()
    }

    /// Follow variable bindings until reaching a concrete type or an unbound variable.
    pub fn resolve(&self, t: &Ty) -> Ty {
        let mut t = t.clone();
        while let Ty::Var(v) = t {
            match &self.vars[v as usize].bound {
                Some(b) => t = b.clone(),
                None => break,
            }
        }
        t
    }

    /// Fully substitute every bound variable.
    pub fn zonk(&self, t: &Ty) -> Ty {
        match self.resolve(t) {
            Ty::Array(e) => Ty::Array(Box::new(self.zonk(&e))),
            Ty::Future(e) => Ty::Future(Box::new(self.zonk(&e))),
            Ty::Handle(h, e) => Ty::Handle(h, Box::new(self.zonk(&e))),
            Ty::Fn(ps, r) => Ty::Fn(
                ps.iter().map(|p| self.zonk(p)).collect(),
                Box::new(self.zonk(&r)),
            ),
            Ty::Struct(id, args) => Ty::Struct(id, args.iter().map(|a| self.zonk(a)).collect()),
            Ty::Enum(id, args) => Ty::Enum(id, args.iter().map(|a| self.zonk(a)).collect()),
            Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(|a| self.zonk(a)).collect()),
            Ty::Coll(c, ts) => Ty::Coll(c, ts.iter().map(|a| self.zonk(a)).collect()),
            other => other,
        }
    }

    /// Whether `t` still has an unknown part.
    pub fn has_vars(&self, t: &Ty) -> bool {
        match self.resolve(t) {
            Ty::Var(_) => true,
            Ty::Array(e) | Ty::Future(e) | Ty::Handle(_, e) => self.has_vars(&e),
            Ty::Fn(ps, r) => ps.iter().any(|p| self.has_vars(p)) || self.has_vars(&r),
            Ty::Struct(_, args) | Ty::Enum(_, args) | Ty::Tuple(args) | Ty::Coll(_, args) => {
                args.iter().any(|a| self.has_vars(a))
            }
            _ => false,
        }
    }

    /// Would `a` and `b` only be the same type if it contained itself?
    pub fn is_endless(&self, a: &Ty, b: &Ty) -> bool {
        match (self.resolve(a), self.resolve(b)) {
            (Ty::Var(v), Ty::Var(w)) if v == w => false,
            (Ty::Var(v), t) | (t, Ty::Var(v)) => self.occurs(v, &t),
            _ => false,
        }
    }

    fn occurs(&self, v: u32, t: &Ty) -> bool {
        match self.resolve(t) {
            Ty::Var(w) => v == w,
            Ty::Array(e) | Ty::Future(e) | Ty::Handle(_, e) => self.occurs(v, &e),
            Ty::Fn(ps, r) => ps.iter().any(|p| self.occurs(v, p)) || self.occurs(v, &r),
            Ty::Struct(_, args) | Ty::Enum(_, args) | Ty::Tuple(args) | Ty::Coll(_, args) => {
                args.iter().any(|a| self.occurs(v, a))
            }
            _ => false,
        }
    }

    /// Restrict what an unknown type may become. Fails if a known type
    /// isn't allowed.
    pub fn restrict(&mut self, t: &Ty, allowed: u16) -> Result<(), String> {
        match self.resolve(t) {
            Ty::Var(v) => {
                let a = self.vars[v as usize].allowed & allowed;
                if a == 0 {
                    return Err(format!("expected {}", describe_kinds(allowed)));
                }
                self.vars[v as usize].allowed = a;
                Ok(())
            }
            other => {
                if kind_of(&other) & allowed != 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "expected {}, found {}",
                        describe_kinds(allowed),
                        self.show(&other)
                    ))
                }
            }
        }
    }

    /// Make two types equal, binding variables as needed.
    pub fn unify(&mut self, a: &Ty, b: &Ty) -> Result<(), Mismatch> {
        let a = self.resolve(a);
        let b = self.resolve(b);
        match (&a, &b) {
            (Ty::Var(x), Ty::Var(y)) if x == y => Ok(()),
            (Ty::Var(x), Ty::Var(y)) => {
                let allowed = self.vars[*x as usize].allowed & self.vars[*y as usize].allowed;
                if allowed == 0 {
                    return Err(Mismatch);
                }
                self.vars[*y as usize].allowed = allowed;
                self.vars[*x as usize].bound = Some(b.clone());
                Ok(())
            }
            (Ty::Var(x), t) | (t, Ty::Var(x)) => {
                if self.occurs(*x, t) || self.vars[*x as usize].allowed & kind_of(t) == 0 {
                    return Err(Mismatch);
                }
                self.vars[*x as usize].bound = Some(t.clone());
                Ok(())
            }
            (Ty::Array(x), Ty::Array(y)) => self.unify(x, y),
            (Ty::Future(x), Ty::Future(y)) => self.unify(x, y),
            (Ty::Handle(a, x), Ty::Handle(b, y)) if a == b => self.unify(x, y),
            (Ty::Struct(a, xs), Ty::Struct(b, ys)) | (Ty::Enum(a, xs), Ty::Enum(b, ys)) => {
                if a != b || xs.len() != ys.len() {
                    return Err(Mismatch);
                }
                for (x, y) in xs.iter().zip(ys.iter()) {
                    self.unify(x, y)?;
                }
                Ok(())
            }
            (Ty::Coll(a, xs), Ty::Coll(b, ys)) if a == b => {
                for (x, y) in xs.iter().zip(ys.iter()) {
                    self.unify(x, y)?;
                }
                Ok(())
            }
            (Ty::Tuple(xs), Ty::Tuple(ys)) => {
                if xs.len() != ys.len() {
                    return Err(Mismatch);
                }
                for (x, y) in xs.iter().zip(ys.iter()) {
                    self.unify(x, y)?;
                }
                Ok(())
            }
            (Ty::Fn(ps, r), Ty::Fn(qs, s)) => {
                if ps.len() != qs.len() {
                    return Err(Mismatch);
                }
                for (p, q) in ps.iter().zip(qs.iter()) {
                    self.unify(p, q)?;
                }
                self.unify(r, s)
            }
            (x, y) if x == y => Ok(()),
            _ => Err(Mismatch),
        }
    }

    /// If `t` is still unknown, the kinds it may become.
    pub fn allowed(&self, t: &Ty) -> Option<u16> {
        match self.resolve(t) {
            Ty::Var(v) => Some(self.vars[v as usize].allowed),
            _ => None,
        }
    }

    pub fn is_unit(&self, t: &Ty) -> bool {
        self.resolve(t) == Ty::Unit
    }

    fn with_args(&self, name: &str, args: &[Ty]) -> String {
        if args.is_empty() {
            return name.to_string();
        }
        let a: Vec<String> = args.iter().map(|t| self.show(t)).collect();
        format!("{name}[{}]", a.join(", "))
    }

    /// Human-readable type, e.g. `[int]`, `fn(int) -> bool`, `Point`, `_` (unknown).
    pub fn show(&self, t: &Ty) -> String {
        match self.zonk(t) {
            Ty::Int => "int".into(),
            Ty::Float => "float".into(),
            Ty::F32 => "f32".into(),
            Ty::Bool => "bool".into(),
            Ty::Str => "str".into(),
            Ty::Unit => "()".into(),
            Ty::Range => "range".into(),
            Ty::Array(e) => format!("[{}]", self.show(&e)),
            Ty::Future(e) => format!("Future[{}]", self.show(&e)),
            Ty::Handle(h, e) => format!("{}[{}]", h.name(), self.show(&e)),
            Ty::Fn(ps, r) => {
                let ps: Vec<String> = ps.iter().map(|p| self.show(p)).collect();
                if self.is_unit(&r) {
                    format!("fn({})", ps.join(", "))
                } else {
                    format!("fn({}) -> {}", ps.join(", "), self.show(&r))
                }
            }
            Ty::Struct(id, args) => self.with_args(&self.structs[id as usize].name, &args),
            Ty::Enum(id, args) => self.with_args(&self.enums[id as usize].name, &args),
            Ty::Coll(Coll::Map, ts) => format!("{{{}: {}}}", self.show(&ts[0]), self.show(&ts[1])),
            Ty::Coll(Coll::Set, ts) => format!("{{{}}}", self.show(&ts[0])),
            Ty::Tuple(ts) => {
                let ts: Vec<String> = ts.iter().map(|t| self.show(t)).collect();
                format!("({})", ts.join(", "))
            }
            Ty::Param(p) => self.params[p as usize].clone(),
            Ty::Var(_) => "_".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unify_basics() {
        let mut t = TypeTable::default();
        let a = t.fresh();
        assert!(t.unify(&a, &Ty::Int).is_ok());
        assert_eq!(t.resolve(&a), Ty::Int);
        assert!(t.unify(&a, &Ty::Str).is_err());

        let b = t.fresh();
        let arr = Ty::Array(Box::new(b.clone()));
        assert!(t.unify(&arr, &Ty::Array(Box::new(Ty::Float))).is_ok());
        assert_eq!(t.show(&arr), "[float]");
    }

    #[test]
    fn constraints() {
        let mut t = TypeTable::default();
        let n = t.fresh_with(K_NUM);
        assert!(t.unify(&n, &Ty::Str).is_err());
        assert!(t.unify(&n, &Ty::Float).is_ok());
        let m = t.fresh_with(K_ORD);
        let k = t.fresh_with(K_ADD);
        assert!(t.unify(&m, &k).is_ok());
        assert!(t.unify(&m, &Ty::Array(Box::new(Ty::Int))).is_err());
    }

    #[test]
    fn generic_types() {
        let mut t = TypeTable::default();
        let p = t.new_param("T");
        // Instantiating a parameter gives a fresh variable each time.
        let sig = Ty::Fn(
            vec![Ty::Array(Box::new(Ty::Param(p)))],
            Box::new(Ty::Param(p)),
        );
        let map1 = t.instantiate(&[p]);
        let map2 = t.instantiate(&[p]);
        let a = t.subst(&sig, &map1);
        let b = t.subst(&sig, &map2);
        assert!(t
            .unify(
                &a,
                &Ty::Fn(vec![Ty::Array(Box::new(Ty::Int))], Box::new(Ty::Int))
            )
            .is_ok());
        assert!(t
            .unify(
                &b,
                &Ty::Fn(vec![Ty::Array(Box::new(Ty::Str))], Box::new(Ty::Str))
            )
            .is_ok());
        // A parameter itself is rigid: it only equals itself.
        assert!(t.unify(&Ty::Param(p), &Ty::Int).is_err());
        assert!(t.unify(&Ty::Param(p), &Ty::Param(p)).is_ok());
        // Type arguments of enums and structs unify element by element.
        let v = t.fresh();
        assert!(t
            .unify(&Ty::Enum(0, vec![v.clone()]), &Ty::Enum(0, vec![Ty::Float]))
            .is_ok());
        assert_eq!(t.resolve(&v), Ty::Float);
        assert!(t
            .unify(&Ty::Enum(0, vec![Ty::Int]), &Ty::Enum(1, vec![Ty::Int]))
            .is_err());
        assert!(t
            .unify(&Ty::Struct(0, vec![Ty::Int]), &Ty::Struct(0, vec![Ty::Str]))
            .is_err());
    }

    #[test]
    fn occurs_check() {
        let mut t = TypeTable::default();
        let a = t.fresh();
        assert!(t.unify(&a, &Ty::Array(Box::new(a.clone()))).is_err());
    }
}
