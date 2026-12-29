//! Static facts about places (`m[k].xs`, `p.items`) that let the
//! interpreter avoid copying an array or record it is about to change.
//!
//! - [`same_index`]: two index expressions that always give the same value
//!   when read twice in a row, so `m[e.key].xs = push(m[e.key].xs, v)` can
//!   grow the array in place (#31).
//! - [`growth`]: `xs = push(xs, v)` and `xs = xs + ys`, which add to an
//!   array in place (#72).
//! - [`mark_write_backs`]: `var s = m[k]` (or `map.get_or(m, k, d)`, or any
//!   value that turns out to be the one stored at `m[k]`), later followed by
//!   `m[k] = s` with nothing in between looking at `m`. The interpreter then
//!   moves the value out of `m[k]` while `s` is being changed, so `s` holds
//!   the only reference and `push` on one of its fields grows in place (#30).

use crate::ast::VariantPats;
use crate::ast::{
    BinOp, Block, Expr, ExprKind, LetPattern, Pattern, PatternKind, Res, Stmt, StmtKind,
};
use crate::builtins::Builtin;

/// Can reading `e` change anything, or give a different value when read
/// again with no assignment in between? `false` for literals, variables
/// and field, index and arithmetic on those: no calls, no blocks.
pub fn pure(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Bool(_) | ExprKind::Str(_) => true,
        ExprKind::Var { res, .. } => matches!(res, Res::Local(_) | Res::Global(_)),
        ExprKind::Field { target, .. } | ExprKind::Unary(_, target) | ExprKind::ToFloat(target) => {
            pure(target)
        }
        ExprKind::Index { target, index } => pure(target) && pure(index),
        ExprKind::Binary(_, a, b) => pure(a) && pure(b),
        ExprKind::Interp(parts) => parts.iter().all(pure),
        _ => false,
    }
}

/// Are `a` and `b` the same pure expression (see [`pure`]), so evaluating
/// both, with nothing changed in between, gives the same value?
pub fn same_index(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::Int(x), ExprKind::Int(y)) => x == y,
        (ExprKind::Bool(x), ExprKind::Bool(y)) => x == y,
        (ExprKind::Str(x), ExprKind::Str(y)) => x == y,
        (ExprKind::Var { res: x, .. }, ExprKind::Var { res: y, .. }) => {
            x == y && matches!(x, Res::Local(_) | Res::Global(_))
        }
        (
            ExprKind::Field {
                target: ta,
                index: ia,
                ..
            },
            ExprKind::Field {
                target: tb,
                index: ib,
                ..
            },
        ) => ia == ib && same_index(ta, tb),
        (
            ExprKind::Index {
                target: ta,
                index: ia,
            },
            ExprKind::Index {
                target: tb,
                index: ib,
            },
        ) => same_index(ta, tb) && same_index(ia, ib),
        (ExprKind::Unary(oa, xa), ExprKind::Unary(ob, xb)) => oa == ob && same_index(xa, xb),
        (ExprKind::ToFloat(xa), ExprKind::ToFloat(xb)) => same_index(xa, xb),
        (ExprKind::Binary(oa, la, ra), ExprKind::Binary(ob, lb, rb)) => {
            oa == ob && same_index(la, lb) && same_index(ra, rb)
        }
        (ExprKind::Interp(pa), ExprKind::Interp(pb)) => {
            pa.len() == pb.len() && pa.iter().zip(pb).all(|(x, y)| same_index(x, y))
        }
        _ => false,
    }
}

/// What an assignment adds to the end of an array (see [`growth`]).
pub enum Growth<'a> {
    /// `push(xs, item)`
    Item(&'a Expr),
    /// `xs + a + b`, `list.concat(xs, a)`: the arrays added, in order.
    Arrays(Vec<&'a Expr>),
}

/// `xs = push(xs, item)`, `xs = xs + a + b` or `xs = list.concat(xs, a)`,
/// where both sides name the same place: a local variable, or a field,
/// index or map value of one. `+` and `concat` can be nested in any way, as
/// long as `xs` is the first array. Returns the right side's `xs` and what
/// is added to it. (`+` also adds numbers and joins strings: the checker
/// only asks about arrays.)
///
/// `is_concat`: is the global with this name in the source, and this slot,
/// `list.concat`? (It may be imported under its own name.)
pub fn growth<'a>(
    target: &Expr,
    value: &'a Expr,
    is_concat: impl Fn(&str, u32) -> bool,
) -> Option<(&'a Expr, Growth<'a>)> {
    if let ExprKind::Call { callee, args } = &value.kind {
        let push = matches!(
            callee.kind,
            ExprKind::Var {
                res: Res::Builtin(Builtin::Push),
                ..
            }
        );
        if let (true, [xs, item]) = (push, &args[..]) {
            return same_place(target, xs).then_some((xs, Growth::Item(item)));
        }
    }
    // `concat(xs + a, b)` adds `a`, then `b`: walk down to `xs`.
    let mut added = Vec::new();
    let mut e = value;
    loop {
        let (left, right) = match &e.kind {
            ExprKind::Binary(BinOp::Add, left, right) => (&**left, &**right),
            ExprKind::Call { callee, args } => match (&callee.kind, &args[..]) {
                (
                    ExprKind::Var {
                        res: Res::Global(g),
                        name,
                    },
                    [left, right],
                ) if is_concat(name, *g) => (left, right),
                _ => return None,
            },
            _ => break,
        };
        added.push(right);
        e = left;
    }
    added.reverse();
    (!added.is_empty() && same_place(target, e)).then_some((e, Growth::Arrays(added)))
}

/// Do `a` and `b` name the same place, rooted in a local variable? An index
/// must be the same pure expression on both sides (a variable, a literal,
/// or fields, indexes and arithmetic on those, like `m[e.key]`), so reading
/// it twice gives the same answer (unless the added value changes it, which
/// `Interpreter::grow` checks).
fn same_place(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (
            ExprKind::Var {
                res: Res::Local(x), ..
            },
            ExprKind::Var {
                res: Res::Local(y), ..
            },
        ) => x == y,
        (
            ExprKind::Field {
                target: ta,
                index: ia,
                ..
            },
            ExprKind::Field {
                target: tb,
                index: ib,
                ..
            },
        ) => ia == ib && same_place(ta, tb),
        (
            ExprKind::Index {
                target: ta,
                index: ia,
            },
            ExprKind::Index {
                target: tb,
                index: ib,
            },
        ) => same_index(ia, ib) && same_place(ta, tb),
        _ => false,
    }
}

/// What a statement does with local variables, for [`mark_write_backs`].
#[derive(Default)]
struct Uses {
    /// Slots read or written (including by a lambda capturing them).
    touched: Vec<u32>,
    /// Slots written: assigned, or bound by `let`, `for` or a pattern.
    written: Vec<u32>,
    /// A `break` or `continue` that leaves the statement.
    escapes: bool,
}

impl Uses {
    fn stmt(&mut self, s: &Stmt, loops: u32) {
        match &s.kind {
            StmtKind::Let { value, target, .. } => {
                self.expr(value, loops);
                if let Res::Local(slot) = target {
                    self.written.push(*slot);
                }
            }
            StmtKind::LetTuple { value, pattern, .. } => {
                self.expr(value, loops);
                self.let_pattern(pattern);
            }
            StmtKind::Assign { target, value, .. } => {
                self.expr(value, loops);
                // The root variable is both read (the rest of it is kept) and
                // written; indexes on the way are read.
                let mut cur = target;
                loop {
                    match &cur.kind {
                        ExprKind::Var {
                            res: Res::Local(slot),
                            ..
                        } => {
                            self.touched.push(*slot);
                            self.written.push(*slot);
                            break;
                        }
                        ExprKind::Index { target, index } => {
                            self.expr(index, loops);
                            cur = target;
                        }
                        ExprKind::Field { target, .. } => cur = target,
                        _ => {
                            self.expr(cur, loops);
                            break;
                        }
                    }
                }
            }
            // Named functions are top-level only and can't see locals.
            StmtKind::Fn(_)
            | StmtKind::Struct(_)
            | StmtKind::Enum(_)
            | StmtKind::Import(_)
            | StmtKind::Module { .. } => {}
            StmtKind::Return(e) => {
                // Leaves the function: its locals, and any value moved out of
                // one, are gone.
                if let Some(e) = e {
                    self.expr(e, loops);
                }
            }
            StmtKind::Break | StmtKind::Continue => {
                if loops == 0 {
                    self.escapes = true;
                }
            }
            StmtKind::While { cond, body } => {
                self.expr(cond, loops);
                self.block(body, loops + 1);
            }
            StmtKind::For {
                iter, body, slot, ..
            } => {
                self.expr(iter, loops);
                self.written.push(*slot);
                self.block(body, loops + 1);
            }
            StmtKind::Expr(e) => self.expr(e, loops),
        }
    }

    fn block(&mut self, b: &Block, loops: u32) {
        for s in &b.stmts {
            self.stmt(s, loops);
        }
    }

    fn let_pattern(&mut self, p: &LetPattern) {
        match p {
            LetPattern::Name {
                target: Res::Local(slot),
                ..
            } => self.written.push(*slot),
            LetPattern::Tuple(parts, _) => parts.iter().for_each(|p| self.let_pattern(p)),
            _ => {}
        }
    }

    fn pattern(&mut self, p: &Pattern) {
        match &p.kind {
            PatternKind::Bind { slot, .. } => self.written.push(*slot),
            PatternKind::Variant { args, .. } => match args {
                VariantPats::Unit => {}
                VariantPats::Positional(ps) => ps.iter().for_each(|p| self.pattern(p)),
                VariantPats::Named { fields, .. } => {
                    fields.iter().for_each(|(_, p, _)| self.pattern(p))
                }
            },
            PatternKind::Or(ps) | PatternKind::Tuple(ps) => ps.iter().for_each(|p| self.pattern(p)),
            PatternKind::Wildcard
            | PatternKind::Int(_)
            | PatternKind::Str(_)
            | PatternKind::Bool(_)
            | PatternKind::Range(..) => {}
        }
    }

    fn expr(&mut self, e: &Expr, loops: u32) {
        match &e.kind {
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Bool(_) | ExprKind::Str(_) => {}
            ExprKind::TypeOf { arg, .. } => self.expr(arg, loops),
            ExprKind::Var { res, .. } => {
                if let Res::Local(slot) = res {
                    self.touched.push(*slot);
                }
            }
            ExprKind::Array(items) | ExprKind::Tuple(items) | ExprKind::Interp(items) => {
                items.iter().for_each(|x| self.expr(x, loops))
            }
            ExprKind::MapLit(entries) => entries.iter().for_each(|(k, v)| {
                self.expr(k, loops);
                self.expr(v, loops);
            }),
            ExprKind::Unary(_, x)
            | ExprKind::ToFloat(x)
            | ExprKind::ToF32(x)
            | ExprKind::PodWait(x)
            | ExprKind::Try(x)
            | ExprKind::Field { target: x, .. } => self.expr(x, loops),
            ExprKind::Binary(_, a, b)
            | ExprKind::Logical(_, a, b)
            | ExprKind::Range(a, b)
            | ExprKind::Index {
                target: a,
                index: b,
            } => {
                self.expr(a, loops);
                self.expr(b, loops);
            }
            ExprKind::Call { callee, args } | ExprKind::Pod { callee, args, .. } => {
                self.expr(callee, loops);
                args.iter().for_each(|x| self.expr(x, loops));
            }
            ExprKind::StructLit { fields, .. } => {
                fields.iter().for_each(|(_, x, _)| self.expr(x, loops))
            }
            ExprKind::Match { value, arms } => {
                self.expr(value, loops);
                for arm in arms {
                    self.pattern(&arm.pattern);
                    if let Some(g) = &arm.guard {
                        self.expr(g, loops);
                    }
                    self.expr(&arm.body, loops);
                }
            }
            // A lambda runs in its own frame (its body's slots are its own);
            // it sees the variables it captures, copied when it's made.
            ExprKind::Lambda(def) => self
                .touched
                .extend(def.captures.iter().map(|(outer, _)| *outer)),
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                self.expr(cond, loops);
                self.block(then, loops);
                if let Some(o) = otherwise {
                    self.expr(o, loops);
                }
            }
            ExprKind::Block(b) => self.block(b, loops),
            ExprKind::Await { future, fallback } => {
                self.expr(future, loops);
                if let Some(f) = fallback {
                    self.expr(f, loops);
                }
            }
        }
    }
}

/// `m[k].f`, a place rooted in a local variable whose indexes are all pure:
/// returns the root's slot and the local slots the indexes read.
fn pure_place(e: &Expr) -> Option<(u32, Vec<u32>)> {
    let mut reads = Uses::default();
    let mut cur = e;
    let mut steps = 0;
    loop {
        match &cur.kind {
            ExprKind::Var {
                res: Res::Local(slot),
                ..
            } => {
                return (steps > 0).then_some((*slot, reads.touched));
            }
            ExprKind::Index { target, index } if pure(index) => {
                reads.expr(index, 0);
                cur = target;
            }
            ExprKind::Field { target, .. } => cur = target,
            _ => return None,
        }
        steps += 1;
    }
}

/// Finds, in one block's statements, each `var s = ...` that is later
/// written back with `P = s`, where `P` is a place like `m[k]` or `w.m[k]`
/// (see `pure_place`), and the statements in between:
///
/// - never mention `m` (not even through a lambda capturing it),
/// - (and `k` doesn't read `s`, which isn't bound yet at the move-out),
/// - never write a variable `k` reads (so `P` names the same place before
///   and after them),
/// - and can't `break` or `continue` past the write-back. (A `return` or a
///   runtime error leaves the function, and its locals with it.)
///
/// Then the `let` records `P`, and the interpreter leaves a placeholder in
/// `P` while `s` holds its value, if it is the same value (the same
/// reference, not just equal). Nothing can see the placeholder: the next
/// use of `m` is the write-back.
pub fn mark_write_backs(stmts: &mut [Stmt]) {
    for i in 0..stmts.len() {
        let StmtKind::Let {
            target: Res::Local(s),
            ..
        } = stmts[i].kind
        else {
            continue;
        };
        let mut between = Uses::default();
        let mut found = None;
        for later in &stmts[i + 1..] {
            if let StmtKind::Assign { target, value, .. } = &later.kind {
                if let ExprKind::Var {
                    res: Res::Local(v), ..
                } = value.kind
                {
                    if v == s {
                        if let Some((root, reads)) = pure_place(target) {
                            // The move-out runs before the `let` binds
                            // `s`, so an index reading `s` (`m[s.name] = s`)
                            // would see its old value (QA on #56). Any other
                            // variable an index reads is live at the
                            // write-back, so it has its own slot.
                            let ok = root != s
                                && !reads.contains(&s)
                                && !reads.contains(&root)
                                && !between.escapes
                                && !between.touched.contains(&root)
                                && !between.written.contains(&root)
                                && !reads.iter().any(|r| between.written.contains(r));
                            if ok {
                                found = Some(target.clone());
                            }
                        }
                        break;
                    }
                }
            }
            between.stmt(later, 0);
            if between.escapes {
                break;
            }
        }
        if let StmtKind::Let { write_back, .. } = &mut stmts[i].kind {
            *write_back = found.map(Box::new);
        }
    }
}
