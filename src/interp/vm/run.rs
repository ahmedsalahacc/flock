//! Runs bytecode.

use std::ops::Bound;

use super::*;
use crate::interp::pods::future;
use crate::interp::tree::{bind_pattern, grow_at, heap_id, place_in, unpack, Added, Place, Step};

impl Interpreter {
    /// Calls a compiled function from outside the VM's loop: from the
    /// tree-walker, a built-in or a pod.
    pub(in crate::interp) fn run_code(
        &mut self,
        closure: &Closure,
        code: &'static Code,
        args: impl IntoIterator<Item = Value>,
        span: Span,
    ) -> R<Value> {
        self.enter(span)?;
        self.note_deep_stack();
        let depth = self.depth;
        let base = self.vm.top;
        let waiting = self.vm.callers.len();
        // The loop has the stack in a local variable, which is faster. It
        // gives it back whenever it calls something that may need it.
        let mut stack = std::mem::take(&mut self.vm.stack);
        reserve(&mut stack, base + code.registers);
        for (r, v) in stack[base..].iter_mut().zip(args) {
            *r = v;
        }
        for (slot, v) in &closure.captured {
            stack[base + *slot as usize] = v.clone();
        }
        let r = self.execute(&mut stack, code, base);
        if r.is_err() {
            // The calls that were cut short leave their values behind.
            stack[base..].fill(Value::Unit);
            self.vm.callers.truncate(waiting);
        }
        self.vm.stack = stack;
        self.vm.top = base;
        self.depth = depth - 1;
        r
    }

    /// Runs top-level code. Its variables are kept in `frames[0]` between
    /// runs (the REPL's entries), also when it stops with an error.
    pub(in crate::interp) fn run_top_level(&mut self, code: &'static Code) -> R<Value> {
        let mut stack = std::mem::take(&mut self.vm.stack);
        let base = self.vm.top;
        reserve(&mut stack, base + code.registers);
        let variables = std::mem::take(&mut self.frames[0]);
        let n = variables.len();
        for (r, v) in stack[base..].iter_mut().zip(variables) {
            *r = v;
        }
        let r = self.execute(&mut stack, code, base);
        self.frames[0] = drain(&mut stack, base, n);
        stack[base..].fill(Value::Unit);
        self.vm.callers.clear();
        self.vm.stack = stack;
        self.vm.top = base;
        self.depth = 1;
        r
    }

    /// Runs `code` with its registers from `base`, and everything it calls,
    /// until it returns.
    fn execute(&mut self, st: &mut Vec<Value>, code: &'static Code, base: usize) -> R<Value> {
        let outermost = self.vm.callers.len();
        let (mut code, mut base, mut pc) = (code, base, 0usize);

        /// The register `$r` of the current call.
        macro_rules! reg {
            ($r:expr) => {
                st[base + $r as usize]
            };
        }
        /// The value of an operand: moved out of a temporary, copied from
        /// a local.
        macro_rules! take {
            ($r:expr) => {
                if $r >= code.locals {
                    std::mem::replace(&mut reg!($r), Value::Unit)
                } else {
                    reg!($r).clone()
                }
            };
        }
        /// Done with an operand that was only looked at.
        macro_rules! done {
            ($r:expr) => {
                if $r >= code.locals {
                    reg!($r) = Value::Unit;
                }
            };
        }
        macro_rules! span {
            () => {
                code.spans[pc - 1]
            };
        }
        macro_rules! fail {
            ($error:expr) => {{
                let error: Ctrl = $error;
                let at = pc as u32 - 1;
                match code.may_fail.iter().find(|(a, b)| (*a..*b).contains(&at)) {
                    Some((_, end)) => {
                        pc = *end as usize;
                        continue;
                    }
                    None => return Err(error),
                }
            }};
        }
        macro_rules! check {
            ($r:expr) => {
                match $r {
                    Ok(v) => v,
                    Err(e) => fail!(e),
                }
            };
        }
        /// Runs something that may call Flock code: it needs the stack.
        macro_rules! outside {
            ($e:expr) => {{
                self.vm.top = base + code.registers;
                std::mem::swap(st, &mut self.vm.stack);
                let r = $e;
                std::mem::swap(st, &mut self.vm.stack);
                r
            }};
        }
        /// Ints and floats right here; everything else in `ops::binary`.
        /// `$y` is a reference to the right side, `$b` gives its value.
        macro_rules! arith {
            ($d:expr, $a:expr, $y:expr, $b:expr, $op:expr, $int:ident, $float:tt) => {{
                let v = match (&reg!($a), $y) {
                    (Value::Int(x), Value::Int(y)) => match x.$int(*y) {
                        Some(z) => Value::Int(z),
                        None => fail!(rt("integer overflow", span!())),
                    },
                    (Value::Float(x), Value::Float(y)) => Value::Float(x $float y),
                    _ => slow!($a, $b, $op),
                };
                set(&mut reg!($d), v);
            }};
        }
        macro_rules! div {
            ($d:expr, $a:expr, $y:expr, $b:expr) => {{
                let v = match (&reg!($a), $y) {
                    (Value::Float(x), Value::Float(y)) => Value::Float(x / y),
                    _ => slow!($a, $b, BinOp::Div),
                };
                set(&mut reg!($d), v);
            }};
        }
        macro_rules! rem {
            ($d:expr, $a:expr, $y:expr, $b:expr) => {{
                let v = match (&reg!($a), $y) {
                    // Not -1 or 0: those can overflow or fail.
                    (Value::Int(x), Value::Int(y)) if *y > 0 => Value::Int(x % y),
                    _ => slow!($a, $b, BinOp::Rem),
                };
                set(&mut reg!($d), v);
            }};
        }
        /// Compares: gives a bool.
        macro_rules! compare {
            ($a:expr, $y:expr, $b:expr, $op:expr, $cmp:tt) => {
                match (&reg!($a), $y) {
                    (Value::Int(x), Value::Int(y)) => x $cmp y,
                    (Value::Float(x), Value::Float(y)) => x $cmp y,
                    _ => slow!($a, $b, $op).as_bool(),
                }
            };
        }
        macro_rules! set_compare {
            ($d:expr, $a:expr, $b:expr, $op:expr, $cmp:tt) => {{
                let v = compare!($a, &reg!($b), take!($b), $op, $cmp);
                set(&mut reg!($d), Value::Bool(v));
            }};
        }
        macro_rules! unless {
            ($a:expr, $b:expr, $ahead:expr, $op:expr, $cmp:tt) => {
                if !compare!($a, &reg!($b), take!($b), $op, $cmp) {
                    pc += $ahead as usize;
                }
            };
        }
        macro_rules! unless_k {
            ($a:expr, $k:expr, $ahead:expr, $op:expr, $cmp:tt) => {{
                let k = &code.consts[$k as usize];
                if !compare!($a, k, k.clone(), $op, $cmp) {
                    pc += $ahead as usize;
                }
            }};
        }
        macro_rules! slow {
            ($a:expr, $y:expr, $op:expr) => {{
                let x = take!($a);
                let y = $y;
                check!(binary($op, x, y).map_err(|m| rt(m, span!())))
            }};
        }
        /// Starts a call of `$code` with its registers from `$args`.
        macro_rules! call {
            ($code:expr, $args:expr, $d:expr) => {{
                if let Err(e) = self.enter(span!()) {
                    fail!(e);
                }
                self.vm.callers.push(Caller {
                    code,
                    pc,
                    base,
                    d: $d,
                });
                base += $args as usize;
                code = $code;
                pc = 0;
                reserve(st, base + code.registers);
            }};
        }

        /// Returns `$v` from the current call.
        macro_rules! ret {
            ($v:expr) => {{
                let v = $v;
                for r in &mut st[base..base + code.registers] {
                    set(r, Value::Unit);
                }
                if self.vm.callers.len() == outermost {
                    return Ok(v);
                }
                self.depth -= 1;
                let caller = self.vm.callers.pop().expect("not the outermost");
                code = caller.code;
                pc = caller.pc;
                base = caller.base;
                reg!(caller.d) = v;
            }};
        }

        loop {
            let op = code.ops[pc];
            pc += 1;
            match op {
                Op::Const(d, k) => reg!(d) = code.consts[k as usize].clone(),
                Op::Int(d, n) => set(&mut reg!(d), Value::Int(n as i64)),
                Op::Bool(d, b) => reg!(d) = Value::Bool(b),
                Op::Unit(d) | Op::Clear(d) => reg!(d) = Value::Unit,
                Op::Move(d, a) => {
                    let v = take!(a);
                    reg!(d) = v;
                }
                Op::Global(d, g) => {
                    let v = match &self.globals[g as usize] {
                        v @ (Value::Unsent | Value::Uninit | Value::NotUsed) => {
                            let name = &code.names[&(pc as u32 - 1)];
                            fail!(global_error(v, name, span!()))
                        }
                        v => v.clone(),
                    };
                    reg!(d) = v;
                }
                Op::Neg(d, a) => {
                    let v = check!(negate(&reg!(a), span!()));
                    reg!(d) = v;
                }
                Op::Not(d, a) => {
                    let v = Value::Bool(!reg!(a).as_bool());
                    reg!(d) = v;
                }
                Op::ToFloat(d, a) => {
                    let v = match take!(a) {
                        Value::Int(n) => Value::Float(n as f64),
                        other => other,
                    };
                    reg!(d) = v;
                }
                Op::ToF32(d, a) => {
                    let v = match take!(a) {
                        Value::Int(n) => Value::F32(n as f32),
                        Value::Float(x) => Value::F32(x as f32),
                        other => other,
                    };
                    reg!(d) = v;
                }
                Op::Add(d, a, b) => arith!(d, a, &reg!(b), take!(b), BinOp::Add, checked_add, +),
                Op::AddK(d, a, k) => {
                    let k = &code.consts[k as usize];
                    arith!(d, a, k, k.clone(), BinOp::Add, checked_add, +)
                }
                Op::Sub(d, a, b) => arith!(d, a, &reg!(b), take!(b), BinOp::Sub, checked_sub, -),
                Op::SubK(d, a, k) => {
                    let k = &code.consts[k as usize];
                    arith!(d, a, k, k.clone(), BinOp::Sub, checked_sub, -)
                }
                Op::Mul(d, a, b) => arith!(d, a, &reg!(b), take!(b), BinOp::Mul, checked_mul, *),
                Op::MulK(d, a, k) => {
                    let k = &code.consts[k as usize];
                    arith!(d, a, k, k.clone(), BinOp::Mul, checked_mul, *)
                }
                Op::Div(d, a, b) => div!(d, a, &reg!(b), take!(b)),
                Op::DivK(d, a, k) => {
                    let k = &code.consts[k as usize];
                    div!(d, a, k, k.clone())
                }
                Op::Rem(d, a, b) => rem!(d, a, &reg!(b), take!(b)),
                Op::RemK(d, a, k) => {
                    let k = &code.consts[k as usize];
                    rem!(d, a, k, k.clone())
                }
                Op::Eq(d, a, b) => set_compare!(d, a, b, BinOp::Eq, ==),
                Op::Ne(d, a, b) => set_compare!(d, a, b, BinOp::NotEq, !=),
                Op::Lt(d, a, b) => set_compare!(d, a, b, BinOp::Lt, <),
                Op::Le(d, a, b) => set_compare!(d, a, b, BinOp::Le, <=),
                Op::Gt(d, a, b) => set_compare!(d, a, b, BinOp::Gt, >),
                Op::Ge(d, a, b) => set_compare!(d, a, b, BinOp::Ge, >=),
                Op::UnlessEq(a, b, n) => unless!(a, b, n, BinOp::Eq, ==),
                Op::UnlessNe(a, b, n) => unless!(a, b, n, BinOp::NotEq, !=),
                Op::UnlessLt(a, b, n) => unless!(a, b, n, BinOp::Lt, <),
                Op::UnlessLe(a, b, n) => unless!(a, b, n, BinOp::Le, <=),
                Op::UnlessGt(a, b, n) => unless!(a, b, n, BinOp::Gt, >),
                Op::UnlessGe(a, b, n) => unless!(a, b, n, BinOp::Ge, >=),
                Op::UnlessEqK(a, k, n) => unless_k!(a, k, n, BinOp::Eq, ==),
                Op::UnlessNeK(a, k, n) => unless_k!(a, k, n, BinOp::NotEq, !=),
                Op::UnlessLtK(a, k, n) => unless_k!(a, k, n, BinOp::Lt, <),
                Op::UnlessLeK(a, k, n) => unless_k!(a, k, n, BinOp::Le, <=),
                Op::UnlessGtK(a, k, n) => unless_k!(a, k, n, BinOp::Gt, >),
                Op::UnlessGeK(a, k, n) => unless_k!(a, k, n, BinOp::Ge, >=),
                Op::Range(d, a, b) => {
                    let v = match (&reg!(a), &reg!(b)) {
                        (Value::Int(a), Value::Int(b)) => Value::Range(*a, *b),
                        _ => fail!(rt("a range needs two ints", span!())),
                    };
                    reg!(d) = v;
                }
                Op::Index(d, a, i) => {
                    let v = match (&reg!(a), &reg!(i)) {
                        (Value::Array(xs), Value::Int(n)) if (*n as u64) < xs.len() as u64 => {
                            xs.get(*n as usize)
                        }
                        (t, i) => check!(index_value(t, i).map_err(|m| rt(m, span!()))),
                    };
                    done!(a);
                    done!(i);
                    set(&mut reg!(d), v);
                }
                Op::Len(d, a) => {
                    let v = check!(length(&reg!(a), span!()));
                    done!(a);
                    reg!(d) = v;
                }
                Op::Array(d, first, n) => {
                    let mut out = Builder::new(n as usize);
                    for r in &mut st[base + first as usize..][..n as usize] {
                        out.push(std::mem::replace(r, Value::Unit));
                    }
                    reg!(d) = Value::Array(out.finish());
                }
                Op::Tuple(d, first, n) => {
                    let items = drain(st, base + first as usize, n as usize);
                    reg!(d) = Value::Tuple(Arc::new(items));
                }
                Op::Interp(d, first, n) => {
                    let mut out = String::new();
                    for r in &mut st[base + first as usize..][..n as usize] {
                        out.push_str(&r.to_string());
                        *r = Value::Unit;
                    }
                    reg!(d) = Value::str(&out);
                }
                Op::Map(d, first, n) => {
                    let mut entries = drain(st, base + first as usize, 2 * n as usize).into_iter();
                    let mut m = imbl::OrdMap::new();
                    while let (Some(k), Some(v)) = (entries.next(), entries.next()) {
                        m.insert(Key(k), v);
                    }
                    reg!(d) = Value::Map(m);
                }
                Op::Entries(a, first, n) => {
                    let mut more = drain(st, base + first as usize, 2 * n as usize).into_iter();
                    let Value::Map(m) = &mut reg!(a) else {
                        unreachable!("made by `Map`")
                    };
                    while let (Some(k), Some(v)) = (more.next(), more.next()) {
                        m.insert(Key(k), v);
                    }
                }
                Op::Struct(d, first, k) => {
                    let layout = &code.structs[k as usize];
                    let fields = drain(st, base + first as usize, layout.fields.len());
                    reg!(d) = Value::Struct(Arc::new(StructValue {
                        layout: layout.clone(),
                        fields,
                    }));
                }
                Op::Variant(d, first, k) => {
                    let (layout, n) = &code.variants[k as usize];
                    let fields = drain(st, base + first as usize, *n);
                    reg!(d) = Value::Enum(Arc::new(EnumValue {
                        layout: layout.clone(),
                        fields,
                    }));
                }
                Op::Field(d, a, k) => {
                    let v = match &reg!(a) {
                        Value::Struct(s) => s.fields[k as usize].clone(),
                        Value::Tuple(items) => items[k as usize].clone(),
                        other => fail!(rt(
                            format!("a {} has no fields", other.type_name()),
                            span!()
                        )),
                    };
                    done!(a);
                    reg!(d) = v;
                }
                Op::Match(a, k) => {
                    // Out of its register meanwhile: binding a name
                    // changes the others.
                    let v = std::mem::replace(&mut reg!(a), Value::Unit);
                    if bind_pattern(&code.patterns[k as usize], &v, &mut st[base..]) {
                        pc += 1;
                    }
                    reg!(a) = v;
                }
                Op::NoMatch => fail!(rt("no arm of this `match` fits the value", span!())),
                Op::Unpack(a, k) => {
                    let v = take!(a);
                    let pattern = &code.let_patterns[k as usize];
                    unpack(pattern, v, &mut st[base..], &mut self.globals);
                }
                Op::Try(d, a) => match take!(a) {
                    // `Some(x)` / `Ok(x)` are variant 0 of their enums.
                    Value::Enum(e) if e.layout.index == 0 => reg!(d) = e.fields[0].clone(),
                    other => ret!(other),
                },
                Op::TypeName(d, id) => {
                    let name = self.type_names[id as usize].clone();
                    reg!(d) = Value::Str(FStr::new(name));
                }
                Op::Pod(d, f, k) => {
                    let pod = &code.pods[k as usize];
                    let callee = take!(f);
                    let args = drain(st, base + f as usize + 1, pod.waits.len());
                    let waits = pod.waits.clone();
                    let v = check!(outside!(self.spawn(pod.kind, callee, args, waits, span!())));
                    reg!(d) = v;
                }
                Op::Await(d, a) => {
                    let cell = check!(future(take!(a), span!()));
                    let v = check!(outside!(self.await_future(&cell, span!())));
                    reg!(d) = v;
                }
                Op::AwaitElse(d, a) => {
                    let cell = check!(future(take!(a), span!()));
                    match outside!(self.await_future(&cell, span!())) {
                        Ok(v) => reg!(d) = v,
                        Err(e) => {
                            check!(self.using_fallback(&cell, e));
                            pc += 1;
                        }
                    }
                }
                Op::SetGlobal(g, v) => self.set_global(g.into(), take!(v)),
                Op::Stop(a) => return Ok(std::mem::replace(&mut reg!(a), Value::Unit)),
                Op::Extend(a, first, n) => {
                    let more = drain(st, base + first as usize, n as usize);
                    let Value::Array(xs) = &mut reg!(a) else {
                        unreachable!("made by `Array`")
                    };
                    more.into_iter().for_each(|v| xs.push(v));
                }
                Op::Lambda(d, k) => {
                    let def = &code.lambdas[k as usize];
                    let captured = def
                        .captures
                        .iter()
                        .map(|(from, to)| (*to, reg!(*from).clone()))
                        .collect();
                    reg!(d) = Value::Func(Arc::new(Closure {
                        def: def.clone(),
                        captured,
                    }));
                }
                Op::Jump(to) => pc = to as usize,
                Op::JumpIfNot(a, to) => {
                    if !reg!(a).as_bool() {
                        pc = to as usize;
                    }
                }
                Op::JumpIf(a, to) => {
                    if reg!(a).as_bool() {
                        pc = to as usize;
                    }
                }
                Op::Iter(t) => {
                    let v = take!(t);
                    reg!(t + 1) = match &v {
                        Value::Range(..) | Value::Array(_) | Value::Str(_) => Value::Int(0),
                        Value::Map(_) | Value::Set(_) => Value::Unit, // no key yet
                        Value::Mailbox(_) => Value::Unit,
                        other => fail!(rt(
                            format!("cannot loop over a {}", other.type_name()),
                            span!()
                        )),
                    };
                    reg!(t) = v;
                }
                Op::Next(t, var, back) => {
                    let (over, at) = st[base + t as usize..].split_at_mut(1);
                    let v = match next(&mut over[0], &mut at[0]) {
                        Some(v) => v,
                        None => {
                            // A mailbox's messages may have to be waited for.
                            let Value::Mailbox(m) = &over[0] else {
                                continue;
                            };
                            match check!(self.receive(m, span!())) {
                                Some(message) => message,
                                None => continue,
                            }
                        }
                    };
                    set(&mut reg!(var), v);
                    pc -= back as usize;
                }
                Op::CallGlobal(g, n, args, d) => {
                    let f = match &self.globals[g as usize] {
                        Value::Func(f) => f,
                        // In the REPL, a lambda kept from an entry that
                        // failed: another entry has its slot now.
                        other => {
                            let other = other.clone();
                            let args = drain(st, base + args as usize, n as usize);
                            let v = check!(outside!(self.call_value(other, args, span!())));
                            reg!(d) = v;
                            continue;
                        }
                    };
                    match code_of(&f.def, &self.globals, &self.variants) {
                        Some(callee) => call!(callee, args, d),
                        None => {
                            let f = f.clone();
                            let args = drain(st, base + args as usize, n as usize);
                            let v = check!(outside!(self.call_with_frame(&f, args, span!())));
                            reg!(d) = v;
                        }
                    }
                }
                Op::CallValue(f, n, d) => {
                    let callee = take!(f);
                    let args = f + 1;
                    if let Value::Func(c) = &callee {
                        if let Some(target) = code_of(&c.def, &self.globals, &self.variants) {
                            call!(target, args, d);
                            for (slot, v) in &c.captured {
                                reg!(*slot) = v.clone();
                            }
                            continue;
                        }
                    }
                    let args = drain(st, base + args as usize, n as usize);
                    let v = check!(outside!(self.call_value(callee, args, span!())));
                    reg!(d) = v;
                }
                Op::CallBuiltin(b, n, args, d) => {
                    let args = drain(st, base + args as usize, n as usize);
                    let v = check!(outside!(self.call_builtin(b, args, span!())));
                    reg!(d) = v;
                }
                Op::Return(a) => {
                    let v = std::mem::replace(&mut reg!(a), Value::Unit);
                    ret!(v);
                }
                Op::SetIndex(xs, i, v) => {
                    let v = take!(v);
                    let i = take!(i);
                    match (&mut reg!(xs), &i) {
                        (Value::Array(xs), Value::Int(n)) if (*n as u64) < xs.len() as u64 => {
                            xs.set(*n as usize, v)
                        }
                        (xs, _) => {
                            let steps = [Step::Index(i, span!())];
                            check!(place_in(xs, &steps, true, span!())).set(v)
                        }
                    }
                }
                Op::Store(p, v, indexes) => {
                    let path = &code.paths[p as usize];
                    let steps = steps(path, st, base + indexes as usize);
                    let v = take!(v);
                    check!(place_in(&mut reg!(path.slot), &steps, true, path.span)).set(v);
                }
                Op::Push(xs, v) => {
                    let v = take!(v);
                    match &mut reg!(xs) {
                        Value::Array(xs) => xs.push(v),
                        xs => {
                            let mut all = check!(items(xs, span!()));
                            all.push(v);
                            *xs = Value::Array(all);
                        }
                    }
                }
                Op::Join(xs, first, n) => {
                    for r in first..first + n {
                        let more = take!(r);
                        let more = check!(items(&more, span!()));
                        match &mut reg!(xs) {
                            Value::Array(xs) => xs.extend(&more),
                            xs => {
                                let mut all = check!(items(xs, span!()));
                                all.extend(&more);
                                *xs = Value::Array(all);
                            }
                        }
                    }
                }
                Op::PushAt(p, before) => {
                    let path = &code.paths[p as usize];
                    let at = base + before as usize;
                    let steps = steps(path, st, at + 2);
                    let mut values = drain(st, at, 2).into_iter();
                    let (Some(xs), Some(v)) = (values.next(), values.next()) else {
                        unreachable!("two values")
                    };
                    let place = &mut reg!(path.slot);
                    check!(grow_at(
                        place,
                        &steps,
                        xs,
                        Added::Item(v),
                        span!(),
                        path.span
                    ));
                }
                Op::JoinAt(p, before, n) => {
                    let path = &code.paths[p as usize];
                    let at = base + before as usize;
                    let steps = steps(path, st, at + 1 + n as usize);
                    let added = drain(st, at + 1, n as usize);
                    let added = check!(Added::arrays(added, span!()));
                    let xs = take!(before);
                    let place = &mut reg!(path.slot);
                    check!(grow_at(place, &steps, xs, added, span!(), path.span));
                }
                Op::MoveOut(p, v, indexes) => {
                    let path = &code.paths[p as usize];
                    let steps = steps(path, st, base + indexes as usize);
                    let Some(id) = heap_id(&reg!(v)) else {
                        continue;
                    };
                    if let Ok(Place::Value(p)) =
                        place_in(&mut reg!(path.slot), &steps, false, path.span)
                    {
                        if heap_id(p) == Some(id) {
                            *p = Value::Unit;
                        }
                    }
                }
            }
        }
    }
}

/// Puts `v` in a register. What was there is mostly a number, with nothing
/// to free: checking that here is faster than the general way.
#[inline(always)]
fn set(r: &mut Value, v: Value) {
    if let Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Unit = r {
        std::mem::forget(std::mem::replace(r, v));
    } else {
        *r = v;
    }
}

/// The next element of what a `for` loop goes through, if there's one. `at`
/// is where the loop is (see `Op::Iter`).
#[inline]
fn next(over: &mut Value, at: &mut Value) -> Option<Value> {
    match (over, at) {
        (Value::Range(a, b), _) if *a < *b => {
            let i = *a;
            *a += 1;
            Some(Value::Int(i))
        }
        (Value::Array(xs), Value::Int(i)) if (*i as usize) < xs.len() => {
            let v = xs.get(*i as usize);
            *i += 1;
            Some(v)
        }
        (Value::Range(..) | Value::Array(_), _) => None,
        (over, at) => next_slowly(over, at),
    }
}

/// `next` for strings, maps and sets.
fn next_slowly(over: &Value, at: &mut Value) -> Option<Value> {
    let after = |k: &Value| (Bound::Excluded(Key(k.clone())), Bound::Unbounded);
    match over {
        Value::Str(s) => {
            let Value::Int(byte) = at else { return None };
            let c = s[*byte as usize..].chars().next()?;
            *byte += c.len_utf8() as i64;
            Some(Value::str(c.encode_utf8(&mut [0; 4])))
        }
        Value::Map(m) => {
            let (k, v) = match &*at {
                Value::Unit => m.iter().next()?,
                k => m.range(after(k)).next()?,
            };
            *at = k.0.clone();
            Some(Value::Tuple(Arc::new(vec![k.0.clone(), v.clone()])))
        }
        Value::Set(s) => {
            let k = match &*at {
                Value::Unit => s.iter().next()?,
                k => s.range(after(k)).next()?,
            };
            *at = k.0.clone();
            Some(k.0.clone())
        }
        _ => None,
    }
}

/// Makes the stack at least `n` registers long.
fn reserve(st: &mut Vec<Value>, n: usize) {
    if st.len() < n {
        st.resize(n.max(st.len() * 2).max(64), Value::Unit);
    }
}

/// Moves `n` values out of the stack.
fn drain(st: &mut [Value], first: usize, n: usize) -> Vec<Value> {
    st[first..first + n]
        .iter_mut()
        .map(|r| std::mem::replace(r, Value::Unit))
        .collect()
}

/// The steps of a path from its variable on, with the indexes that were
/// put in the registers from `indexes`.
fn steps(path: &Path, st: &mut [Value], indexes: usize) -> Vec<Step> {
    let mut next = indexes;
    let mut steps: Vec<Step> = path
        .steps
        .iter()
        .map(|s| match s {
            PathStep::Field(k) => Step::Field(*k as usize),
            PathStep::Index(span) => {
                let i = std::mem::replace(&mut st[next], Value::Unit);
                next += 1;
                Step::Index(i, *span)
            }
        })
        .collect();
    steps.reverse();
    steps
}
