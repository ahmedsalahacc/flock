//! Compiles a checked function to bytecode.
//!
//! Evaluation order, errors and their positions must be those of the
//! tree-walker (`tree.rs`).

use super::*;

/// The function is too large for 16-bit registers and jumps: it runs on the
/// tree-walker.
pub(super) struct Unsupported;

type C<T> = Result<T, Unsupported>;

/// How many elements of an array literal are put together at once.
const ARRAY_PART: usize = 32;

struct Compiler<'a> {
    code: Code,
    globals: &'a [Value],
    variants: &'a Variants,
    /// Where the int constants are, so that each is there once.
    ints: HashMap<i64, u16>,
    /// Whether `if a < b` becomes one instruction. Those can only jump
    /// 65,535 instructions ahead, so a function with a longer `if` or
    /// `while` body is compiled again without them.
    fuse: bool,
    /// The first free temporary.
    next: usize,
    loops: Vec<Loop>,
}

/// Jumps to patch when the loop's end is known.
struct Loop {
    /// The first temporary free in its body. Those from here on belong to
    /// expressions that `break` and `continue` leave unfinished.
    temporaries: usize,
    breaks: Vec<usize>,
    continues: Vec<usize>,
}

pub(super) fn function(def: &FnDef, globals: &[Value], variants: &Variants) -> C<Code> {
    if def.intrinsic {
        return Err(Unsupported); // written in Rust: it has no body
    }
    fused_or_not(|fuse| {
        let mut c = Compiler::new(def.frame_size, globals, variants, fuse)?;
        // Lambdas return their last expression; named functions only return
        // with `return`.
        let result = c.temp()?;
        if def.name.is_none() {
            c.block(&def.body, Some(result))?;
        } else {
            c.block(&def.body, None)?;
            c.emit(Op::Unit(result), def.span);
        }
        c.emit(Op::Return(result), def.span);
        Ok(c.code)
    })
}

/// The top-level statements. Their variables are the first registers, as in
/// a function, and stay there when the code stops.
pub(super) fn top_level(
    program: &Program,
    slots: u32,
    globals: &[Value],
    variants: &Variants,
) -> C<Code> {
    let span = program.stmts.last().ok_or(Unsupported)?.span;
    fused_or_not(|fuse| {
        let mut c = Compiler::new(slots, globals, variants, fuse)?;
        let result = c.temp()?;
        c.stmts(&program.stmts, Some(result), span)?;
        c.emit(Op::Stop(result), span);
        Ok(c.code)
    })
}

/// See `Compiler::fuse`.
fn fused_or_not(compile: impl Fn(bool) -> C<Code>) -> C<Code> {
    compile(true).or_else(|_| compile(false))
}

fn reg(n: usize) -> C<Reg> {
    Reg::try_from(n).map_err(|_| Unsupported)
}

impl<'a> Compiler<'a> {
    fn new(locals: u32, globals: &'a [Value], variants: &'a Variants, fuse: bool) -> C<Self> {
        Ok(Compiler {
            code: Code {
                locals: reg(locals as usize)?,
                registers: locals as usize,
                ..Code::default()
            },
            globals,
            variants,
            ints: HashMap::new(),
            fuse,
            next: locals as usize,
            loops: Vec::new(),
        })
    }

    fn emit(&mut self, op: Op, span: Span) -> usize {
        self.code.ops.push(op);
        self.code.spans.push(span);
        self.code.ops.len() - 1
    }

    fn here(&self) -> usize {
        self.code.ops.len()
    }

    /// A new temporary, free again once `self.next` is set back.
    fn temp(&mut self) -> C<Reg> {
        let t = reg(self.next)?;
        self.next += 1;
        self.code.registers = self.code.registers.max(self.next);
        Ok(t)
    }

    /// Makes the jump at `at` go to the next instruction.
    fn land(&mut self, at: usize) -> C<()> {
        let to = self.here();
        match &mut self.code.ops[at] {
            Op::Jump(t) | Op::JumpIf(_, t) | Op::JumpIfNot(_, t) => *t = to as u32,
            Op::UnlessEq(_, _, t)
            | Op::UnlessNe(_, _, t)
            | Op::UnlessLt(_, _, t)
            | Op::UnlessLe(_, _, t)
            | Op::UnlessGt(_, _, t)
            | Op::UnlessGe(_, _, t)
            | Op::UnlessEqK(_, _, t)
            | Op::UnlessNeK(_, _, t)
            | Op::UnlessLtK(_, _, t)
            | Op::UnlessLeK(_, _, t)
            | Op::UnlessGtK(_, _, t)
            | Op::UnlessGeK(_, _, t) => *t = index16(to - (at + 1))?,
            op => unreachable!("{op:?} doesn't jump"),
        }
        Ok(())
    }

    fn land_all(&mut self, jumps: Vec<usize>) -> C<()> {
        jumps.into_iter().try_for_each(|j| self.land(j))
    }

    /// Evaluates a condition, and gives the jumps taken if it's false.
    fn unless(&mut self, cond: &Expr) -> C<Vec<usize>> {
        let mark = self.next;
        let jump = match &cond.kind {
            _ if !self.fuse => Op::JumpIfNot(self.operand(cond)?, 0),
            ExprKind::Logical(LogicOp::And, a, b) => {
                let mut jumps = self.unless(a)?;
                jumps.extend(self.unless(b)?);
                return Ok(jumps);
            }
            ExprKind::Binary(op, a, b)
                if !matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
                ) =>
            {
                if let Some(k) = self.literal(b)? {
                    let a = self.operand(a)?;
                    match op {
                        BinOp::Eq => Op::UnlessEqK(a, k, 0),
                        BinOp::NotEq => Op::UnlessNeK(a, k, 0),
                        BinOp::Lt => Op::UnlessLtK(a, k, 0),
                        BinOp::Le => Op::UnlessLeK(a, k, 0),
                        BinOp::Gt => Op::UnlessGtK(a, k, 0),
                        _ => Op::UnlessGeK(a, k, 0),
                    }
                } else {
                    let (a, b) = self.operands(a, b)?;
                    match op {
                        BinOp::Eq => Op::UnlessEq(a, b, 0),
                        BinOp::NotEq => Op::UnlessNe(a, b, 0),
                        BinOp::Lt => Op::UnlessLt(a, b, 0),
                        BinOp::Le => Op::UnlessLe(a, b, 0),
                        BinOp::Gt => Op::UnlessGt(a, b, 0),
                        _ => Op::UnlessGe(a, b, 0),
                    }
                }
            }
            _ => Op::JumpIfNot(self.operand(cond)?, 0),
        };
        self.next = mark;
        Ok(vec![self.emit(jump, cond.span)])
    }

    /// The constant, if `e` is a number written in the source.
    fn literal(&mut self, e: &Expr) -> C<Option<u16>> {
        match number(e) {
            Some(v) => self.add_constant(v).map(Some),
            None => Ok(None),
        }
    }

    // ---------- statements ----------

    /// Runs a block. With `d`, its value goes there: that of the last
    /// statement if it's an expression, otherwise `()`.
    fn block(&mut self, b: &Block, d: Option<Reg>) -> C<()> {
        self.stmts(&b.stmts, d, b.span)
    }

    fn stmts(&mut self, stmts: &[Stmt], d: Option<Reg>, span: Span) -> C<()> {
        let (last, rest) = match stmts.split_last() {
            Some(x) => x,
            None => {
                if let Some(d) = d {
                    self.emit(Op::Unit(d), span);
                }
                return Ok(());
            }
        };
        for s in rest {
            self.stmt(s)?;
        }
        match (&last.kind, d) {
            (StmtKind::Expr(e), Some(d)) => self.expr(e, d),
            (_, None) => self.stmt(last),
            (_, Some(d)) => {
                self.stmt(last)?;
                self.emit(Op::Unit(d), last.span);
                Ok(())
            }
        }
    }

    fn stmt(&mut self, s: &Stmt) -> C<()> {
        let mark = self.next;
        match &s.kind {
            StmtKind::Expr(e) => self.discard(e)?,
            StmtKind::Let {
                value,
                target,
                write_back,
                ..
            } => match target {
                Res::Local(slot) => {
                    let slot = reg(*slot as usize)?;
                    self.expr(value, slot)?;
                    if let Some(place) = write_back {
                        self.move_out(place, slot)?;
                    }
                }
                Res::Global(g) => {
                    let v = self.temp()?;
                    self.expr(value, v)?;
                    self.emit(Op::SetGlobal(index16(*g as usize)?, v), s.span);
                }
                _ => self.discard(value)?, // `let _ = ...`
            },
            StmtKind::Assign {
                target,
                value,
                grows,
            } => {
                let growth = if *grows {
                    let is_concat = |_: &str, g| is_concat(&self.globals[g as usize]);
                    growth(target, value, is_concat)
                } else {
                    None
                };
                match growth {
                    Some((xs, added)) => self.grow(target, xs, added)?,
                    None => self.assign(target, value)?,
                }
            }
            StmtKind::Return(e) => {
                let v = match e {
                    Some(e) => self.operand(e)?,
                    None => {
                        let t = self.temp()?;
                        self.emit(Op::Unit(t), s.span);
                        t
                    }
                };
                self.emit(Op::Return(v), s.span);
            }
            StmtKind::While { cond, body } => {
                let start = self.here();
                let done = self.unless(cond)?;
                self.start_loop();
                self.block(body, None)?;
                self.emit(Op::Jump(start as u32), s.span);
                self.land_all(done)?;
                let l = self.loops.pop().expect("this loop");
                self.land_all(l.breaks)?;
                for j in l.continues {
                    self.code.ops[j] = Op::Jump(start as u32);
                }
            }
            StmtKind::For {
                iter, body, slot, ..
            } => {
                // `t` holds what the loop goes through: changing the array
                // inside the loop doesn't change what it visits.
                let t = self.temp()?;
                self.temp()?; // the position in it
                self.expr(iter, t)?;
                self.emit(Op::Iter(t), iter.span);
                let enter = self.emit(Op::Jump(0), s.span);
                let start = self.here();
                self.start_loop();
                self.block(body, None)?;
                let l = self.loops.pop().expect("this loop");
                self.land(enter)?;
                self.land_all(l.continues)?;
                let back = u16::try_from(self.here() + 1 - start).map_err(|_| Unsupported)?;
                self.emit(Op::Next(t, reg(*slot as usize)?, back), iter.span);
                self.land_all(l.breaks)?;
                self.emit(Op::Clear(t), s.span);
                self.emit(Op::Clear(t + 1), s.span);
            }
            StmtKind::Break | StmtKind::Continue => {
                // `f(xs, if done { break } else { 1 })`: `xs` is already in
                // a temporary. Left there, the next change to it would copy
                // the whole array.
                let first = self.loops.last().ok_or(Unsupported)?.temporaries;
                for t in first..self.next {
                    self.emit(Op::Clear(reg(t)?), s.span);
                }
                let j = self.emit(Op::Jump(0), s.span);
                let l = self.loops.last_mut().ok_or(Unsupported)?;
                match s.kind {
                    StmtKind::Break => l.breaks.push(j),
                    _ => l.continues.push(j),
                }
            }
            StmtKind::Fn(_)
            | StmtKind::Struct(_)
            | StmtKind::Enum(_)
            | StmtKind::Import(_)
            | StmtKind::Module { .. } => {}
            StmtKind::LetTuple { pattern, value, .. } => {
                let v = self.temp()?;
                self.expr(value, v)?;
                self.code.let_patterns.push(pattern.clone());
                let k = index16(self.code.let_patterns.len() - 1)?;
                self.emit(Op::Unpack(v, k), s.span);
            }
        }
        self.next = mark;
        Ok(())
    }

    fn start_loop(&mut self) {
        self.loops.push(Loop {
            temporaries: self.next,
            breaks: Vec::new(),
            continues: Vec::new(),
        });
    }

    fn assign(&mut self, target: &Expr, value: &Expr) -> C<()> {
        if let Some(slot) = local(target) {
            return self.expr(value, reg(slot)?);
        }
        let v = self.temp()?;
        self.expr(value, v)?;
        // `xs[i] = v`
        if let ExprKind::Index { target: xs, index } = &target.kind {
            if let Some(slot) = local(xs) {
                let i = self.operand(index)?;
                self.emit(Op::SetIndex(reg(slot)?, i, v), target.span);
                return Ok(());
            }
        }
        let indexes = reg(self.next)?;
        let path = self.path(target)?;
        self.emit(Op::Store(path, v, indexes), target.span);
        Ok(())
    }

    /// `place = push(place, v)`, `place = place + ys`: see
    /// `Interpreter::grow`.
    fn grow(&mut self, target: &Expr, xs: &Expr, added: Growth) -> C<()> {
        let exprs = match &added {
            Growth::Item(e) => vec![*e],
            Growth::Arrays(es) => es.clone(),
        };
        let n = u16::try_from(exprs.len()).map_err(|_| Unsupported)?;
        // A plain variable that what's added doesn't change.
        if let (Some(slot), false) = (local(target), exprs.iter().any(|e| assigns(e))) {
            let slot = reg(slot)?;
            if let Growth::Item(e) = added {
                let v = self.operand(e)?;
                self.emit(Op::Push(slot, v), xs.span);
                return Ok(());
            }
            let first = self.temps(&exprs)?;
            self.emit(Op::Join(slot, first, n), xs.span);
            return Ok(());
        }
        let before = self.temp()?;
        self.expr(xs, before)?;
        self.temps(&exprs)?;
        let path = self.path(target)?;
        let op = match added {
            Growth::Item(_) => Op::PushAt(path, before),
            Growth::Arrays(_) => Op::JoinAt(path, before, n),
        };
        self.emit(op, xs.span);
        Ok(())
    }

    /// See `Interpreter::move_out`. If an index fails, nothing is moved
    /// and the program goes on: the write-back reports the error.
    fn move_out(&mut self, place: &Expr, v: Reg) -> C<()> {
        let start = self.here() as u32;
        let indexes = reg(self.next)?;
        let path = self.path(place)?;
        self.emit(Op::MoveOut(path, v, indexes), place.span);
        self.code.may_fail.push((start, self.here() as u32));
        Ok(())
    }

    /// Puts the indexes of an assignment target like `xs[i].field[j]` in
    /// the next registers, the last one first.
    fn path(&mut self, target: &Expr) -> C<u16> {
        let mut steps = Vec::new();
        let mut cur = target;
        let slot = loop {
            match &cur.kind {
                ExprKind::Var {
                    res: Res::Local(s), ..
                } => break reg(*s as usize)?,
                ExprKind::Index { target, index } => {
                    let t = self.temp()?;
                    self.expr(index, t)?;
                    steps.push(PathStep::Index(cur.span));
                    cur = target;
                }
                ExprKind::Field { target, index, .. } => {
                    steps.push(PathStep::Field(*index));
                    cur = target;
                }
                _ => return Err(Unsupported),
            }
        };
        self.code.paths.push(Path {
            slot,
            steps,
            span: target.span,
        });
        index16(self.code.paths.len() - 1)
    }

    // ---------- expressions ----------

    /// Evaluates `e` only for what it does.
    fn discard(&mut self, e: &Expr) -> C<()> {
        match &e.kind {
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => self.if_else(cond, then, otherwise.as_deref(), None, e.span),
            ExprKind::Block(b) => self.block(b, None),
            _ => {
                let mark = self.next;
                let t = self.temp()?;
                self.expr(e, t)?;
                self.emit(Op::Clear(t), e.span);
                self.next = mark;
                Ok(())
            }
        }
    }

    fn if_else(
        &mut self,
        cond: &Expr,
        then: &Block,
        otherwise: Option<&Expr>,
        d: Option<Reg>,
        span: Span,
    ) -> C<()> {
        let to_else = self.unless(cond)?;
        self.block(then, d)?;
        if otherwise.is_none() && d.is_none() {
            return self.land_all(to_else);
        }
        let to_end = self.emit(Op::Jump(0), span);
        self.land_all(to_else)?;
        match (otherwise, d) {
            (Some(e), Some(d)) => self.expr(e, d)?,
            (Some(e), None) => self.discard(e)?,
            (None, Some(d)) => {
                self.emit(Op::Unit(d), span);
            }
            (None, None) => {}
        }
        self.land(to_end)
    }

    /// The register that has `e`'s value: a local variable's own register,
    /// or a new temporary.
    fn operand(&mut self, e: &Expr) -> C<Reg> {
        if let Some(slot) = local(e) {
            return reg(slot);
        }
        let t = self.temp()?;
        self.expr(e, t)?;
        Ok(t)
    }

    /// The registers of `a` and `b`, evaluated in that order. A variable is
    /// copied first if evaluating `b` could change it: `x + { x = 1; 2 }`.
    fn operands(&mut self, a: &Expr, b: &Expr) -> C<(Reg, Reg)> {
        let a = if local(a).is_some() && assigns(b) {
            let t = self.temp()?;
            self.expr(a, t)?;
            t
        } else {
            self.operand(a)?
        };
        Ok((a, self.operand(b)?))
    }

    /// Evaluates `es` into new temporaries, one after another, and gives
    /// the first one's register.
    fn temps<E: std::borrow::Borrow<Expr>>(&mut self, es: &[E]) -> C<Reg> {
        let first = reg(self.next)?;
        for e in es {
            let t = self.temp()?;
            self.expr(e.borrow(), t)?;
        }
        Ok(first)
    }

    /// Evaluates keys and values into new temporaries.
    fn entries(&mut self, entries: &[(Expr, Expr)]) -> C<Reg> {
        let all: Vec<&Expr> = entries.iter().flat_map(|(k, v)| [k, v]).collect();
        self.temps(&all)
    }

    fn add_constant(&mut self, v: Value) -> C<u16> {
        let int = match v {
            Value::Int(n) => Some(n),
            _ => None,
        };
        if let Some(k) = int.and_then(|n| self.ints.get(&n)) {
            return Ok(*k);
        }
        self.code.consts.push(v);
        let k = index16(self.code.consts.len() - 1)?;
        if let Some(n) = int {
            self.ints.insert(n, k);
        }
        Ok(k)
    }

    fn constant(&mut self, v: Value, d: Reg, span: Span) -> C<()> {
        let k = self.add_constant(v)?;
        self.emit(Op::Const(d, k), span);
        Ok(())
    }

    /// Evaluates `e` into register `d`. `d` changes only once everything
    /// `e` reads has been read, so it can be a variable `e` uses.
    fn expr(&mut self, e: &Expr, d: Reg) -> C<()> {
        let mark = self.next;
        let span = e.span;
        match &e.kind {
            ExprKind::Int(n) => match i32::try_from(*n) {
                Ok(n) => {
                    self.emit(Op::Int(d, n), span);
                }
                Err(_) => self.constant(Value::Int(*n), d, span)?,
            },
            ExprKind::Float(x) => self.constant(Value::Float(*x), d, span)?,
            ExprKind::Bool(b) => {
                self.emit(Op::Bool(d, *b), span);
            }
            ExprKind::Str(s) => self.constant(Value::Str(s.clone()), d, span)?,
            ExprKind::Var { res, name } => match res {
                Res::Local(s) => {
                    let s = reg(*s as usize)?;
                    if s != d {
                        self.emit(Op::Move(d, s), span);
                    }
                }
                Res::Global(g) => {
                    let g = index16(*g as usize)?;
                    let at = self.emit(Op::Global(d, g), span);
                    self.code.names.insert(at as u32, name.clone());
                }
                Res::Builtin(b) => self.constant(Value::Builtin(*b), d, span)?,
                Res::Variant(e, v) => {
                    let none = Value::Enum(Arc::new(EnumValue {
                        layout: self.variants[&(*e, *v)].clone(),
                        fields: Vec::new(),
                    }));
                    self.constant(none, d, span)?;
                }
                Res::Unresolved => return Err(Unsupported),
            },
            ExprKind::Array(items) => {
                // A few at a time, so that a long one doesn't need as many
                // registers: a call clears all of its registers.
                let mut parts = items.chunks(ARRAY_PART);
                let t = if items.len() > ARRAY_PART {
                    self.temp()?
                } else {
                    d
                };
                let first = self.temps(parts.next().unwrap_or_default())?;
                let n = items.len().min(ARRAY_PART) as u16;
                self.emit(Op::Array(t, first, n), span);
                for part in parts {
                    self.next = first as usize;
                    self.temps(part)?;
                    self.emit(Op::Extend(t, first, part.len() as u16), span);
                }
                if t != d {
                    self.emit(Op::Move(d, t), span);
                }
            }
            ExprKind::ToFloat(_) | ExprKind::ToF32(_) | ExprKind::Unary(UnOp::Neg, _)
                if number(e).is_some() =>
            {
                let v = number(e).ok_or(Unsupported)?;
                self.constant(v, d, span)?;
            }
            ExprKind::Unary(op, a) => {
                let a = self.operand(a)?;
                self.emit(
                    match op {
                        UnOp::Neg => Op::Neg(d, a),
                        UnOp::Not => Op::Not(d, a),
                    },
                    span,
                );
            }
            ExprKind::ToFloat(a) => {
                let a = self.operand(a)?;
                self.emit(Op::ToFloat(d, a), span);
            }
            ExprKind::ToF32(a) => {
                let a = self.operand(a)?;
                self.emit(Op::ToF32(d, a), span);
            }
            ExprKind::Binary(
                op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem),
                a,
                b,
            ) if number(b).is_some() => {
                let k = self.literal(b)?.ok_or(Unsupported)?;
                let a = self.operand(a)?;
                let op = match op {
                    BinOp::Add => Op::AddK(d, a, k),
                    BinOp::Sub => Op::SubK(d, a, k),
                    BinOp::Mul => Op::MulK(d, a, k),
                    BinOp::Div => Op::DivK(d, a, k),
                    _ => Op::RemK(d, a, k),
                };
                self.emit(op, span);
            }
            ExprKind::Binary(op, a, b) => {
                let (a, b) = self.operands(a, b)?;
                let op = match op {
                    BinOp::Add => Op::Add(d, a, b),
                    BinOp::Sub => Op::Sub(d, a, b),
                    BinOp::Mul => Op::Mul(d, a, b),
                    BinOp::Div => Op::Div(d, a, b),
                    BinOp::Rem => Op::Rem(d, a, b),
                    BinOp::Eq => Op::Eq(d, a, b),
                    BinOp::NotEq => Op::Ne(d, a, b),
                    BinOp::Lt => Op::Lt(d, a, b),
                    BinOp::Le => Op::Le(d, a, b),
                    BinOp::Gt => Op::Gt(d, a, b),
                    BinOp::Ge => Op::Ge(d, a, b),
                };
                self.emit(op, span);
            }
            ExprKind::Logical(op, a, b) => {
                // Not straight into `d`: `b` may read it.
                let t = self.temp()?;
                self.expr(a, t)?;
                let done = self.emit(
                    match op {
                        LogicOp::And => Op::JumpIfNot(t, 0),
                        LogicOp::Or => Op::JumpIf(t, 0),
                    },
                    span,
                );
                self.expr(b, t)?;
                self.land(done)?;
                self.emit(Op::Move(d, t), span);
            }
            ExprKind::Range(a, b) => {
                let (a, b) = self.operands(a, b)?;
                self.emit(Op::Range(d, a, b), span);
            }
            ExprKind::Index { target, index } => {
                let (t, i) = self.operands(target, index)?;
                self.emit(Op::Index(d, t, i), span);
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => self.if_else(cond, then, otherwise.as_deref(), Some(d), span)?,
            ExprKind::Block(b) => self.block(b, Some(d))?,
            ExprKind::Lambda(def) => {
                self.code.lambdas.push(def.clone());
                let k = index16(self.code.lambdas.len() - 1)?;
                self.emit(Op::Lambda(d, k), span);
            }
            ExprKind::Call { callee, args } => self.call(callee, args, d, span)?,
            ExprKind::Tuple(items) => {
                let first = self.temps(items)?;
                self.emit(Op::Tuple(d, first, index16(items.len())?), span);
            }
            ExprKind::Interp(pieces) => {
                let first = self.temps(pieces)?;
                self.emit(Op::Interp(d, first, index16(pieces.len())?), span);
            }
            ExprKind::MapLit(entries) => {
                // In parts, like an array.
                let mut parts = entries.chunks(ARRAY_PART);
                let t = if entries.len() > ARRAY_PART {
                    self.temp()?
                } else {
                    d
                };
                let first = self.entries(parts.next().unwrap_or_default())?;
                let n = entries.len().min(ARRAY_PART) as u16;
                self.emit(Op::Map(t, first, n), span);
                for part in parts {
                    self.next = first as usize;
                    self.entries(part)?;
                    self.emit(Op::Entries(t, first, part.len() as u16), span);
                }
                if t != d {
                    self.emit(Op::Move(d, t), span);
                }
            }
            ExprKind::Field { target, index, .. } => {
                let t = self.operand(target)?;
                self.emit(Op::Field(d, t, index16(*index as usize)?), span);
            }
            ExprKind::StructLit {
                fields,
                positions,
                layout,
                variant,
                ..
            } => {
                // Evaluated in the order written, stored in declaration
                // order.
                let first = reg(self.next)?;
                for _ in fields {
                    self.temp()?;
                }
                for ((_, e, _), pos) in fields.iter().zip(positions) {
                    self.expr(e, first + index16(*pos as usize)?)?;
                }
                if let Some(v) = variant {
                    self.variant(v.clone(), fields.len(), first, d, span)?;
                } else {
                    let layout = layout.clone().ok_or(Unsupported)?;
                    self.code.structs.push(layout);
                    let k = index16(self.code.structs.len() - 1)?;
                    self.emit(Op::Struct(d, first, k), span);
                }
            }
            ExprKind::Match { value, arms } => self.match_(value, arms, d, span)?,
            ExprKind::Try(a) => {
                let a = self.operand(a)?;
                self.emit(Op::Try(d, a), span);
            }
            ExprKind::TypeOf { arg, id } => {
                self.discard(arg)?;
                self.emit(Op::TypeName(d, *id), span);
            }
            ExprKind::Pod { kind, callee, args } => {
                let f = self.temp()?;
                self.expr(callee, f)?;
                self.temps(args)?;
                self.code.pods.push(PodCall {
                    kind: *kind,
                    waits: args
                        .iter()
                        .map(|a| matches!(a.kind, ExprKind::PodWait(_)))
                        .collect(),
                });
                let k = index16(self.code.pods.len() - 1)?;
                self.emit(Op::Pod(d, f, k), span);
            }
            // The future itself: the pod waits for it (see `spawn`).
            ExprKind::PodWait(a) => self.expr(a, d)?,
            ExprKind::Await { future, fallback } => {
                let f = self.operand(future)?;
                match fallback {
                    None => {
                        self.emit(Op::Await(d, f), span);
                    }
                    Some(fallback) => {
                        self.emit(Op::AwaitElse(d, f), span);
                        let done = self.emit(Op::Jump(0), span);
                        self.expr(fallback, d)?;
                        self.land(done)?;
                    }
                }
            }
        }
        self.next = mark;
        Ok(())
    }

    fn variant(
        &mut self,
        layout: Arc<VariantLayout>,
        n: usize,
        first: Reg,
        d: Reg,
        span: Span,
    ) -> C<()> {
        self.code.variants.push((layout, n));
        let k = index16(self.code.variants.len() - 1)?;
        self.emit(Op::Variant(d, first, k), span);
        Ok(())
    }

    /// Tries the arms in order: the first one whose pattern fits, and whose
    /// guard holds, gives the value.
    fn match_(&mut self, value: &Expr, arms: &[Arm], d: Reg, span: Span) -> C<()> {
        // Later arms still look at the value after a guard has run.
        let guard_assigns = arms.iter().any(|a| a.guard.as_ref().is_some_and(assigns));
        let v = if guard_assigns {
            let t = self.temp()?;
            self.expr(value, t)?;
            t
        } else {
            self.operand(value)?
        };
        let mut done = Vec::new();
        for arm in arms {
            self.code.patterns.push(arm.pattern.clone());
            let k = index16(self.code.patterns.len() - 1)?;
            self.emit(Op::Match(v, k), arm.span);
            let mut next = vec![self.emit(Op::Jump(0), arm.span)];
            if let Some(g) = &arm.guard {
                next.extend(self.unless(g)?);
            }
            self.expr(&arm.body, d)?;
            done.push(self.emit(Op::Jump(0), arm.span));
            self.land_all(next)?;
        }
        self.emit(Op::NoMatch, span);
        self.land_all(done)?;
        if v >= self.code.locals {
            self.emit(Op::Clear(v), span);
        }
        Ok(())
    }

    fn call(&mut self, callee: &Expr, args: &[Expr], d: Reg, span: Span) -> C<()> {
        match &callee.kind {
            // `Circle(1.0)`: build an enum value.
            ExprKind::Var {
                res: Res::Variant(e, v),
                ..
            } => {
                let first = self.temps(args)?;
                let layout = self.variants[&(*e, *v)].clone();
                self.variant(layout, args.len(), first, d, span)
            }
            ExprKind::Var {
                res: Res::Builtin(b),
                ..
            } => {
                if let (Builtin::Len, [xs]) = (b, args) {
                    let xs = self.operand(xs)?;
                    self.emit(Op::Len(d, xs), span);
                    return Ok(());
                }
                let n = u8::try_from(args.len()).map_err(|_| Unsupported)?;
                let first = self.temps(args)?;
                self.emit(Op::CallBuiltin(*b, n, first, d), span);
                Ok(())
            }
            // A named function is there before any code runs. (A `let` that
            // holds a lambda may not be, so it's read first, below.)
            ExprKind::Var {
                res: Res::Global(g),
                ..
            } if args.len() <= u8::MAX as usize
                && matches!(&self.globals[*g as usize], Value::Func(c) if c.def.name.is_some()
                    && c.def.global == *g) =>
            {
                let g = index16(*g as usize)?;
                let first = self.temps(args)?;
                self.emit(Op::CallGlobal(g, args.len() as u8, first, d), span);
                Ok(())
            }
            _ => {
                let f = self.temp()?;
                self.expr(callee, f)?;
                self.temps(args)?;
                self.emit(Op::CallValue(f, index16(args.len())?, d), span);
                Ok(())
            }
        }
    }
}

fn index16(n: usize) -> C<u16> {
    u16::try_from(n).map_err(|_| Unsupported)
}

/// The value, if `e` is a number written in the source, converted as the
/// checker asks (`x * 2` with a float `x`).
fn number(e: &Expr) -> Option<Value> {
    match &e.kind {
        ExprKind::Int(n) => Some(Value::Int(*n)),
        ExprKind::Float(x) => Some(Value::Float(*x)),
        ExprKind::Unary(UnOp::Neg, a) => negate(&number(a)?, e.span).ok(),
        ExprKind::ToFloat(a) => match number(a)? {
            Value::Int(n) => Some(Value::Float(n as f64)),
            v => Some(v),
        },
        ExprKind::ToF32(a) => match number(a)? {
            Value::Int(n) => Some(Value::F32(n as f32)),
            Value::Float(x) => Some(Value::F32(x as f32)),
            v => Some(v),
        },
        _ => None,
    }
}

/// The slot, if `e` is just a local variable.
fn local(e: &Expr) -> Option<usize> {
    match e.kind {
        ExprKind::Var {
            res: Res::Local(s), ..
        } => Some(s as usize),
        _ => None,
    }
}

/// Could evaluating `e` assign to a variable that already exists? Only a
/// block inside it can: calls and lambdas have their own variables.
fn assigns(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::Str(_)
        | ExprKind::Var { .. }
        | ExprKind::Lambda(_) => false,
        ExprKind::Array(es) | ExprKind::Tuple(es) | ExprKind::Interp(es) => es.iter().any(assigns),
        ExprKind::MapLit(es) => es.iter().any(|(k, v)| assigns(k) || assigns(v)),
        ExprKind::Unary(_, a)
        | ExprKind::ToFloat(a)
        | ExprKind::ToF32(a)
        | ExprKind::Try(a)
        | ExprKind::PodWait(a)
        | ExprKind::Field { target: a, .. }
        | ExprKind::TypeOf { arg: a, .. } => assigns(a),
        ExprKind::Binary(_, a, b)
        | ExprKind::Logical(_, a, b)
        | ExprKind::Range(a, b)
        | ExprKind::Index {
            target: a,
            index: b,
        } => assigns(a) || assigns(b),
        ExprKind::Call { callee, args } | ExprKind::Pod { callee, args, .. } => {
            assigns(callee) || args.iter().any(assigns)
        }
        ExprKind::StructLit { fields, .. } => fields.iter().any(|(_, e, _)| assigns(e)),
        ExprKind::Await { future, fallback } => {
            assigns(future) || fallback.as_deref().is_some_and(assigns)
        }
        ExprKind::Match { value, arms } => {
            assigns(value)
                || arms
                    .iter()
                    .any(|a| assigns(&a.body) || a.guard.as_ref().is_some_and(assigns))
        }
        ExprKind::If {
            cond,
            then,
            otherwise,
        } => assigns(cond) || block_assigns(then) || otherwise.as_deref().is_some_and(assigns),
        ExprKind::Block(b) => block_assigns(b),
    }
}

fn block_assigns(b: &Block) -> bool {
    b.stmts.iter().any(|s| match &s.kind {
        StmtKind::Assign { .. } => true,
        StmtKind::Let { value: e, .. }
        | StmtKind::LetTuple { value: e, .. }
        | StmtKind::Expr(e) => assigns(e),
        StmtKind::Return(e) => e.as_ref().is_some_and(assigns),
        StmtKind::While { cond, body } => assigns(cond) || block_assigns(body),
        StmtKind::For { iter, body, .. } => assigns(iter) || block_assigns(body),
        StmtKind::Fn(_)
        | StmtKind::Struct(_)
        | StmtKind::Enum(_)
        | StmtKind::Import(_)
        | StmtKind::Module { .. }
        | StmtKind::Break
        | StmtKind::Continue => false,
    })
}
