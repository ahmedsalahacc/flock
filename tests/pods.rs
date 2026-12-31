//! The threads that run pods (`src/interp/pool.rs`): every program here must
//! end with the right answer, with one thread as well as with several. Each
//! has a time limit, so one that hangs fails instead of hanging the tests.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How each program runs: `FLOCK_POD_THREADS` (empty: as many threads as
/// cores) and `FLOCK_ENGINE` (`vm` is the default).
const RUNS: [(&str, &str); 6] = [
    ("1", "vm"),
    ("3", "vm"),
    ("", "vm"),
    ("1", "tree"),
    ("3", "tree"),
    ("", "tree"),
];

struct Program {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    errors: std::thread::JoinHandle<String>,
    file: std::path::PathBuf,
    until: Instant,
}

impl Program {
    fn start(name: &str, src: &str, run: (&str, &str), secs: u64) -> Program {
        let (threads, engine) = run;
        let file = std::env::temp_dir().join(format!(
            "flock-pods-{name}-{threads}-{engine}-{}.flk",
            std::process::id()
        ));
        std::fs::write(&file, src).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_flock"))
            .arg("run")
            .arg(&file)
            .env("FLOCK_POD_THREADS", threads)
            .env("FLOCK_ENGINE", engine)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = mpsc::channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut stderr = child.stderr.take().unwrap();
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Program {
            stdin: child.stdin.take(),
            child,
            lines,
            errors,
            file,
            until: Instant::now() + Duration::from_secs(secs),
        }
    }

    /// The next line it prints; `None` when it has ended.
    fn line(&mut self) -> Option<String> {
        let left = self.until.saturating_duration_since(Instant::now());
        match self.lines.recv_timeout(left) {
            Ok(line) => Some(line),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = self.child.kill();
                panic!("{}: still running at its time limit", self.file.display());
            }
        }
    }

    /// The rest of its output, and its error output. It must succeed.
    fn end(mut self) -> (String, String) {
        self.stdin = None;
        let mut out = Vec::new();
        while let Some(line) = self.line() {
            out.push(line);
        }
        let ok = self.child.wait().unwrap().success();
        let errors = self.errors.join().unwrap();
        let _ = std::fs::remove_file(&self.file);
        assert!(ok, "{}: {errors}", self.file.display());
        (out.join("\n"), errors)
    }
}

/// Runs `src` in each way: it must print `expected`.
fn check(name: &str, src: &str, expected: &str) {
    for run in RUNS {
        let (out, errors) = Program::start(name, src, run, 60).end();
        assert_eq!(out, expected, "{name} with {run:?}: {errors}");
    }
}

// `await` must run only the pod it waits for. `a` waits for `leaf`; if its
// thread ran `b` meanwhile, `b` would wait for `a`, which is paused under it.
#[test]
fn await_never_runs_another_pod() {
    check(
        "a-leaf-b",
        "import std.time
fn leaf() -> int { time.sleep(0.01)
return 1 }
fn a() -> int { return 1 + await pod[thread] leaf() }
fn b(fs: [Future[int]]) -> int { return 1 + await fs[0] }
var total = 0
for i in 0..20 {
  let x = pod[thread] a()
  let y = pod[thread] b([x])
  let z = pod[thread] b([y])
  total = total + await z + await y + await x
}
show(total)
",
        "180",
    );
}

#[test]
fn pods_that_start_and_await_pods() {
    check(
        "fib",
        "fn fib(n: int) -> int {
  if n < 2 { return n }
  let a = pod[thread] fib(n - 1)
  let b = pod[thread] fib(n - 2)
  return await a + await b
}
show(fib(16), await pod[thread] fib(12))
",
        "987 144",
    );
}

// Pods that wait for something else than a pod don't keep others from
// running: with a thread each, or 5 s one after the other.
#[test]
fn sleeping_pods_dont_hold_up_others() {
    check(
        "sleep",
        "import std.time
fn nap(i: int) -> int { time.sleep(0.2)
return i }
let start = clock()
let pods = map(0..50, (i) => pod[thread] nap(i))
show(fold(pods, 0, (n, p) => n + await p), clock() - start < 2.5)
",
        "1225 true",
    );
}

// Each pod runs on the stack of the one that awaits it, until too much of
// it is used; then another thread goes on. (In a debug build, about every
// 6,000 pods.)
#[test]
fn a_deep_chain_of_pods() {
    check(
        "chain",
        "fn down(n: int) -> int {
  if n == 0 { return 0 }
  return 1 + await pod[thread] down(n - 1)
}
show(down(15000))
fn inc(x: int) -> int { return x + 1 }
var f = pod[thread] inc(0)
for i in 0..3000 { f = pod[thread] inc(f) }
show(await f)
// Awaited near the bottom of its own recursion, a pod can still recurse as
// deep as it could on a thread of its own.
fn rec(n: int, last: int) -> int {
  if n > 0 { return 1 + rec(n - 1, last) }
  if last == 0 { return 0 }
  return await pod[thread] rec(9000, last - 1)
}
show(rec(9000, 4))
",
        "15000\n3001\n45000",
    );
}

// They only wait: with every thread busy, the pods they wait for still get
// one, and a slow pod isn't run in place of waiting for the first.
#[test]
fn await_any_and_await_timeout_with_a_full_pool() {
    check(
        "any",
        "import std.time
import std.pods
fn busy(seconds: float) -> int {
  let end = clock() + seconds
  while clock() < end { }
  return 0
}
fn quick(x: int) -> int { return x }
fn nap(x: int) -> int { time.sleep(3.0)
return x }
fn first(fs: [Future[int]]) -> int { let (i, v) = pods.await_any(fs)
return v }
// Every thread is busy for a moment.
let full = map(0..20, (i) => pod[thread] busy(0.01))
show(pods.await_timeout(pod[thread] quick(1), 30.0))
let start = clock()
let slow = pod[thread] nap(2)
show(pods.await_timeout(slow, 0.05))
show(pods.await_any([slow, pod[thread] quick(3)]))
// The same inside pods.
show(await pod[thread] first([slow, pod[thread] quick(4)]))
show(clock() - start < 2.5, await slow)
",
        "Some(1)\nNone\n(1, 3)\n4\ntrue 2",
    );
}

// Pods that compute for long, or without end, don't keep others from
// starting: every pod had a thread of its own before the pool. (Review of
// #87: these hung, or gave the result of a slow pod.)
#[test]
fn busy_pods_dont_keep_others_from_starting() {
    check(
        "endless",
        "import std.time
import std.pods
fn endless() -> int { while true { }
return 0 }
fn quick(x: int) -> int { return x }
fn begin(n: int) -> int { for i in 0..n { let _ = pod[thread] endless() }
return n }
// More of them than threads, and started by a pod too.
let a = begin(max(4, pods.cores() + 1))
let b = await pod[thread] begin(3)
time.sleep(0.2)
show(await pod[thread] quick(7))
// Also once the main program computes itself.
let later = pod[thread] quick(8)
let end = clock() + 0.5
while clock() < end { }
show(pods.await_timeout(later, 20.0)) // the system may take a while
let start = clock()
show(fold(map(0..200, (i) => pod[thread] quick(i)), 0, (n, p) => n + await p), clock() - start < 5.0)
exit(0)
",
        "7\nSome(8)\n19900 true",
    );
    // These run pods all the time, but always the ones they await.
    check(
        "busy-inline",
        "import std.pods
fn quick(x: int) -> int { return x }
fn spin() -> int { var n = 0
while true { n = await pod[thread] quick(n) }
return 0 }
for i in 0..4 { let _ = pod[thread] spin() }
show(pods.await_timeout(pod[thread] quick(5), 20.0))
exit(0)
",
        "Some(5)",
    );
    check(
        "busy-any",
        "import std.pods
fn busy(seconds: float) -> float {
  let end = clock() + seconds
  while clock() < end { }
  return seconds
}
let all = [pod[thread] busy(3.0), pod[thread] busy(3.0), pod[thread] busy(3.0), pod[thread] busy(0.0)]
show(pods.await_any(all))
",
        "(3, 0.0)",
    );
    check(
        "busy-timeout",
        "import std.pods
fn busy(seconds: float, x: int) -> int {
  let end = clock() + seconds
  while clock() < end { }
  return x
}
for i in 0..3 { show(pods.await_timeout(pod[thread] busy(3.0, i), 0.05)) }
show(pods.await_timeout(pod[thread] busy(0.0, 42), 1.0))
",
        "None\nNone\nNone\nSome(42)",
    );
}

#[test]
fn a_pod_that_reads_input_doesnt_hold_up_others() {
    for run in RUNS {
        let src = "import std.io
fn ask() -> str { return match io.read_line() { Some(s) => s, None => \"nothing\" } }
fn inc(x: int) -> int { return x + 1 }
let line = pod[thread] ask()
let other = pod[thread] ask()
fn sum() -> int { return fold(map(0..100, (i) => pod[thread] inc(i)), 0, (n, p) => n + await p) }
show(await pod[thread] sum())
show(await line != await other)
";
        let mut p = Program::start("input", src, run, 60);
        assert_eq!(p.line().as_deref(), Some("5050"));
        p.stdin.as_mut().unwrap().write_all(b"a\nb\n").unwrap();
        assert_eq!(p.line().as_deref(), Some("true"));
        p.end();
    }
}

#[test]
fn pods_that_start_isolated_pods() {
    check(
        "isolated",
        "fn sq(x: int) -> int { return x * x }
fn both(x: int) -> int {
  let a = pod[isolated] sq(x)
  let b = pod[thread] sq(x)
  return await a + await b
}
// Pods inside the isolated pod too.
fn inside(x: int) -> int { return fold(map(0..x, (i) => pod[thread] both(i)), 0, (n, p) => n + await p) }
show(fold(map(0..12, (i) => pod[thread] both(i)), 0, (n, p) => n + await p))
show(await pod[isolated] inside(4))
",
        "1012\n28",
    );
}

// Failures arrive as before, also from a pod that runs on the stack of the
// one that awaits it, and nobody else is hurt.
#[test]
fn failed_pods_in_the_pool() {
    let src = "fn bad(x: int) -> int { return x % 0 }
fn endless(n: int) -> int { return endless(n + 1) }
fn ok(x: int) -> int { return x }
fn pass(x: int) -> int { return x }
let fs = map(0..50, (i) => pod[thread] ok(i))
show(await pod[thread] bad(1) else 0 - 1, await pod[thread] endless(0) else 0 - 2)
show(await pod[thread] pass(pod[thread] bad(1)) else 0 - 3)
show(fold(fs, 0, (n, p) => n + await p))
let _ = pod[thread] bad(7)
";
    for run in RUNS {
        let (out, errors) = Program::start("failed", src, run, 60).end();
        assert_eq!(out, "-1 -2\n-3\n1225");
        assert_eq!(errors.matches("never awaited").count(), 1, "{errors}");
    }
}

// Pods made at random, which take each other's futures as arguments, in
// arrays and in lambdas, start pods, sleep, and wait in every way. The same
// graph without pods gives the numbers to expect.
#[test]
fn random_graphs_of_pods() {
    let src = "import std.env
import std.list
import std.pods
import std.random
import std.string
import std.time

let M = 1000003
fn mix(a: int, b: int) -> int { return (a * 31 + b) % M }
fn leaf(x: int) -> int { return mix(x, 7) }

fn slow(x: int) -> int { if x % 3 == 0 { time.sleep(0.001) }
return leaf(x) }

// What each kind of pod computes, from the values of the pods it depends on.
fn plain(kind: int, seed: int, xs: [int]) -> int {
  let n = fold(xs, seed, mix)
  if kind == 1 { return leaf(n) + leaf(n + 1) }
  if kind == 2 { return leaf(leaf(leaf(n))) }
  return n
}

fn three(x: int) -> int { return await pod[thread] two(x) }
fn two(x: int) -> int { return leaf(await pod[thread] slow(x)) }
fn sum(seed: int, get: fn() -> [int]) -> int { return fold(get(), seed, mix) }

fn with_futures(kind: int, seed: int, fs: [Future[int]]) -> int {
  if kind == 1 {
    let a = pod[thread] with_futures(0, seed, fs)
    let n = await a
    let l = pod[thread] slow(n)
    let r = pod[thread] leaf(n + 1)
    return await r + await l
  }
  if kind == 2 { return leaf(await pod[thread] three_of(pod[thread] with_futures(0, seed, fs))) }
  if kind == 3 {
    // The first that is done, or none in time: only waits.
    let (i, v) = pods.await_any(fs)
    let same = match pods.await_timeout(fs[i], 0.0) { Some(w) => w == v, None => false }
    if not same { return 0 - 1 }
  }
  return fold(fs, seed, (n, f) => mix(n, await f))
}
fn three_of(x: int) -> int { return leaf(await pod[thread] slow(x)) }
fn with_values(kind: int, seed: int, a: int, b: int) -> int { return plain(kind, seed, [a, b]) }

// Pods that wait for their arguments: a chain of them, awaited at once, and
// some that take a pod that fails.
fn broken(x: int) -> int { if x % 2 == 0 { time.sleep(0.001) }
return x % 0 }
fn pick(a: int, b: int, c: int) -> int { return a }
fn chained(seed: int, f: Future[int], g: Future[int]) -> int {
  let a = pod[thread] with_values(0, seed, f, g)
  let b = pod[thread] with_values(0, seed, a, f)
  let c = pod[thread] with_values(0, seed, pod[thread] slow(b), a)
  let bad = await pod[thread] pick(a, pod[thread] broken(seed), c) else 0 - 7
  if bad != 0 - 7 { return bad }
  return await c
}
fn chained_plain(seed: int, f: int, g: int) -> int {
  let a = plain(0, seed, [f, g])
  let b = plain(0, seed, [a, f])
  return plain(0, seed, [leaf(b), a])
}

fn graph(seed: int, size: int) -> int {
  var rng = random.new(seed)
  var fs = [pod[thread] leaf(seed)]
  var values = [leaf(seed)]
  for i in 1..size {
    let (kind, r1) = random.next_int(rng, 0, 4)
    let (n, r2) = random.next_int(r1, 1, 4)
    // Mostly recent ones, for long chains.
    let (spread, r3) = random.next_int(r2, 1, 12)
    rng = r3
    var deps: [int] = []
    for k in 0..n {
      let (d, r) = random.next_int(rng, max(0, i - spread), i - 1)
      rng = r
      deps = push(deps, d)
    }
    let mine = map(deps, (d) => fs[d])
    let known = map(deps, (d) => values[d])
    if i % 7 == 0 {
      let (f, g) = (mine[0], mine[len(mine) - 1])
      fs = push(fs, pod[thread] chained(i, f, g))
      values = push(values, chained_plain(i, known[0], known[len(known) - 1]))
    } else if kind == 4 {
      let two = [known[0], known[len(known) - 1]]
      fs = push(fs, pod[thread] with_values(i % 3, i, mine[0], mine[len(mine) - 1]))
      values = push(values, plain(i % 3, i, two))
    } else if i % 9 == 0 {
      fs = push(fs, pod[thread] sum(i, () => map(mine, (f) => await f)))
      values = push(values, plain(0, i, known))
    } else {
      fs = push(fs, pod[thread] with_futures(kind, i, mine))
      values = push(values, plain(kind, i, known))
    }
  }
  // Await them in another order than they were started.
  var wrong = 0
  let (order, _) = random.shuffle(rng, list.concat(map(0..size, (i) => i), []))
  for i in order { if await fs[i] != values[i] { wrong = wrong + 1 } }
  return wrong
}

for seed in 0..15 {
  show(seed, graph(seed, 150), await pod[thread] graph(seed + 100, 400))
}
";
    let expected: Vec<String> = (0..15).map(|seed| format!("{seed} 0 0")).collect();
    check("graphs", src, &expected.join("\n"));
}

// Whoever starts many pods goes on after waiting for some of them, and is
// never stuck under one that it doesn't await. (Review of #90: the main
// program ran one itself, and a pod ran the new one, so these could hang.)
#[test]
fn starting_many_pods_never_gets_stuck() {
    check(
        "heartbeat",
        "import std.time
fn work(i: int) -> int { return i * 2 }
fn heartbeat() -> int { while true { time.sleep(0.01) }
return 0 }
let hb = pod[thread] heartbeat()
for i in 0..1000 { let _ = pod[thread] work(i) }
show(\"main done\")
exit(0)
",
        "main done",
    );
    check(
        "many-timeout",
        "import std.pods
import std.time
fn quick(i: int) -> int { return i }
fn nap(x: int) -> int { time.sleep(5.0)
return x }
let long = pod[thread] nap(42)
let start = clock()
for i in 0..400 { let _ = pod[thread] quick(i) }
show(pods.await_timeout(long, 0.1), clock() - start < 4.0)
exit(0)
",
        "None true",
    );
    // 10,000 pods wait for the slow one, and the last for a file that the
    // parent writes after it has started them all.
    for run in RUNS {
        let file = std::env::temp_dir().join(format!(
            "flock-pods-written-{}-{}-{}",
            run.0,
            run.1,
            std::process::id()
        ));
        let _ = std::fs::remove_file(&file);
        let src = "import std.fs
import std.time
fn nap(x: int) -> int { time.sleep(0.5)
return x }
fn inc(s: int, i: int) -> int { return s + i }
fn poll(path: str) -> int { while not fs.exists(path) { time.sleep(0.005) }
return 7 }
fn parent(path: str) -> int {
  let s = pod[thread] nap(1)
  time.sleep(0.1)
  for i in 0..10000 { let _ = pod[thread] inc(s, i) }
  let p = pod[thread] poll(path)
  let w = fs.write_file(path, \"x\")
  return await p
}
show(await pod[thread] parent(\"PATH\"))
"
        .replace("PATH", &file.to_string_lossy().replace('\\', "/"));
        let (out, errors) = Program::start("parent-poll", &src, run, 60).end();
        assert_eq!(out, "7", "{run:?}: {errors}");
        let _ = std::fs::remove_file(&file);
    }
}

// The error of a pod that others take as an argument reaches all of them,
// in the order of the arguments, with the same notes as ever. A pod with an
// argument that failed doesn't wait for those after it.
#[test]
fn errors_go_through_arguments() {
    let src = "import std.time
fn bad(x: int) -> int { return x % 0 }
fn nap(x: int) -> int { time.sleep(3.0)
return x }
fn inc(x: int) -> int { return x + 1 }
fn first(a: int, b: int) -> int { return a }
var f = pod[thread] bad(1)
for i in 0..200 { f = pod[thread] inc(f) }
show(await f else 0 - 1)
let start = clock()
show(await pod[thread] first(pod[thread] bad(1), pod[thread] nap(1)) else 0 - 2, clock() - start < 2.0)
let g = pod[thread] inc(pod[thread] bad(2))
show(await pod[thread] inc(g))
";
    for run in RUNS {
        let mut p = Program::start("arg-errors", src, run, 60);
        assert_eq!(p.line().as_deref(), Some("-1"));
        assert_eq!(p.line().as_deref(), Some("-2 true"));
        assert_eq!(p.line(), None);
        assert!(!p.child.wait().unwrap().success());
        let errors = p.errors.join().unwrap();
        let _ = std::fs::remove_file(&p.file);
        assert!(errors.contains("division by zero"), "{errors}");
        let waited = errors.matches("whose result this pod (line 13)").count();
        let waited = waited + errors.matches("whose result this pod (line 12)").count();
        assert_eq!(waited, 2, "{errors}");
        assert!(
            errors.contains("started at line 13 and awaited at line 13"),
            "{errors}"
        );
        assert!(!errors.contains("never awaited"), "{errors}");
    }
}

/// How many threads a program starts for its pods. Not in a process of its
/// own, to be able to ask.
fn threads_started(src: &'static str) -> usize {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(flock::STACK_SIZE)
        .spawn(move || {
            flock::interp::pool::has_big_stack();
            let mut session = flock::Session::new(Box::new(std::io::sink()), false, false);
            session.run(src).map_err(|e| e.message).expect("runs");
            let _ = tx.send(session.pod_threads_started());
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(60)).expect("in time")
}

// Each pod had a thread of its own: 5,000, 5,000 and 1,973.
#[test]
fn pods_share_a_few_threads() {
    let cores = std::thread::available_parallelism().unwrap().get();
    let one_by_one = "fn inc(x: int) -> int { return x + 1 }
var n = 0
while n < 5000 { n = await pod[thread] inc(n) }";
    // (And one that watches the queue.) When the machine is so busy that no pod
    // ends for 10 ms, a few more start. So the best of three runs counts.
    let few = |src| (0..3).any(|_| threads_started(src) <= cores + 1);
    assert!(few(one_by_one));
    let all_at_once = "fn inc(x: int) -> int { return x + 1 }
let pods = map(0..5000, (i) => pod[thread] inc(i))
let n = fold(pods, 0, (n, p) => n + await p)";
    assert!(few(all_at_once));
    let recursive = "fn fib(n: int) -> int {
  if n < 2 { return n }
  let a = pod[thread] fib(n - 1)
  let b = pod[thread] fib(n - 2)
  return await a + await b
}
let n = fib(15)";
    let started = threads_started(recursive);
    assert!(started < 200, "{started} threads");
    // A thread for each that waits, and no more the second time.
    let naps = "import std.time
fn nap(i: int) -> int { time.sleep(0.05)
return i }
for i in 0..20 { let _ = map(map(0..4, (i) => pod[thread] nap(i)), (p) => await p) }";
    let started = threads_started(naps);
    assert!(started <= 5 + cores, "{started} threads");

    // Each pod that waited for its argument held a thread: 252 here.
    let chain = "import std.time
fn slow() -> int { time.sleep(0.2)
return 0 }
fn inc(x: int) -> int { return x + 1 }
var f = pod[thread] slow()
for i in 0..1000 { f = pod[thread] inc(f) }
let n = await f";
    let started = threads_started(chain);
    assert!(started <= cores + 2, "{started} threads");
}

// The main program waited, without a limit, while 256 pods were unfinished.
// All of these wait for a message that it sends after starting them.
#[test]
fn many_pods_wait_for_a_message_from_the_main_program() {
    check(
        "many_readers",
        "import std.mailbox
fn read(box: Mailbox[int]) -> int { return match box.recv() { Some(n) => n
  None => 0 - 1000 } }
let box = mailbox.new(1)
let readers = map(0..1000, (i) => pod[thread] read(box))
for i in 0..1000 { box.send(i) }
show(fold(readers, 0, (n, r) => n + await r))",
        "499500",
    );
}

// Each side waits for the other in turn, also when the pod runs on the stack
// of the one that awaits it.
#[test]
fn pods_that_talk_to_each_other() {
    check(
        "ping_pong",
        "import std.mailbox
fn pong(ping: Mailbox[int], pong: Mailbox[int]) -> int {
  var n = 0
  while true {
    match ping.recv() {
      Some(x) => { pong.send(x + 1)
        n = n + 1 }
      None => { return n }
    }
  }
  return n
}
fn play(rounds: int) -> int {
  let a: Mailbox[int] = mailbox.new(1)
  let b: Mailbox[int] = mailbox.new(1)
  let other = pod[thread] pong(a, b)
  var x = 0
  for i in 0..rounds {
    a.send(x)
    match b.recv() { Some(y) => { x = y }
      None => {} }
  }
  a.close()
  return x + await other
}
show(play(2000))
show(fold(map(0..20, (i) => pod[thread] play(100)), 0, (n, p) => n + await p))",
        "4000\n4000",
    );
}

// A pod in the middle of a chain of small mailboxes is full and empty all the
// time, and several pods wait at each one.
#[test]
fn a_chain_of_full_mailboxes() {
    check(
        "stages",
        "import std.mailbox
fn stage(from: Mailbox[int], to: Mailbox[int]) {
  while true {
    match from.recv() {
      Some(x) => to.send(x + 1)
      None => { return }
    }
  }
}
fn feed(to: Mailbox[int], n: int) {
  for i in 0..n { to.send(i) }
  to.close()
}
let first: Mailbox[int] = mailbox.new(2)
var from = first
let feeder = pod[thread] feed(first, 3000)
fn close_after(stages: [Future[()]], box: Mailbox[int]) {
  for s in stages { await s }
  box.close()
}
for i in 0..5 {
  let to: Mailbox[int] = mailbox.new(2)
  let input = from
  let stages = map(0..4, (i) => pod[thread] stage(input, to))
  let _ = pod[thread] close_after(stages, to)
  from = to
}
var sum = 0
var going = true
while going {
  match from.recv() { Some(x) => { sum = sum + x }
    None => { going = false } }
}
show(sum)",
        "4513500",
    );
}

/// Runs `src` in each way: it must stop because it's stuck, with these lines
/// in its error (after `= note: `) and this output.
fn check_stuck(name: &str, src: &str, out: &str, notes: &[&str]) {
    for run in RUNS {
        let mut program = Program::start(name, src, run, 60);
        let mut lines = Vec::new();
        while let Some(line) = program.line() {
            lines.push(line);
        }
        assert!(!program.child.wait().unwrap().success(), "{name}: {run:?}");
        let errors = program.errors.join().unwrap();
        let _ = std::fs::remove_file(&program.file);
        lines.sort();
        assert_eq!(lines.join("\n"), out, "{name} with {run:?}: {errors}");
        assert_eq!(
            errors.matches("the program is stuck").count(),
            1,
            "{run:?}: {errors}"
        );
        assert!(!errors.contains("warning"), "{run:?}: {errors}");
        for note in notes {
            assert!(errors.contains(note), "no {note:?} with {run:?}: {errors}");
        }
    }
}

const TAKE: &str = "import std.mailbox
import std.pods
import std.time
fn take(from: Mailbox[int], to: Mailbox[int]) -> int {
  match from.recv() { Some(n) => { to.send(n)
    return n }
    None => { return 0 } }
}
let a: Mailbox[int] = mailbox.new(1)
let b: Mailbox[int] = mailbox.new(1)
";

// These hung forever.
#[test]
fn stuck_programs_end_with_an_error() {
    let each_other = "let p = pod[thread] take(a, b)
let q = pod[thread] take(b, a)
show(await p + await q)";
    let notes = [
        "pod #1 (`take`) waits for a message (line 5)",
        "pod #2 (`take`) waits for a message (line 5)",
    ];
    check_stuck("each_other", &format!("{TAKE}{each_other}"), "", &notes);

    // Nothing goes on with the `else` value.
    let with_else = "show(await pod[thread] take(a, b) else 5)";
    check_stuck("with_else", &format!("{TAKE}{with_else}"), "", &notes[..1]);

    // One pod after the other was awaited before it could start.
    let any = "show(pods.await_any(map(0..20, (i) => pod[thread] take(a, b))))";
    let notes = ["the main program waits for one of several pods", "13 more"];
    check_stuck("any", &format!("{TAKE}{any}"), "", &notes);

    let at_the_end = "for i in 0..3 { let _ = pod[thread] take(a, b) }
show(\"the end\")";
    let notes = ["the main program has ended", "pod #3 (`take`) waits"];
    check_stuck(
        "at_the_end",
        &format!("{TAKE}{at_the_end}"),
        "the end",
        &notes,
    );

    // The main program is held at its 256th unfinished pod when the first
    // mailbox is made (issue #111).
    let at_the_limit = "fn late(i: int) -> int {
  time.sleep(0.2)
  let own: Mailbox[int] = mailbox.new(1)
  return match own.recv() { Some(n) => n
    None => 0 }
}
let ps = map(0..300, (i) => pod[thread] late(i))
show(await ps[0])";
    let imports = "import std.mailbox\nimport std.time\n";
    let notes = ["pod #1 (`late`) waits for a message", "and 293 more"];
    check_stuck(
        "at_the_limit",
        &format!("{imports}{at_the_limit}"),
        "",
        &notes,
    );

    // Those that wait with a pod on their stack are named too.
    let nested = "fn down(n: int) -> int {
  return if n == 0 { take(a, b) } else { await pod[thread] down(n - 1) }
}
show(await pod[thread] down(2))";
    let notes = [
        "pod #1 (`down`) waits for pod #2 (`down`) (line 12)",
        "pod #2 (`down`) waits for pod #3 (`down`) (line 12)",
        "pod #3 (`down`) waits for a message (line 5)",
    ];
    check_stuck("nested", &format!("{TAKE}{nested}"), "", &notes);

    // A pod that used a lot of stack ends its thread too.
    let deep = "fn down(n: int) -> int { return if n == 0 { 0 } else { 1 + down(n - 1) } }
let d = pod[thread] down(9000)
time.sleep(0.3)
let p = pod[thread] take(a, b)
show(await p + await d)";
    check_stuck(
        "deep",
        &format!("{TAKE}{deep}"),
        "",
        &["waits for a message"],
    );
}

// Everything waits for a moment, but one of them goes on by itself.
#[test]
fn programs_that_wait_for_the_outside_are_not_stuck() {
    let source = "import std.mailbox
import std.pods
import std.time
fn slow(n: int) -> int { time.sleep(0.05)
  return n }
fn late(to: Mailbox[int], n: int) {
  time.sleep(0.05)
  to.send(await pod[isolated] slow(n))
}
fn relay(from: Mailbox[int], to: Mailbox[int]) {
  for n in from { to.send(n + 1) }
  to.close()
}
let a: Mailbox[int] = mailbox.new(1)
let b: Mailbox[int] = mailbox.new(1)
let r = pod[thread] relay(a, b)
for i in 0..3 {
  let l = pod[thread] late(a, i)
  show(b.recv())
  await l
}
fn close(a: Mailbox[int]) -> int { a.close()
  return 5 }
show(pods.await_timeout(r, 0.05) == None)
show(await pod[thread] close(a), b.recv())
await r";
    let expected = "Some(1)\nSome(2)\nSome(3)\ntrue\n5 None";
    check("outside", source, expected);
}

// Two pods that got each other's future.
#[test]
fn a_circle_of_pods_is_an_error() {
    let source = "import std.mailbox
import std.time
fn wait(box: Mailbox[Future[int]]) -> int {
  return match box.recv() { Some(f) => await f
    None => 0 }
}
fn busy() -> int { time.sleep(3.0)
  return 1 }
let b = pod[thread] busy()
let boxes: [Mailbox[Future[int]]] = map(0..3, (i) => mailbox.new(1))
let pods = map(boxes, (box) => pod[thread] wait(box))
for i in 0..3 { boxes[i].send(pods[(i + 1) % 3]) }
show(await pods[0] else -1, await pods[1] else -1, await pods[2] else -1, clock() < 2.5)";
    check("circle", source, "-1 -1 -1 true");
}

// Issue #99: with about 16,000 threads, the next one took the process down.
#[test]
fn more_pods_wait_than_there_can_be_threads() {
    let naps = "import std.time
import std.pods
fn nap(i: int) -> int { time.sleep(0.2)
  return i }
fn go(n: int) -> int { return len(pods.await_all(map(0..n, (i) => pod[thread] nap(i)))) }
show(await pod[thread] go(30000))";
    let (out, _) = Program::start("naps", naps, ("", "vm"), 100).end();
    assert_eq!(out, "30000");

    // The sender is behind the readers in the queue, so it can't start.
    let source = "import std.mailbox
fn read(box: Mailbox[int]) -> int { return match box.recv() { Some(n) => n
  None => 0 } }
fn send(box: Mailbox[int]) -> int { for i in 0..12000 { box.send(1) }
  return 0 }
let box: Mailbox[int] = mailbox.new(1)
let readers = map(0..12000, (i) => pod[thread] read(box))
let s = pod[thread] send(box)
show(await readers[0])";
    let mut program = Program::start("readers", source, ("", "vm"), 100);
    assert_eq!(program.line(), None);
    assert!(!program.child.wait().unwrap().success());
    let errors = program.errors.join().unwrap();
    let _ = std::fs::remove_file(&program.file);
    assert!(errors.contains("the program is stuck"), "{errors}");
    assert!(
        errors.contains("could not start a thread for the pod"),
        "{errors}"
    );
}

// Eight pods change one value. Some updates fail, and one reads a file while
// the others wait for it.
#[test]
fn no_update_of_a_shared_value_is_lost() {
    let source = "import std.shared
import std.pods
import std.fs
fn add(s: Shared[int], n: int) -> int {
  for i in 0..n { s.update((x) => x + 1) }
  return n
}
fn fail(s: Shared[int], n: int) -> int {
  s.update((x) => x % 0)
  return n
}
fn slow(s: Shared[int]) -> int {
  s.update((x) => if fs.exists(\"/\") { x + 1 } else { x })
  return 1
}
let s = shared.new(0)
let adds = map(0..8, (i) => pod[thread] add(s, 10000))
let fails = map(0..20, (i) => pod[thread] fail(s, i))
let slows = map(0..20, (i) => pod[thread] slow(s))
let failed = len(filter(map(fails, (f) => await f else -1), (n) => n == -1))
show(fold(pods.await_all(adds), 0, (a, b) => a + b), len(pods.await_all(slows)), failed, s.read())";
    check("shared", source, "80000 20 20 80020");
}

// The same when a pod makes the program's first mailbox while the main
// program is already waiting at that limit (issue #111).
#[test]
fn a_pod_makes_the_first_mailbox() {
    check(
        "first_mailbox",
        "import std.mailbox
import std.time
fn read(box: Mailbox[int]) -> int { return match box.recv() { Some(n) => n
  None => 0 } }
fn server() -> Mailbox[int] {
  time.sleep(0.3)
  let box: Mailbox[int] = mailbox.new(1)
  for i in 0..20 { let _ = pod[thread] read(box) }
  return box
}
let s = pod[thread] server()
let readers = map(0..300, (i) => pod[thread] read(s))
let box = await s
for i in 0..320 { box.send(1) }
show(fold(readers, 0, (n, r) => n + await r))",
        "300",
    );
}

// More than 256 pods wait for the main program without using a mailbox or a
// `Shared` themselves: as arguments of each other, and through a pod of their
// own while another one computes without end.
#[test]
fn many_pods_wait_for_the_main_program_through_others() {
    check(
        "through_others",
        "import std.mailbox
import std.shared
import std.time
fn first(box: Mailbox[int]) -> int { return match box.recv() { Some(n) => n
  None => 0 } }
fn inc(x: int) -> int { return x + 1 }
fn through(box: Mailbox[int]) -> int {
  let p = pod[thread] first(box)
  time.sleep(0.001)
  return await p
}
fn spin(stop: Shared[bool]) { while not stop.read() {} }
let box: Mailbox[int] = mailbox.new(1)
var f = pod[thread] first(box)
for i in 0..1000 { f = pod[thread] inc(f) }
box.send(1)
show(await f)
let stop = shared.new(false)
let s = pod[thread] spin(stop)
let pods = map(0..300, (i) => pod[thread] through(box))
for i in 0..300 { box.send(1) }
stop.update((_) => true)
await s
show(fold(pods, 0, (n, p) => n + await p))",
        "1001\n300",
    );
}

// The main program waited, without a limit, while 256 pods were unfinished.
// These end when it changes a `Shared`, and there's no mailbox (issue #111).
#[test]
fn many_pods_wait_for_the_main_program_to_change_a_shared_value() {
    check(
        "stop",
        "import std.shared
import std.time
fn work(stop: Shared[bool], n: Shared[int]) {
  while not stop.read() {
    n.update((n) => n + 1)
    time.sleep(0.02)
  }
}
let stop = shared.new(false)
let n = shared.new(0)
let pods = map(0..257, (i) => pod[thread] work(stop, n))
show(\"all started\")
time.sleep(0.1)
stop.update((_) => true)
for p in pods { await p }
show(\"stopped\")",
        "all started\nstopped",
    );
}
