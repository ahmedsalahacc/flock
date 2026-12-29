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
//! - A function too large for 16-bit registers and jumps runs on the
//!   tree-walker, which can call functions running here and be called by them.
//!
//! `FLOCK_ENGINE=tree` runs everything on the tree-walker instead.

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
    /// Arithmetic with a constant on the right: `(d, a, constant)`
    AddK(Reg, Reg, u16),
    SubK(Reg, Reg, u16),
    MulK(Reg, Reg, u16),
    DivK(Reg, Reg, u16),
    RemK(Reg, Reg, u16),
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
    /// `d` = a tuple, like `Array`.
    Tuple(Reg, Reg, u16),
    /// `d` = a string joined from registers, like `Array`.
    Interp(Reg, Reg, u16),
    /// `d` = a map of `n` entries, each a key and its value: `(d, first, n)`
    Map(Reg, Reg, u16),
    /// Adds the `n` entries from `first` to the map in `a`: `(a, first, n)`
    Entries(Reg, Reg, u16),
    /// `d` = a struct of kind `k`: `(d, first, k)`
    Struct(Reg, Reg, u16),
    /// `d` = an enum value of variant `k`: `(d, first, k)`
    Variant(Reg, Reg, u16),
    /// `d = a.k`
    Field(Reg, Reg, u16),
    /// Checks whether the value in the register fits pattern `k`, storing
    /// the names it binds. If it does, the next instruction (a jump to the
    /// next arm) is skipped.
    Match(Reg, u16),
    /// No arm fits: the checker makes sure this isn't reached.
    NoMatch,
    /// `let (a, b) = v`: `(v, pattern)`
    Unpack(Reg, u16),
    /// `d = a?`: the value inside, or returns `a` from this function.
    Try(Reg, Reg),
    /// `d` = type name `k`, for `type_of`.
    TypeName(Reg, u32),
    /// Starts pod call `k`. Its function and arguments are in the registers
    /// from `f`: `(d, f, k)`
    Pod(Reg, Reg, u16),
    /// `d = await a`
    Await(Reg, Reg),
    /// `d = await a else ...`: if the pod failed, the next instruction (a
    /// jump over the `else` part) is skipped.
    AwaitElse(Reg, Reg),
    /// Sets a top-level constant.
    SetGlobal(u16, Reg),
    /// The end of the top-level code: its value, leaving its variables.
    Stop(Reg),
    /// Adds the `n` registers from `first` to the array in `a`:
    /// `(a, first, n)`
    Extend(Reg, Reg, u16),
    /// `d` = lambda `k` with the values it captures now.
    Lambda(Reg, u16),
    Jump(u32),
    /// Jumps if the bool in the register is false.
    JumpIfNot(Reg, u32),
    JumpIf(Reg, u32),
    /// Compares two registers and jumps ahead by the last number unless it's
    /// true, so `if a < b` is one instruction.
    UnlessEq(Reg, Reg, u16),
    UnlessNe(Reg, Reg, u16),
    UnlessLt(Reg, Reg, u16),
    UnlessLe(Reg, Reg, u16),
    UnlessGt(Reg, Reg, u16),
    UnlessGe(Reg, Reg, u16),
    /// The same, with a constant: `(a, constant, ahead)`
    UnlessEqK(Reg, u16, u16),
    UnlessNeK(Reg, u16, u16),
    UnlessLtK(Reg, u16, u16),
    UnlessLeK(Reg, u16, u16),
    UnlessGtK(Reg, u16, u16),
    UnlessGeK(Reg, u16, u16),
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

/// A `pod[...]` call.
#[derive(Debug)]
struct PodCall {
    kind: PodKind,
    /// For each argument: is it a future whose value the pod waits for?
    waits: Vec<bool>,
}

/// A compiled function.
#[derive(Default)]
pub(crate) struct Code {
    ops: Vec<Op>,
    /// Where each instruction comes from, for errors.
    spans: Vec<Span>,
    consts: Vec<Value>,
    lambdas: Vec<Arc<FnDef>>,
    structs: Vec<Arc<StructLayout>>,
    /// Enum variants, and how many values each has here.
    variants: Vec<(Arc<VariantLayout>, usize)>,
    patterns: Vec<Pattern>,
    let_patterns: Vec<LetPattern>,
    pods: Vec<PodCall>,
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

/// Enum variants by (enum id, variant index).
type Variants = HashMap<(u32, u32), Arc<VariantLayout>>;

/// The VM's part of an interpreter.
#[derive(Default)]
pub(super) struct Vm {
    stack: Vec<Value>,
    /// Where the next call from outside the VM's loop starts.
    top: usize,
    callers: Vec<Caller>,
}

/// Checks `FLOCK_ENGINE`: a typo like `TREE` would run the other engine
/// without a word.
pub fn check_setting() -> Result<(), String> {
    match std::env::var("FLOCK_ENGINE").as_deref() {
        Ok("vm" | "tree" | "") | Err(_) => Ok(()),
        Ok(other) => Err(format!(
            "FLOCK_ENGINE is `{other}`: it can be `vm` (the default) or `tree`"
        )),
    }
}

/// The VM runs programs, unless `FLOCK_ENGINE=tree` asks for the reference
/// interpreter.
pub(super) fn enabled() -> bool {
    static VM: OnceLock<bool> = OnceLock::new();
    *VM.get_or_init(|| !std::env::var("FLOCK_ENGINE").is_ok_and(|v| v == "tree"))
}

/// The bytecode of a function, compiled now if this is its first call.
/// `None` if it has to run on the tree-walker.
#[inline]
pub(super) fn code_of(
    def: &FnDef,
    globals: &[Value],
    variants: &Variants,
) -> Option<&'static Code> {
    match def.code.0.get() {
        Some(code) => *code,
        None => *def.code.0.get_or_init(|| {
            compile::function(def, globals, variants)
                .ok()
                .map(|c| &*Box::leak(Box::new(c)))
        }),
    }
}

/// The bytecode of a program's top-level statements. `None` if there are
/// none, or they have to run on the tree-walker.
pub(super) fn top_level(
    program: &Program,
    slots: u32,
    globals: &[Value],
    variants: &Variants,
) -> Option<&'static Code> {
    if program.stmts.is_empty() {
        return None;
    }
    compile::top_level(program, slots, globals, variants)
        .ok()
        .map(|c| &*Box::leak(Box::new(c)))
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

    /// Every function in the test programs, the examples and the standard
    /// library runs on the VM: nothing falls back to the tree-walker.
    #[test]
    fn everything_compiles() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut paths = Vec::new();
        for dir in ["tests/programs", "tests/perf", "tests/gpu"] {
            for entry in std::fs::read_dir(root.join(dir)).unwrap() {
                paths.push(entry.unwrap().path());
            }
        }
        let mut sources: Vec<String> = paths
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "flk"))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        for entry in std::fs::read_dir(root.join("std")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            sources.push(format!("import std.{name}\n"));
        }
        let mut compiled = 0;
        for source in sources {
            // Some of the programs have errors on purpose.
            let Ok((mut program, _)) = crate::modules::load(&source) else {
                continue;
            };
            let mut checker = crate::check::Checker::new(false);
            if checker.check_program(&mut program).is_err() {
                continue;
            }
            let mut it = Interpreter::new(Runtime::new(Box::new(std::io::sink()), false));
            it.set_variants(&checker.variant_layouts());
            let programs = std::slice::from_ref(&program);
            let slots = checker.top_slots();
            it.prepare(programs, checker.global_count, slots, checker.type_names());
            let mut defs = Defs::default();
            defs.add_program(&program);
            for def in defs.fns.values().chain(defs.lambdas.values()) {
                if !def.intrinsic {
                    let code = compile::function(def, &it.globals, &it.variants);
                    assert!(code.is_ok(), "{:?} in:\n{source}", def.name);
                    compiled += 1;
                }
            }
            let top = top_level(&program, slots, &it.globals, &it.variants);
            assert!(top.is_some(), "the top level of:\n{source}");
        }
        assert!(compiled > 1000, "only {compiled} functions");
    }

    /// A function with too many constants for the VM still runs.
    #[test]
    fn a_huge_function_runs_on_the_tree_walker() {
        let items = vec!["1.5"; 70_000].join(", ");
        let (_, engines) = run(&format!(
            "fn huge() -> int {{ return len([{items}]) }}
             fn main() {{ assert_eq(huge(), 70_000) }}"
        ));
        assert_eq!(engine(&engines, "huge"), "tree");
    }

    /// Numbers that look random but are the same on every run.
    struct Random {
        state: u64,
        /// Inside a lambda, which can't assign to the variables.
        lambda: bool,
        /// Inside a loop.
        in_loop: bool,
    }

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.state = self
                .state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.state >> 33) as usize) % n
        }

        /// `usual`, or now and then any int, which often ends in an error.
        fn mostly(&mut self, usual: &str, depth: usize) -> String {
            match self.below(25) {
                0 => self.int(depth),
                _ => usual.to_string(),
            }
        }

        /// An index: mostly one that exists, whatever its value is.
        fn index(&mut self, depth: usize) -> String {
            let usual = format!("({} * 0)", self.int(depth));
            self.mostly(&usual, depth)
        }

        /// The body of a lambda.
        fn body(&mut self, depth: usize) -> String {
            let outer = std::mem::replace(&mut self.lambda, true);
            let e = self.int(depth);
            self.lambda = outer;
            e
        }

        fn pick(&mut self, options: &[&str]) -> String {
            options[self.below(options.len())].to_string()
        }

        /// An int expression. `x` and `y` are int variables, `xs` an
        /// `[int]`, `p` a struct, `m` a map and `o` an `Option[int]`.
        fn int(&mut self, depth: usize) -> String {
            if depth == 0 {
                return self.pick(&["x", "y", "0", "1", "3", "-2", "len(xs)", "p.a", "K"]);
            }
            let d = depth - 1;
            match self.below(17) {
                16 if self.in_loop && !self.lambda => format!(
                    "if {} {{ {} }} else {{ {} }}",
                    self.bool(d),
                    self.pick(&["continue", "break"]),
                    self.int(d)
                ),
                0 => format!("({} + {})", self.int(d), self.int(d)),
                1 => format!("({} - {})", self.int(d), self.int(d)),
                2 => format!("({} * {})", self.int(d), self.int(d)),
                3 => format!("({} % {})", self.int(d), self.mostly("7", d)),
                4 => format!("xs[{}]", self.index(d)),
                5 => format!(
                    "if {} {{ {} }} else {{ {} }}",
                    self.bool(d),
                    self.int(d),
                    self.int(d)
                ),
                6 if !self.lambda => format!("{{ {}\n {} }}", self.change(d), self.int(d)),
                7 => format!("helper({}, {})", self.int(d), self.ints(d)),
                8 => format!(
                    "match {} {{ 0 => {}, 1..9 => x, n if n > 20 => n, _ => {} }}",
                    self.int(d),
                    self.int(d),
                    self.int(d)
                ),
                9 => format!(
                    "match {} {{ Some(v) => v + {}, None => {} }}",
                    self.option(d),
                    self.int(d),
                    self.int(d)
                ),
                10 => format!(
                    "fold({}, {}, (a, b) => a + b * {})",
                    self.ints(d),
                    self.int(d),
                    self.body(d)
                ),
                11 => format!("(P {{ b: {}, a: {} }}).a", self.ints(d), self.int(d)),
                12 => format!("({}, {}).1", self.bool(d), self.int(d)),
                13 => format!(
                    "(await pod[thread] helper({}, xs) else {})",
                    self.int(d),
                    self.int(d)
                ),
                14 => format!("m[{}]", self.index(d)),
                _ => format!("p.b[{}]", self.index(d)),
            }
        }

        fn bool(&mut self, depth: usize) -> String {
            if depth == 0 {
                return self.pick(&["true", "false", "x > y", "x == 1"]);
            }
            let d = depth - 1;
            match self.below(5) {
                0 => format!("({} < {})", self.int(d), self.int(d)),
                1 => format!("({} == {})", self.ints(d), self.ints(d)),
                2 => format!("({} and {})", self.bool(d), self.bool(d)),
                3 => format!("({} or {})", self.bool(d), self.bool(d)),
                _ => format!("not {}", self.bool(d)),
            }
        }

        fn ints(&mut self, depth: usize) -> String {
            if depth == 0 {
                return self.pick(&["xs", "p.b", "[1, 2]"]);
            }
            let d = depth - 1;
            match self.below(5) {
                0 => format!("[{}, {}]", self.int(d), self.int(d)),
                1 => format!("map({}, (e) => e + {})", self.ints(d), self.body(d)),
                2 => format!("filter({}, (e) => e > {})", self.ints(d), self.body(d)),
                3 => format!("({} + {})", self.ints(d), self.ints(d)),
                _ => format!("push({}, {})", self.ints(d), self.int(d)),
            }
        }

        fn option(&mut self, depth: usize) -> String {
            match self.below(3) {
                0 => "o".into(),
                1 => format!("Some({})", self.int(depth.saturating_sub(1))),
                _ => format!("half({})", self.int(depth.saturating_sub(1))),
            }
        }

        /// A statement that changes a variable.
        fn change(&mut self, d: usize) -> String {
            match self.below(13) {
                0 => format!("x = {}", self.int(d)),
                1 => format!("y = {}", self.int(d)),
                2 => format!("xs = push(xs, {})", self.int(d)),
                3 => format!("xs = xs + {} + {}", self.ints(d), self.ints(d)),
                4 => format!("xs[{}] = {}", self.index(d), self.int(d)),
                5 => format!("p.b = push(p.b, {})", self.int(d)),
                6 => format!("p.b[{}] = {}", self.index(d), self.int(d)),
                7 => format!("p.a = {}", self.int(d)),
                8 => format!("m[{}] = {}", self.int(d), self.int(d)),
                9 => format!("o = {}", self.option(d)),
                10 => format!("xs = {}", self.ints(d)),
                11 => format!("g[0] = g[0] + {}", self.ints(d)),
                _ => format!("p = P {{ a: {}, b: {} }}", self.int(d), self.ints(d)),
            }
        }

        /// The body of a loop. It keeps the arrays small: `xs = xs + xs`
        /// in nested loops would fill the memory.
        fn loop_body(&mut self, depth: usize) -> String {
            let outer = std::mem::replace(&mut self.in_loop, true);
            let body = self.statement(depth);
            self.in_loop = outer;
            format!(
                "if len(xs) + len(p.b) + len(g[0]) > 500 {{ xs = [1]\n p.b = [2]\n g[0] = [3] }}\n {body}"
            )
        }

        fn statement(&mut self, depth: usize) -> String {
            if depth == 0 {
                return self.change(2);
            }
            let d = depth - 1;
            match self.below(9) {
                0 => format!(
                    "if {} {{ {} }} else {{ {} }}",
                    self.bool(2),
                    self.statement(d),
                    self.statement(d)
                ),
                1 => format!(
                    "for i in 0..3 {{ if i == {} {{ {} }}\n x = x + i\n {} }}",
                    self.int(1),
                    self.pick(&["continue", "break"]),
                    self.loop_body(d)
                ),
                2 => format!(
                    "for e in {} {{ y = y + e\n {} }}",
                    self.ints(1),
                    self.loop_body(d)
                ),
                3 => format!(
                    "show(\"{{{}}} {{{}}}\")",
                    self.pick(&["x", "len(xs)", "p", "o", "m"]),
                    self.pick(&["y", "xs", "g"])
                ),
                4 => format!("let old = p\n {}\n show(old == p)", self.statement(d)),
                5 => format!(
                    "let (s, t) = ({}, {})\n show(s, t)",
                    self.int(2),
                    self.ints(1)
                ),
                _ => self.change(3),
            }
        }

        fn program(&mut self) -> String {
            let body: Vec<String> = (0..6).map(|_| self.statement(2)).collect();
            let body = body.join("\n  ");
            let top: Vec<String> = (0..2).map(|_| self.statement(1)).collect();
            let top = top.join("\n");
            let vars = "var x = 1\n var y = 2\n var xs = [3, 1, 2]\n var g = [[1], xs]\n var m = {0: 5, 1: 6, 2: 7}\n var o = Some(4)";
            format!(
                "struct P {{ a: int, b: [int] }}
let K = 2
fn half(n: int) -> Option[int] {{ if n % 2 == 0 {{ return Some(n - 1) }}
  return None }}
fn helper(n: int, xs: [int]) -> int {{ if n > 5 or len(xs) == 0 {{ return n }}
  return xs[0] + helper(n + 1, xs) }}
fn work() -> Option[int] {{
  {vars}
  var p = P {{ a: 1, b: xs }}
  {body}
  show(x, y, xs, g, m, o, p)
  return Some(half(x)? + 1)
}}
{vars}
var p = P {{ a: 1, b: xs }}
show(work())
{top}
show(x, y, xs, g, m, o, p)
"
            )
        }
    }

    /// Where `show` writes, kept for comparing.
    #[derive(Clone, Default)]
    struct Shown(Arc<Mutex<Vec<u8>>>);

    impl Write for Shown {
        fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(text)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Random programs print the same and stop with the same error at the
    /// same place on both engines.
    #[test]
    fn random_programs_run_the_same_on_both_engines() {
        // The tree-walker needs a large native stack for nested calls.
        std::thread::Builder::new()
            .stack_size(crate::STACK_SIZE)
            .spawn(compare_random_programs)
            .unwrap()
            .join()
            .unwrap();
    }

    fn compare_random_programs() {
        // More of them: `FLOCK_RANDOM_PROGRAMS=100000 cargo test --release random`.
        let n = std::env::var("FLOCK_RANDOM_PROGRAMS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(400);
        let (mut ran, mut failed) = (0, 0);
        for seed in 0..n {
            let source = Random {
                state: seed,
                lambda: false,
                in_loop: false,
            }
            .program();
            let on = |vm: bool| {
                let shown = Shown::default();
                let mut s = Session::new(Box::new(shown.clone()), false, false);
                s.interp.vm_on = vm;
                let end = s.run(&source).err();
                let text = String::from_utf8(shown.0.lock().unwrap().clone()).unwrap();
                (text, end)
            };
            let (tree, vm) = (on(false), on(true));
            let text = |r: &(String, Option<FlockError>)| {
                format!(
                    "{}{}",
                    r.0,
                    r.1.as_ref()
                        .map(|e| e.render("p.flk", &source))
                        .unwrap_or_default()
                )
            };
            assert_eq!(text(&tree), text(&vm), "seed {seed}:\n{source}");
            match &tree.1 {
                Some(e) if e.render("", &source).contains("runtime") => failed += 1,
                Some(e) => panic!("seed {seed}: {}\n{source}", e.render("p.flk", &source)),
                None => ran += 1,
            }
        }
        eprintln!("{ran} programs ran to the end, {failed} stopped with an error");
        assert!(
            ran > n / 20 && failed > n / 20,
            "{ran} ran, {failed} failed"
        );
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
                Some(code_of(&c.def, &[], &Variants::new())?.registers)
            }
            _ => None,
        });
        assert!(registers.unwrap() < 50, "{registers:?}");
    }

    /// The instructions of a function in `source`, as text.
    fn instructions(source: &str, name: &str) -> String {
        let (s, _) = run(source);
        let code = s.interp.globals.iter().find_map(|v| match v {
            Value::Func(c) if c.def.name.as_deref() == Some(name) => {
                code_of(&c.def, &[], &Variants::new())
            }
            _ => None,
        });
        format!("{:?}", code.expect("called").ops)
    }

    /// `if n < 2` and `n - 1` are one instruction each.
    #[test]
    fn comparing_and_jumping_is_one_instruction() {
        let ops = instructions(
            "fn f(n: int, m: int) -> int {
               var i = 0
               while i < n and m != 3 { i = i + 1 }
               if n >= m { return n - 1 }
               return i * 2 % 7 }
             fn main() { let _ = f(3, 4) }",
            "f",
        );
        for op in [
            "UnlessLt(",
            "UnlessNeK(",
            "UnlessGe(",
            "AddK(",
            "SubK(",
            "MulK(",
            "RemK(",
        ] {
            assert!(ops.contains(op), "no {op} in {ops}");
        }
        for op in ["JumpIfNot(", "Lt(", "Ge(", "Ne(", "Int(1"] {
            assert!(
                !ops.replace("Unless", "#").contains(&format!(" {op}")),
                "{op} in {ops}"
            );
        }
    }

    /// A body too long for the 16-bit jump of `UnlessLt` still runs here.
    #[test]
    fn a_long_if_body_runs_on_the_vm() {
        let lines = "x = x + 1\n".repeat(70_000);
        let (_, engines) = run(&format!(
            "fn long(n: int) -> int {{ var x = 0
               if n < 5 {{ {lines} }}
               return x }}
             fn main() {{ assert_eq(long(1), 70_000)
               assert_eq(long(9), 0) }}"
        ));
        assert_eq!(engine(&engines, "long"), "bytecode");
    }
}
