//! The bytecode engine. A function is compiled to register bytecode the
//! first time it's called (`compile.rs`) and run by one loop (`run.rs`).
//!
//! - **Registers** are the function's local slots, as numbered by the
//!   checker, followed by temporaries. All calls on one thread share one
//!   stack of values; a call's registers start at its base.
//! - **Temporaries are moved out, never copied:** an instruction that reads
//!   one leaves nothing behind in it. A leftover reference to an array would
//!   make the next `xs = push(xs, v)` copy the whole array.
//! - A call from bytecode to bytecode doesn't use the native stack.
//! - A function with something the compiler doesn't know yet runs on the
//!   tree-walker, which can call functions running here and be called by them.
//!
//! `FLOCK_ENGINE=vm` turns it on.

use super::*;

mod compile;
mod run;

/// A register: an offset from the base of the current call.
pub(super) type Reg = u16;

/// One instruction (8 bytes). `d` is the register the result goes to.
#[derive(Clone, Copy, Debug)]
pub(super) enum Op {
    /// `d` = constant `k`
    Const(Reg, u16),
    Int(Reg, i32),
    Bool(Reg, bool),
    Unit(Reg),
    /// Copies local `a` to `d`.
    Move(Reg, Reg),
    /// Empties a temporary whose value isn't used.
    Clear(Reg),
    /// Reads a top-level constant.
    Global(Reg, u16),
    Neg(Reg, Reg),
    Not(Reg, Reg),
    ToFloat(Reg, Reg),
    ToF32(Reg, Reg),
    Add(Reg, Reg, Reg),
    Sub(Reg, Reg, Reg),
    Mul(Reg, Reg, Reg),
    Div(Reg, Reg, Reg),
    Rem(Reg, Reg, Reg),
    Eq(Reg, Reg, Reg),
    Ne(Reg, Reg, Reg),
    Lt(Reg, Reg, Reg),
    Le(Reg, Reg, Reg),
    Gt(Reg, Reg, Reg),
    Ge(Reg, Reg, Reg),
    Range(Reg, Reg, Reg),
    /// `d = a[b]`
    Index(Reg, Reg, Reg),
    /// `d = len(a)`
    Len(Reg, Reg),
    /// `d` = an array of the `n` registers from `first`: `(d, first, n)`
    Array(Reg, Reg, u16),
    /// Adds the `n` registers from `first` to the array in `a`:
    /// `(a, first, n)`
    Extend(Reg, Reg, u16),
    /// `d` = lambda `k` with the values it captures now.
    Lambda(Reg, u16),
    Jump(u32),
    /// Jumps if the bool in the register is false.
    JumpIfNot(Reg, u32),
    JumpIf(Reg, u32),
    /// Gets register `t` ready for `Next`: a `for` loop goes through its
    /// value. `t + 1` is where it is: the next element's index, the next
    /// character's byte, or the last key.
    Iter(Reg),
    /// The next element of `t` goes to `var` and the loop's body, `back`
    /// instructions before the next one, runs again: `(t, var, back)`.
    /// After the last element it does nothing.
    Next(Reg, Reg, u16),
    /// Calls the function in a global slot with the `n` arguments in the
    /// registers from `args`: `(global, n, args, d)`
    CallGlobal(u16, u8, Reg, Reg),
    /// Calls the function in register `f` with the `n` arguments after it:
    /// `(f, n, d)`
    CallValue(Reg, u16, Reg),
    /// `(function, n, args, d)`
    CallBuiltin(Builtin, u8, Reg, Reg),
    Return(Reg),
    /// `place = value`: `(path, value, indexes)`. The path's indexes are in
    /// the registers from `indexes`.
    Store(u16, Reg, Reg),
    /// `xs[i] = v` for a local `xs`: `(xs, i, v)`
    SetIndex(Reg, Reg, Reg),
    /// `xs = push(xs, v)` for a local `xs`, in place.
    Push(Reg, Reg),
    /// `xs = xs + a + b`: adds the `n` arrays from `first`: `(xs, first, n)`
    Join(Reg, Reg, u16),
    /// `place = push(place, v)`. Registers from `before`: the array read
    /// from the place, `v`, the indexes. `(path, before)`
    PushAt(u16, Reg),
    /// `place = place + a + b`. Registers from `before`: the array read
    /// from the place, the `n` arrays, the indexes. `(path, before, n)`
    JoinAt(u16, Reg, u16),
    /// `var s = place`, written back later: see `Interpreter::move_out`.
    /// `(path, s, indexes)`
    MoveOut(u16, Reg, Reg),
}

/// Where an assignment goes: a local, then the steps from it, in the order
/// their indexes are evaluated (the last step first).
#[derive(Debug)]
pub(super) struct Path {
    pub slot: Reg,
    pub steps: Vec<PathStep>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum PathStep {
    Index(Span),
    Field(u32),
}

/// A compiled function.
#[derive(Default)]
pub(crate) struct Code {
    ops: Vec<Op>,
    /// Where each instruction comes from, for errors.
    spans: Vec<Span>,
    consts: Vec<Value>,
    lambdas: Vec<Arc<FnDef>>,
    paths: Vec<Path>,
    /// The names of the globals read, by instruction, for errors.
    names: HashMap<u32, String>,
    /// Instructions `start..end` that give up and go on at `end` instead of
    /// failing (see `Compiler::move_out`).
    may_fail: Vec<(u32, u32)>,
    /// Registers before this one are locals, the others temporaries.
    locals: Reg,
    registers: usize,
}

/// A function's bytecode, kept with its definition: compiled once, then
/// used by every pod. `None` inside: it runs on the tree-walker.
///
/// Compiled code is never freed. There's at most one per function in the
/// source, and this way a call doesn't count references to it.
#[derive(Default)]
pub struct CodeSlot(OnceLock<Option<&'static Code>>);

/// A copy of a definition is made to check it again: that may change it, so
/// the copy starts without code.
impl Clone for CodeSlot {
    fn clone(&self) -> Self {
        CodeSlot::default()
    }
}

impl std::fmt::Debug for CodeSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0.get() {
            None => "not compiled",
            Some(None) => "tree",
            Some(Some(_)) => "bytecode",
        })
    }
}

/// A call that's waiting for the one above it to return.
pub(super) struct Caller {
    code: &'static Code,
    pc: usize,
    base: usize,
    /// The register that gets the result.
    d: Reg,
}

/// The VM's part of an interpreter.
#[derive(Default)]
pub(super) struct Vm {
    stack: Vec<Value>,
    /// Where the next call from outside the VM's loop starts.
    top: usize,
    callers: Vec<Caller>,
}

/// Does `FLOCK_ENGINE` ask for the VM?
pub(super) fn enabled() -> bool {
    static VM: OnceLock<bool> = OnceLock::new();
    *VM.get_or_init(|| std::env::var("FLOCK_ENGINE").is_ok_and(|v| v == "vm"))
}

/// The bytecode of a function, compiled now if this is its first call.
/// `None` if it has to run on the tree-walker.
#[inline]
pub(super) fn code_of(def: &FnDef, globals: &[Value]) -> Option<&'static Code> {
    match def.code.0.get() {
        Some(code) => *code,
        None => *def.code.0.get_or_init(|| {
            compile::function(def, globals)
                .ok()
                .map(|c| &*Box::leak(Box::new(c)))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;

    /// A program that ran on the VM, and which engine each function used.
    fn run(source: &str) -> (Session, Vec<(String, String)>) {
        let mut s = Session::new(Box::new(std::io::sink()), false, false);
        s.interp.vm_on = true;
        s.run(source).map_err(|e| e.message).unwrap();
        let engines = s
            .interp
            .globals
            .iter()
            .filter_map(|v| match v {
                Value::Func(c) if !c.def.intrinsic => {
                    Some((c.def.name.clone()?, format!("{:?}", c.def.code)))
                }
                _ => None,
            })
            .collect();
        (s, engines)
    }

    fn engine<'a>(engines: &'a [(String, String)], name: &str) -> &'a str {
        &engines.iter().find(|(n, _)| n == name).expect("called").1
    }

    #[test]
    fn functions_are_compiled_when_first_called() {
        let (_, engines) = run("
            fn never() { }
            fn loops(n: int) -> int {
              var xs = [0]
              for i in 0..n { xs = push(xs, i) }
              xs[1] = 5
              while xs[1] > 0 and true { xs[1] = xs[1] - 1 }
              let k = len(xs)
              return fold(map(xs, (x) => x * k), 0, (a, b) => a + b)
            }
            fn main() { let _ = loops(4) }");
        assert_eq!(engine(&engines, "never"), "not compiled");
        assert_eq!(engine(&engines, "loops"), "bytecode");
        assert_eq!(engine(&engines, "main"), "bytecode");
    }

    /// The most nested calls allowed fit in a small native stack: calls
    /// from bytecode to bytecode don't use it.
    #[test]
    fn nested_calls_do_not_use_the_native_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                run("fn down(n: int) -> int { if n == 0 { return 0 }
                     return 1 + down(n - 1) }
                     fn main() { assert_eq(down(9_990), 9_990) }");
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Nothing is left on the stack: not after a call, nor after an error.
    #[test]
    fn the_stack_is_left_empty() {
        let (mut s, _) = run("
            fn inner(xs: [str], i: int) -> str { let ys = push(xs, \"y\")
              return ys[i] }
            fn outer(i: int) -> str { let xs = [\"a\", \"b\"]
              return inner(xs + xs, i) }
            fn main() { let _ = outer(1) }");
        let empty = |s: &Session| s.interp.vm.stack.iter().all(|v| matches!(v, Value::Unit));
        assert!(empty(&s) && s.interp.vm.top == 0 && s.interp.depth == 1);
        let err = s.run("fn main() { let _ = outer(9) }").unwrap_err();
        assert!(err.message.contains("out of bounds"), "{}", err.message);
        assert!(empty(&s) && s.interp.vm.top == 0 && s.interp.depth == 1);
        assert!(s.interp.vm.callers.is_empty());
    }

    /// A call clears all of its registers, so a long array literal must not
    /// need one for each element.
    #[test]
    fn a_long_array_literal_needs_few_registers() {
        let items: Vec<String> = (0..1000).map(|i| i.to_string()).collect();
        let (s, engines) = run(&format!(
            "fn long() -> [int] {{ return [{}] }}
             fn main() {{ let xs = long()
               assert_eq(len(xs), 1000)
               for i in 0..1000 {{ assert_eq(xs[i], i) }} }}",
            items.join(", ")
        ));
        assert_eq!(engine(&engines, "long"), "bytecode");
        let registers = s.interp.globals.iter().find_map(|v| match v {
            Value::Func(c) if c.def.name.as_deref() == Some("long") => {
                Some(code_of(&c.def, &[])?.registers)
            }
            _ => None,
        });
        assert!(registers.unwrap() < 50, "{registers:?}");
    }
}
