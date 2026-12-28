//! Which top-level names a call can use, so `pod[isolated]` sends only those.
//!
//! A function uses the globals its body names (lambdas written inside it
//! included), and what those hold: another function, or a value with
//! functions in it. While a message is written (`wire.rs`), [`Reached`] is
//! told of every function in the values that go into it, and gives back the
//! global slots those functions name, until there are no new ones.

use std::collections::HashSet;

use crate::ast::FnDef;

#[derive(Default, Clone)]
pub struct Reached {
    /// Functions already looked at: (named?, global slot or lambda number),
    /// which is also how they are sent.
    fns: HashSet<(bool, u32)>,
    slots: HashSet<u32>,
    /// Slots found that `next_slot` hasn't given out yet.
    todo: Vec<u32>,
}

impl Reached {
    /// The pod gets this function, so it can use every global it names.
    pub fn add_fn(&mut self, def: &FnDef) {
        let id = match def.name {
            Some(_) => (true, def.global),
            None => (false, def.lambda_id),
        };
        if self.fns.insert(id) {
            self.add_slots(def.globals_used());
        }
    }

    pub fn add_slots(&mut self, slots: &[u32]) {
        for slot in slots {
            if self.slots.insert(*slot) {
                self.todo.push(*slot);
            }
        }
    }

    /// A slot that can be used and wasn't given out before. What it holds
    /// may lead to more: call `add_fn` for each function in it.
    pub fn next_slot(&mut self) -> Option<u32> {
        self.todo.pop()
    }

    /// Every slot found so far.
    pub fn into_slots(self) -> Vec<u32> {
        self.slots.into_iter().collect()
    }

    #[cfg(test)]
    pub fn of_slots(slots: std::ops::Range<u32>) -> Reached {
        Reached {
            slots: slots.clone().collect(),
            todo: slots.rev().collect(),
            ..Reached::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;
    use crate::ast::{LetPattern, Res, StmtKind};
    use crate::value::{Closure, Value};
    use crate::wire::{decode_globals, Call, Kept};

    /// The names of the program's functions and constants, by slot, and
    /// what each function's body names.
    fn uses(source: &str) -> (BTreeMap<u32, String>, BTreeMap<String, Arc<FnDef>>) {
        let (mut program, _) = crate::modules::load(source).unwrap();
        crate::check::Checker::new(false)
            .check_program(&mut program)
            .unwrap();
        let mut names = BTreeMap::new();
        let mut fns = BTreeMap::new();
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Fn(def) => {
                    let name = def.name.clone().unwrap();
                    names.insert(def.global, name.clone());
                    fns.insert(name, def.clone());
                }
                StmtKind::Let {
                    name,
                    target: Res::Global(slot),
                    ..
                } => {
                    names.insert(*slot, name.clone());
                }
                StmtKind::LetTuple {
                    pattern: LetPattern::Tuple(parts, _),
                    ..
                } => {
                    for p in parts {
                        if let LetPattern::Name {
                            name,
                            target: Res::Global(slot),
                            ..
                        } = p
                        {
                            names.insert(*slot, name.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        (names, fns)
    }

    // One constant for each place an expression can be in a function. All
    // but `UNUSED` must be found.
    #[test]
    fn every_place_an_expression_can_be() {
        let places = [
            ("let", "let x = C\nreturn x"),
            ("let _", "let _ = C\nreturn 0"),
            ("var", "var x = C\nreturn x"),
            ("let tuple", "let (a, b) = (C, 1)\nreturn a"),
            ("assign", "var x = 0\nx = C\nreturn x"),
            ("assign index", "var x = [0, 1]\nx[C] = 1\nreturn 0"),
            (
                "write back",
                "var m = {1: [1]}\nvar s = m[C]\ns = push(s, 1)\nm[C] = s\nreturn 0",
            ),
            ("push", "var x = [0]\nx = push(x, C)\nreturn 0"),
            ("return", "return C"),
            ("while", "while C > 2 { return 1 }\nreturn 0"),
            ("while body", "while true { return C }\nreturn 0"),
            ("for", "for i in 0..C { return i }\nreturn 0"),
            ("for body", "for i in 0..1 { return C }\nreturn 0"),
            ("statement", "show(C)\nreturn 0"),
            ("array", "return len([1, C])"),
            ("map key", "return len({C: 1})"),
            ("map value", "return len({1: C})"),
            ("string", "return len(\"{C}\")"),
            ("unary", "return -C"),
            ("binary", "return 1 + C"),
            (
                "logical",
                "if true and C > 0 { return 1 } else { return 0 }",
            ),
            ("range", "return len(C..9)"),
            ("argument", "return id(C)"),
            ("index", "return [1, 2][C]"),
            ("indexed", "return [C][0]"),
            ("field", "return P { x: C }.x"),
            ("tuple field", "return (C, 1).0"),
            (
                "variant",
                "return match Some(C) { Some(n) => n, None => 0 }",
            ),
            ("match", "return match C { 0 => 1, _ => 0 }"),
            ("guard", "return match 1 { n if n > C => 1, _ => 0 }"),
            ("arm", "return match 1 { 1 => C, _ => 0 }"),
            (
                "try",
                "let o = () => {\n  let x = Some(C)?\n  return Some(x)\n}\nlet _ = o()\nreturn 0",
            ),
            ("lambda", "return ((x) => x + C)(1)"),
            ("lambda in lambda", "return ((x) => ((y) => y + C)(x))(1)"),
            ("if", "if C > 0 { return 1 }\nreturn 0"),
            ("then", "if true { return C }\nreturn 0"),
            ("else", "if true { return 0 } else { return C }"),
            (
                "else if",
                "if true { return 0 } else if C > 0 { return 1 } else { return 2 }",
            ),
            ("to float", "let x: float = C\nreturn 0"),
            ("pod", "return await pod[thread] id(C)"),
            ("isolated pod", "return await pod[isolated] id(C)"),
            (
                "pod of a lambda",
                "return await pod[isolated] ((x) => x + C)(1)",
            ),
            ("await else", "return await pod[thread] id(1) else C"),
            ("type_of", "return len(type_of(C))"),
            ("method", "return C.id()"),
        ];
        for (place, body) in places {
            let (names, fns) = uses(&format!(
                "struct P {{ x: int }}\nlet UNUSED = 1\nlet C = 1\n\
                 fn id(x: int) -> int {{ return x }}\nfn f() -> int {{\n{body}\n}}\n"
            ));
            let used: Vec<_> = fns["f"].globals_used().iter().map(|s| &names[s]).collect();
            assert!(used.iter().any(|n| *n == "C"), "{place}: {used:?}");
            assert!(used.iter().all(|n| *n != "UNUSED"), "{place}: {used:?}");
        }
    }

    // What's sent for a call: the constants reached from the callee, the
    // arguments and other constants, not the rest.
    #[test]
    fn only_reached_constants_are_sent() {
        let (names, fns) = uses(
            "let BIG = [1]\nlet DIRECT = 2\nlet (DEEP, SKIP) = (3, 4)\nlet IN_ARG = 5\n\
             let NOT_YET = 6\nlet FN = deep\nlet FNS = [((x: int) => x, 1)]\nlet IN_FNS = 7\n\
             fn deep() -> int { return DEEP + NOT_YET + deeper(1) }\n\
             fn deeper(n: int) -> int { if n > 0 { return deep() }\nreturn 0 }\n\
             fn f() -> int { return DIRECT + FN() + FNS[0].0(1) }\n\
             fn arg() -> int { return IN_ARG }\n\
             fn in_fns(x: int) -> int { return IN_FNS }\n",
        );
        let func = |name: &str| {
            Value::Func(Arc::new(Closure {
                def: fns[name].clone(),
                captured: Vec::new(),
            }))
        };
        let count = *names.keys().last().unwrap() as usize + 1;
        let mut globals = vec![Value::Unit; count];
        for (slot, name) in &names {
            globals[*slot as usize] = match name.as_str() {
                "BIG" => Value::array(vec![Value::Int(1); 1_000_000]),
                "FN" => func("deep"),
                "FNS" => Value::array(vec![Value::Tuple(Arc::new(vec![
                    func("in_fns"),
                    Value::Int(1),
                ]))]),
                "NOT_YET" => Value::Uninit,
                n if fns.contains_key(n) => func(n),
                _ => Value::Int(1),
            };
        }
        let send = |args: &[Value], globals: &[Value], kept: &mut Kept| {
            let mut call = Call::new(1, crate::error::Span::new(1, 1, 1), &func("f")).unwrap();
            call.set_args(args).unwrap();
            let sent = call.globals(globals, kept).unwrap();
            assert!(sent.bytes.len() < 1000, "{} bytes", sent.bytes.len());
            let mut defs = crate::ast::Defs::default();
            defs.fns.extend(fns.values().map(|d| (d.global, d.clone())));
            let back = decode_globals(&sent.bytes, &defs).unwrap();
            for (slot, v) in &back {
                assert_eq!(v.repr(), globals[*slot as usize].repr());
            }
            kept.add(sent);
            let mut sent: Vec<_> = back.iter().map(|(s, _)| names[s].clone()).collect();
            sent.sort();
            sent.join(" ")
        };
        let sent = |args: &[Value]| send(args, &globals, &mut Kept::default());
        let always = "DEEP DIRECT FN FNS IN_FNS";
        assert_eq!(sent(&[]), format!("{always} NOT_YET"));
        // A function inside an argument.
        let some = Value::Map(imbl::OrdMap::unit(
            crate::value::Key(Value::Int(1)),
            func("arg"),
        ));
        assert_eq!(
            sent(std::slice::from_ref(&some)),
            "DEEP DIRECT FN FNS IN_ARG IN_FNS NOT_YET"
        );

        // A worker keeps what it was sent. One without a value is sent again,
        // also when it's only reached through one that is kept.
        let mut kept = Kept::default();
        assert_eq!(send(&[], &globals, &mut kept), format!("{always} NOT_YET"));
        assert_eq!(send(&[], &globals, &mut kept), "NOT_YET");
        let mut later = globals.clone();
        let slot = names.iter().find(|(_, n)| *n == "NOT_YET").unwrap().0;
        later[*slot as usize] = Value::Int(6);
        assert_eq!(send(&[some], &later, &mut kept), "IN_ARG NOT_YET");
        assert_eq!(send(&[], &later, &mut kept), "");
        // A call from before it had its value must not see it.
        assert_eq!(send(&[], &globals, &mut kept), "NOT_YET");
        assert_eq!(send(&[], &later, &mut kept), "NOT_YET");
    }
}
