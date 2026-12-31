//! The tree-walking interpreter: runs statements and expressions straight
//! from the syntax tree. The bytecode VM (`vm.rs`) normally does that; this
//! is the reference it's tested against (`FLOCK_ENGINE=tree`), and runs the
//! few functions that are too large for the VM.

use super::*;

impl Interpreter {
    pub(super) fn frame(&mut self) -> &mut Vec<Value> {
        self.frames.last_mut().expect("frame")
    }

    // ---------- statements ----------

    pub(super) fn exec(&mut self, stmt: &Stmt) -> R<Value> {
        match &stmt.kind {
            StmtKind::Let {
                value,
                target,
                write_back,
                ..
            } => {
                let v = self.eval(value)?;
                if let Some(place) = write_back {
                    self.move_out(place, &v);
                }
                match target {
                    Res::Local(s) => self.frame()[*s as usize] = v,
                    Res::Global(g) => self.set_global(*g, v),
                    _ => {} // `let _ = ...`
                }
                Ok(Value::Unit)
            }
            StmtKind::LetTuple { pattern, value, .. } => {
                let v = self.eval(value)?;
                unpack(
                    pattern,
                    v,
                    self.frames.last_mut().expect("frame"),
                    &mut self.globals,
                );
                Ok(Value::Unit)
            }
            StmtKind::Assign {
                target,
                value,
                grows,
            } => {
                if *grows {
                    let is_concat = |_: &str, g| is_concat(&self.globals[g as usize]);
                    if let Some((xs, added)) = growth(target, value, is_concat) {
                        return self.grow(target, xs, added);
                    }
                }
                let v = self.eval(value)?;
                self.assign(target, v)?;
                Ok(Value::Unit)
            }
            StmtKind::Fn(_)
            | StmtKind::Struct(_)
            | StmtKind::Enum(_)
            | StmtKind::Import(_)
            | StmtKind::Module { .. } => Ok(Value::Unit),
            StmtKind::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e)?,
                    None => Value::Unit,
                };
                Err(Ctrl::Return(v))
            }
            StmtKind::Break => Err(Ctrl::Break),
            StmtKind::Continue => Err(Ctrl::Continue),
            StmtKind::While { cond, body } => {
                loop {
                    if !self.eval(cond)?.as_bool() {
                        break;
                    }
                    match self.block(body) {
                        Ok(_) | Err(Ctrl::Continue) => {}
                        Err(Ctrl::Break) => break,
                        Err(other) => return Err(other),
                    }
                }
                Ok(Value::Unit)
            }
            StmtKind::For {
                iter, body, slot, ..
            } => {
                let it = self.eval(iter)?;
                let slot = *slot as usize;
                match it {
                    Value::Range(a, b) => {
                        for i in a..b {
                            if self.loop_body(slot, Value::Int(i), body)? {
                                break;
                            }
                        }
                    }
                    Value::Array(items) => {
                        // Iterates over a snapshot: changing the array inside
                        // the loop doesn't change what the loop visits.
                        for v in items.iter() {
                            if self.loop_body(slot, v, body)? {
                                break;
                            }
                        }
                    }
                    Value::Str(s) => {
                        for ch in s.chars() {
                            if self.loop_body(slot, Value::str(&ch.to_string()), body)? {
                                break;
                            }
                        }
                    }
                    Value::Map(m) => {
                        // A snapshot, in key order: `(key, value)` pairs.
                        for (k, v) in m.iter() {
                            let pair = Value::Tuple(Arc::new(vec![k.0.clone(), v.clone()]));
                            if self.loop_body(slot, pair, body)? {
                                break;
                            }
                        }
                    }
                    Value::Set(set) => {
                        for k in set.iter() {
                            if self.loop_body(slot, k.0.clone(), body)? {
                                break;
                            }
                        }
                    }
                    Value::Mailbox(m) => {
                        while let Some(message) = self.receive(&m, iter.span)? {
                            if self.loop_body(slot, message, body)? {
                                break;
                            }
                        }
                    }
                    other => {
                        return Err(rt(
                            format!("cannot loop over a {}", other.type_name()),
                            iter.span,
                        ))
                    }
                }
                Ok(Value::Unit)
            }
            StmtKind::Expr(e) => self.eval(e),
        }
    }

    /// Runs one loop iteration. Returns true on `break`.
    pub(super) fn loop_body(&mut self, slot: usize, item: Value, body: &Block) -> R<bool> {
        self.frame()[slot] = item;
        match self.block(body) {
            Ok(_) | Err(Ctrl::Continue) => Ok(false),
            Err(Ctrl::Break) => Ok(true),
            Err(other) => Err(other),
        }
    }

    /// A block's value is the value of its last statement if that is an
    /// expression, otherwise `()`.
    pub(super) fn block(&mut self, block: &Block) -> R<Value> {
        let mut last = Value::Unit;
        for (i, stmt) in block.stmts.iter().enumerate() {
            let v = self.exec(stmt)?;
            if i + 1 == block.stmts.len() && matches!(stmt.kind, StmtKind::Expr(_)) {
                last = v;
            }
        }
        Ok(last)
    }

    /// `xs = push(xs, item)` or `xs = xs + ys`, where `xs` is a local
    /// variable or a field, index or map value of one (`p.items`,
    /// `grid[i]`, `m["k"]`): add to that array without copying it when this
    /// is its only reference. (`before` is dropped first, so only the place
    /// still holds the array.) Otherwise it's copied, as `push` and `+`
    /// always do.
    pub(super) fn grow(&mut self, target: &Expr, xs: &Expr, added: Growth) -> R<Value> {
        // Like a normal call, `xs` is read before what's added, so keep that
        // value. The item may read the array (`push(xs, len(xs))`) or even
        // assign to it (`push(xs, { xs = ...; 3 })`).
        let before = self.eval(xs)?;
        let added = match added {
            Growth::Item(e) => Added::Item(self.eval(e)?),
            Growth::Arrays(es) if es.len() == 1 => {
                let v = self.eval(es[0])?;
                Added::Array(items(&v, xs.span)?)
            }
            Growth::Arrays(es) => {
                let mut arrays = Vec::with_capacity(es.len());
                for e in es {
                    arrays.push(self.eval(e)?);
                }
                Added::arrays(arrays, xs.span)?
            }
        };
        // A plain variable: its slot directly (assignment's hot path).
        if let ExprKind::Var {
            res: Res::Local(s), ..
        } = &target.kind
        {
            let place = &mut self.frame()[*s as usize];
            if matches!((&before, &*place), (Value::Array(a), Value::Array(b)) if a.same(b)) {
                drop(before);
                if let Value::Array(items) = place {
                    added.add_to(items);
                }
                return Ok(Value::Unit);
            }
            let mut items = items(&before, xs.span)?;
            added.add_to(&mut items);
            self.frame()[*s as usize] = Value::Array(items);
            return Ok(Value::Unit);
        }
        let (slot, steps) = self.place_path(target)?;
        let root = &mut self.frame()[slot];
        grow_at(root, &steps, before, added, xs.span, target.span)?;
        Ok(Value::Unit)
    }

    /// `var s = ...` that will be written back with `place = s` (see
    /// `place::mark_write_backs`): if `place` holds this very value (the
    /// same reference, as after `var s = m[k]`), leave a placeholder there
    /// until the write-back, so `s` holds the only reference and changing
    /// it (`s.xs = push(s.xs, v)`) doesn't copy it. Nothing reads `place`
    /// before the write-back. If the place can't be reached (a missing key)
    /// this does nothing: the write-back reports or adds it as usual.
    pub(super) fn move_out(&mut self, place: &Expr, v: &Value) {
        let Some(id) = heap_id(v) else { return };
        let Ok((slot, steps)) = self.place_path(place) else {
            return;
        };
        if let Ok(Place::Value(p)) = self.place_mut(slot, &steps, false, place.span) {
            if heap_id(p) == Some(id) {
                *p = Value::Unit;
            }
        }
    }

    pub(super) fn assign(&mut self, target: &Expr, value: Value) -> R<()> {
        // A plain variable, the common case: no path to walk.
        if let ExprKind::Var {
            res: Res::Local(s), ..
        } = &target.kind
        {
            self.frame()[*s as usize] = value;
            return Ok(());
        }
        let (slot, steps) = self.place_path(target)?;
        self.place_mut(slot, &steps, true, target.span)?.set(value);
        Ok(())
    }

    /// Flattens an assignment target like `xs[i].field[j]` into its base
    /// variable's slot plus the path to it, evaluating the indexes.
    pub(super) fn place_path(&mut self, target: &Expr) -> R<(usize, Vec<Step>)> {
        let mut steps = Vec::new();
        let mut cur = target;
        let slot = loop {
            match &cur.kind {
                ExprKind::Var {
                    res: Res::Local(s), ..
                } => break *s as usize,
                ExprKind::Index { target, index } => {
                    let i = self.eval(index)?;
                    steps.push(Step::Index(i, cur.span));
                    cur = target;
                }
                ExprKind::Field { target, index, .. } => {
                    steps.push(Step::Field(*index as usize));
                    cur = target;
                }
                _ => return Err(rt("invalid assignment target", target.span)),
            }
        };
        steps.reverse();
        Ok((slot, steps))
    }

    /// The value at `steps` from local `slot`: see [`place_in`].
    pub(super) fn place_mut(
        &mut self,
        slot: usize,
        steps: &[Step],
        add_key: bool,
        span: Span,
    ) -> R<Place<'_>> {
        let frame = self.frames.last_mut().expect("frame");
        place_in(&mut frame[slot], steps, add_key, span)
    }

    // ---------- expressions ----------

    pub(super) fn eval(&mut self, expr: &Expr) -> R<Value> {
        let span = expr.span;
        match &expr.kind {
            ExprKind::Int(n) => Ok(Value::Int(*n)),
            ExprKind::Float(x) => Ok(Value::Float(*x)),
            ExprKind::Bool(b) => Ok(Value::Bool(*b)),
            ExprKind::Str(s) => Ok(Value::Str(s.clone())),
            ExprKind::Var { res, name } => match res {
                Res::Local(s) => Ok(self.frame()[*s as usize].clone()),
                Res::Global(g) => match &self.globals[*g as usize] {
                    v @ (Value::Unsent | Value::Uninit | Value::NotUsed) => {
                        Err(global_error(v, name, span))
                    }
                    v => Ok(v.clone()),
                },
                Res::Builtin(b) => Ok(Value::Builtin(*b)),
                Res::Variant(e, v) => Ok(Value::Enum(Arc::new(EnumValue {
                    layout: self.variant(*e, *v),
                    fields: Vec::new(),
                }))),
                Res::Unresolved => Err(rt(format!("unresolved name `{name}`"), span)),
            },
            ExprKind::Pod { kind, callee, args } => {
                // Arguments are evaluated here, so the pod gets a snapshot of them.
                let f = self.eval(callee)?;
                let mut values = Vec::with_capacity(args.len());
                let mut waits = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                    waits.push(matches!(a.kind, ExprKind::PodWait(_)));
                }
                self.spawn(*kind, f, values, waits, span)
            }
            ExprKind::Await { future, fallback } => {
                let cell = super::pods::future(self.eval(future)?, span)?;
                match (self.await_future(&cell, span), fallback) {
                    (Err(e), Some(f)) => {
                        self.using_fallback(&cell, e)?;
                        self.eval(f)
                    }
                    (r, _) => r,
                }
            }
            ExprKind::TypeOf { arg, id } => {
                self.eval(arg)?; // still runs any side effects in the argument
                Ok(Value::Str(FStr::new(self.type_names[*id as usize].clone())))
            }
            ExprKind::ToFloat(inner) => match self.eval(inner)? {
                Value::Int(n) => Ok(Value::Float(n as f64)),
                other => Ok(other),
            },
            // The future itself: the pod waits for it (see `spawn`).
            ExprKind::PodWait(inner) => self.eval(inner),
            ExprKind::ToF32(inner) => match self.eval(inner)? {
                Value::Int(n) => Ok(Value::F32(n as f32)),
                Value::Float(x) => Ok(Value::F32(x as f32)),
                other => Ok(other),
            },
            ExprKind::Array(items) => {
                let mut out = Builder::new(items.len());
                for e in items {
                    out.push(self.eval(e)?);
                }
                Ok(Value::Array(out.finish()))
            }
            ExprKind::Unary(UnOp::Neg, inner) => negate(&self.eval(inner)?, span),
            ExprKind::Unary(UnOp::Not, inner) => Ok(Value::Bool(!self.eval(inner)?.as_bool())),
            ExprKind::Binary(op, a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                binary(*op, a, b).map_err(|msg| rt(msg, span))
            }
            ExprKind::Logical(op, a, b) => {
                let left = self.eval(a)?.as_bool();
                Ok(Value::Bool(match op {
                    LogicOp::And => left && self.eval(b)?.as_bool(),
                    LogicOp::Or => left || self.eval(b)?.as_bool(),
                }))
            }
            ExprKind::Range(a, b) => match (self.eval(a)?, self.eval(b)?) {
                (Value::Int(a), Value::Int(b)) => Ok(Value::Range(a, b)),
                _ => Err(rt("a range needs two ints", span)),
            },
            ExprKind::Index { target, index } => {
                let t = self.eval(target)?;
                let i = self.eval(index)?;
                index_value(&t, &i).map_err(|m| rt(m, span))
            }
            ExprKind::Interp(pieces) => {
                let mut out = String::new();
                for p in pieces {
                    out.push_str(&self.eval(p)?.to_string());
                }
                Ok(Value::str(&out))
            }
            ExprKind::MapLit(entries) => {
                let mut m = imbl::OrdMap::new();
                for (k, v) in entries {
                    let k = self.eval(k)?;
                    m.insert(Key(k), self.eval(v)?);
                }
                Ok(Value::Map(m))
            }
            ExprKind::Tuple(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.eval(item)?);
                }
                Ok(Value::Tuple(Arc::new(values)))
            }
            ExprKind::Field { target, index, .. } => match self.eval(target)? {
                Value::Struct(s) => Ok(s.fields[*index as usize].clone()),
                Value::Tuple(items) => Ok(items[*index as usize].clone()),
                other => Err(rt(format!("a {} has no fields", other.type_name()), span)),
            },
            ExprKind::StructLit {
                fields,
                positions,
                layout,
                variant,
                ..
            } => {
                // Evaluate in the order written, store in declaration order.
                let mut values = vec![Value::Unit; fields.len()];
                for ((_, e, _), pos) in fields.iter().zip(positions) {
                    values[*pos as usize] = self.eval(e)?;
                }
                if let Some(v) = variant {
                    return Ok(Value::Enum(Arc::new(EnumValue {
                        layout: v.clone(),
                        fields: values,
                    })));
                }
                Ok(Value::Struct(Arc::new(StructValue {
                    layout: layout.clone().expect("checked struct literal"),
                    fields: values,
                })))
            }
            ExprKind::Call { callee, args } => {
                // `Circle(1.0)`: build an enum value.
                if let ExprKind::Var {
                    res: Res::Variant(e, v),
                    ..
                } = &callee.kind
                {
                    let mut fields = Vec::with_capacity(args.len());
                    for a in args {
                        fields.push(self.eval(a)?);
                    }
                    return Ok(Value::Enum(Arc::new(EnumValue {
                        layout: self.variant(*e, *v),
                        fields,
                    })));
                }
                let f = self.eval(callee)?;
                // Fast path: evaluate arguments straight into the new frame.
                if let Value::Func(closure) = &f {
                    let mut frame = Vec::with_capacity(closure.def.frame_size as usize);
                    for a in args {
                        frame.push(self.eval(a)?);
                    }
                    return self.call_with_frame(closure, frame, span);
                }
                let mut values = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                }
                self.call_value(f, values, span)
            }
            ExprKind::Match { value, arms } => {
                let v = self.eval(value)?;
                for arm in arms {
                    if !bind_pattern(&arm.pattern, &v, self.frame()) {
                        continue;
                    }
                    if let Some(g) = &arm.guard {
                        if !self.eval(g)?.as_bool() {
                            continue;
                        }
                    }
                    return self.eval(&arm.body);
                }
                // The checker makes sure some arm always matches.
                Err(rt("no arm of this `match` fits the value", span))
            }
            ExprKind::Try(inner) => match self.eval(inner)? {
                // `Some(x)` / `Ok(x)` are variant 0 of `Option` / `Result`.
                Value::Enum(e) if e.layout.index == 0 => Ok(e.fields[0].clone()),
                other => Err(Ctrl::Return(other)),
            },
            ExprKind::Lambda(def) => {
                // Snapshot the captured variables right now.
                let frame = self.frames.last().expect("frame");
                let captured = def
                    .captures
                    .iter()
                    .map(|(src, dest)| (*dest, frame[*src as usize].clone()))
                    .collect();
                Ok(Value::Func(Arc::new(Closure {
                    def: def.clone(),
                    captured,
                })))
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                if self.eval(cond)?.as_bool() {
                    self.block(then)
                } else if let Some(e) = otherwise {
                    self.eval(e)
                } else {
                    Ok(Value::Unit)
                }
            }
            ExprKind::Block(b) => self.block(b),
        }
    }
}

/// `let (a, (b, _)) = v`: the checker has made sure `v` has this shape.
pub(super) fn unpack(
    pattern: &LetPattern,
    v: Value,
    frame: &mut [Value],
    globals: &mut Arc<Vec<Value>>,
) {
    match pattern {
        LetPattern::Skip => {}
        LetPattern::Name { target, .. } => match target {
            Res::Local(s) => frame[*s as usize] = v,
            Res::Global(g) => Arc::make_mut(globals)[*g as usize] = v,
            _ => {}
        },
        LetPattern::Tuple(parts, _) => {
            let Value::Tuple(items) = v else {
                unreachable!("the checker only allows tuples here")
            };
            for (p, item) in parts.iter().zip(items.iter()) {
                unpack(p, item.clone(), frame, globals);
            }
        }
    }
}

/// Does `v` fit pattern `p`? Stores the names it binds in their slots.
pub(super) fn bind_pattern(p: &Pattern, v: &Value, frame: &mut [Value]) -> bool {
    match (&p.kind, v) {
        (PatternKind::Wildcard, _) => true,
        (PatternKind::Bind { slot, .. }, v) => {
            frame[*slot as usize] = v.clone();
            true
        }
        (PatternKind::Int(a), Value::Int(b)) => a == b,
        (PatternKind::Range(a, b), Value::Int(n)) => a <= n && n < b,
        (PatternKind::Str(a), Value::Str(b)) => **a == **b,
        (PatternKind::Bool(a), Value::Bool(b)) => a == b,
        (PatternKind::Or(alts), v) => alts.iter().any(|a| bind_pattern(a, v, frame)),
        (PatternKind::Tuple(ps), Value::Tuple(items)) => ps
            .iter()
            .zip(items.iter())
            .all(|(p, item)| bind_pattern(p, item, frame)),
        (
            PatternKind::Variant {
                resolved: (_, idx),
                args,
                ..
            },
            Value::Enum(e),
        ) => {
            if e.layout.index != *idx {
                return false;
            }
            match args {
                VariantPats::Unit => true,
                VariantPats::Positional(ps) => ps
                    .iter()
                    .zip(e.fields.iter())
                    .all(|(p, f)| bind_pattern(p, f, frame)),
                VariantPats::Named { fields, .. } => fields
                    .iter()
                    .all(|(_, p, i)| bind_pattern(p, &e.fields[*i as usize], frame)),
            }
        }
        _ => false,
    }
}

/// One step of an assignment target's path (see `Interpreter::place_path`).
pub(super) enum Step {
    Index(Value, Span),
    Field(usize),
}

/// The value at `steps` from `place`, ready to change: each array, struct
/// or tuple on the way is made this place's own first (copy-on-write). With
/// `add_key`, `m[k]` as the last step adds `k`.
pub(super) fn place_in<'a>(
    mut place: &'a mut Value,
    steps: &[Step],
    add_key: bool,
    span: Span,
) -> R<Place<'a>> {
    let last = steps.len().saturating_sub(1);
    for (n, step) in steps.iter().enumerate() {
        place = match (step, place) {
            (Step::Index(k, span), Value::Map(m)) => {
                let key = Key(k.clone());
                if !m.contains_key(&key) {
                    if n != last || !add_key {
                        return Err(rt(missing_key(k), *span));
                    }
                    // `m[k] = v` adds a new key.
                    m.insert(key.clone(), Value::Unit);
                }
                m.get_mut(&key).expect("just checked")
            }
            (Step::Index(i, span), Value::Array(a)) => {
                let k = check_index(i, a.len()).map_err(|m| rt(m, *span))?;
                if n == last && a.value_mut(k).is_none() {
                    return Ok(Place::Number(a, k));
                }
                match a.value_mut(k) {
                    Some(v) => v, // copy-on-write
                    None => return Err(rt("cannot assign inside a number", *span)),
                }
            }
            (Step::Field(k), Value::Struct(rc)) => &mut Arc::make_mut(rc).fields[*k],
            (Step::Field(k), Value::Tuple(rc)) => &mut Arc::make_mut(rc)[*k],
            (Step::Index(_, span), other) => {
                return Err(rt(
                    format!("cannot assign into a {}", other.type_name()),
                    *span,
                ))
            }
            (Step::Field(_), _) => return Err(rt("cannot assign a field here", span)),
        };
    }
    Ok(Place::Value(place))
}

/// Adds to the array at `steps` from `root`, in place if this is its only
/// reference. `before` is the array that was read there. Evaluating what's
/// added may have changed the place since: then it's added to `before`, as
/// normal, and the result assigned.
pub(super) fn grow_at(
    root: &mut Value,
    steps: &[Step],
    before: Value,
    added: Added,
    xs_span: Span,
    span: Span,
) -> R<()> {
    // If the place can't be reached any more (the item replaced the map or
    // shortened the array), it has changed: the general path below assigns
    // like a normal `=`, adding a map key if needed.
    if let Ok(Place::Value(Value::Array(items))) = place_in(root, steps, false, span) {
        if matches!(&before, Value::Array(b) if b.same(items)) {
            // The place still holds the array that was read: drop our
            // extra reference so it can grow in place.
            drop(before);
            added.add_to(items);
            return Ok(());
        }
    }
    let mut items = items(&before, xs_span)?;
    added.add_to(&mut items);
    place_in(root, steps, true, span)?.set(Value::Array(items));
    Ok(())
}

/// What `Interpreter::grow` adds to an array.
pub(super) enum Added {
    Item(Value),
    Array(Array),
    Arrays(Vec<Array>),
}

impl Added {
    pub(super) fn arrays(values: Vec<Value>, span: Span) -> R<Added> {
        let arrays: R<Vec<Array>> = values.iter().map(|v| items(v, span)).collect();
        Ok(Added::Arrays(arrays?))
    }

    pub(super) fn add_to(self, xs: &mut Array) {
        match self {
            Added::Item(v) => xs.push(v),
            Added::Array(a) => xs.extend(&a),
            Added::Arrays(arrays) => arrays.iter().for_each(|a| xs.extend(a)),
        }
    }
}

/// Where an assignment goes (see `Interpreter::place_mut`).
pub(super) enum Place<'a> {
    Value(&'a mut Value),
    /// An element of an array that stores plain numbers, which has no
    /// `Value` to point at.
    Number(&'a mut Array, usize),
}

impl Place<'_> {
    pub(super) fn set(self, v: Value) {
        match self {
            Place::Value(p) => *p = v,
            Place::Number(a, i) => a.set(i, v),
        }
    }
}

/// Which shared value `v` is, for values that are a reference to one: two
/// values with the same id are the same value, not just equal ones.
pub(super) fn heap_id(v: &Value) -> Option<*const ()> {
    match v {
        Value::Array(a) => Some(a.id()),
        Value::Tuple(a) => Some(Arc::as_ptr(a) as *const ()),
        Value::Struct(s) => Some(Arc::as_ptr(s) as *const ()),
        Value::Enum(e) => Some(Arc::as_ptr(e) as *const ()),
        _ => None,
    }
}
