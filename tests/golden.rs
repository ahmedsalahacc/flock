//! Golden tests: every `tests/programs/NAME.flk` is run with the real
//! `flock` binary. Its stdout must equal `NAME.out`, and if `NAME.err`
//! exists, its stderr must equal that too (and the run must fail).
//!
//! To add a test: drop a `.flk` file plus its expected `.out` (and `.err`)
//! into tests/programs/.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

fn normalize(s: &str) -> String {
    s.replace("\r\n", "\n")
}

#[test]
fn golden_programs() {
    run_golden_programs(&[]);
}

// Arrays of numbers store plain numbers (see `src/array.rs`). Every program
// must print exactly the same when all arrays store `Value`s instead.
#[test]
fn golden_programs_with_boxed_arrays() {
    run_golden_programs(&[("FLOCK_ARRAYS", "boxed")]);
}

// The tree-walking interpreter is the reference: the bytecode VM, which runs
// programs normally, must do exactly the same.
#[test]
fn golden_programs_on_the_tree_walker() {
    run_golden_programs(&[("FLOCK_ENGINE", "tree")]);
}

#[test]
fn golden_programs_on_the_tree_walker_with_boxed_arrays() {
    run_golden_programs(&[("FLOCK_ENGINE", "tree"), ("FLOCK_ARRAYS", "boxed")]);
}

fn run_golden_programs(env: &[(&str, &str)]) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .expect("tests/programs exists")
        .filter_map(|e| {
            let p = e.ok()?.path();
            if p.extension()? == "flk" {
                Some(p.file_stem()?.to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no golden programs found");

    let failures: Vec<String> = names
        .iter()
        .flat_map(|name| run_golden_program(name, env))
        .collect();
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// Runs one golden program and says what differs from what's expected.
fn run_golden_program(name: &str, env: &[(&str, &str)]) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join("tests").join("programs");
    // Tests run in parallel, so another test can be running this program at
    // the same time. One that writes a file (always the same one) must wait
    // for the other to finish (QA on #65).
    static WRITES_A_FILE: Mutex<()> = Mutex::new(());
    let source = fs::read_to_string(dir.join(format!("{name}.flk"))).expect("the program");
    let _one_at_a_time = source
        .contains("fs.write_file")
        .then(|| WRITES_A_FILE.lock().unwrap_or_else(|e| e.into_inner()));

    let mut failures = Vec::new();
    // Use a forward-slash relative path so error messages match on every OS.
    let rel = format!("tests/programs/{name}.flk");
    let output = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", &rel])
        .envs(env.iter().copied())
        .current_dir(root)
        .output()
        .expect("run flock");
    let stdout = normalize(&String::from_utf8_lossy(&output.stdout));
    let stderr = normalize(&String::from_utf8_lossy(&output.stderr));

    let expected_out = fs::read_to_string(dir.join(format!("{name}.out")))
        .map(|s| normalize(&s))
        .unwrap_or_default();
    let err_path = dir.join(format!("{name}.err"));

    if stdout != expected_out {
        failures.push(format!(
            "{name}: stdout\n--- expected\n{expected_out}--- got\n{stdout}"
        ));
    }
    if err_path.exists() {
        let expected_err = normalize(&fs::read_to_string(err_path).unwrap());
        if stderr != expected_err {
            failures.push(format!(
                "{name}: stderr\n--- expected\n{expected_err}--- got\n{stderr}"
            ));
        }
        if output.status.success() {
            failures.push(format!("{name}: expected failure, but it succeeded"));
        }
    } else if !output.status.success() {
        failures.push(format!("{name}: failed unexpectedly\n{stderr}"));
    }
    failures
}

#[test]
fn check_command() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let run = |file: &str| {
        Command::new(env!("CARGO_BIN_EXE_flock"))
            .args(["check", file])
            .current_dir(root)
            .output()
            .expect("run flock")
    };

    // A valid program: reports ok and runs nothing.
    let ok = run("tests/programs/structs.flk");
    assert!(ok.status.success());
    assert_eq!(
        normalize(&String::from_utf8_lossy(&ok.stdout)),
        "ok: tests/programs/structs.flk has no errors\n"
    );

    // A program with a type error: same error as `flock run`, nothing printed by the program.
    let bad = run("tests/programs/check_before_run.flk");
    assert!(!bad.status.success());
    assert!(bad.stdout.is_empty());
    let expected = fs::read_to_string(root.join("tests/programs/check_before_run.err")).unwrap();
    assert_eq!(
        normalize(&String::from_utf8_lossy(&bad.stderr)),
        normalize(&expected)
    );
}

// QA on #20: `pod[gpu]` couldn't run a function defined in a module ("pod[gpu]
// runs a named function"), as `mod.f`, after `.{f}`, or inside the module.
// Checked, not run, so it doesn't need a GPU: the GPU code is built while
// checking.
#[test]
fn fix_gpu_pod_runs_module_fn() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["check", "tests/programs/modules/gpu_main.flk"])
        .current_dir(root)
        .output()
        .expect("run flock");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// QA on #20: in the REPL, an error inside a module imported by an earlier
// entry showed the module's internal line number (1048578).
#[test]
fn fix_repl_module_error_line() {
    let input = "import \"tests/programs/modules/scope_boom\"\nscope_boom.boom([1])\n";
    let (_, out, err) = flock_with_input(&["repl"], input);
    let all = format!("{out}{err}");
    assert!(
        all.contains("scope_boom.flk:2:"),
        "expected the module's own line, got:\n{all}"
    );
    assert!(
        !all.contains("104857"),
        "internal line number leaked:\n{all}"
    );
}

// Issue #108: the lambda's type is settled by a later entry.
#[test]
fn repl_bare_variant_of_another_module() {
    let input = "import std.mailbox\nlet box: Mailbox[int] = mailbox.new(1)\n\
                 let f = (r) => match r { Err(Full) => \"full\", _ => \"other\" }\n\
                 let g = (r) => match r { Err(why) => \"{why}\", _ => \"fine\" }\n\
                 f(box.try_send(1))\ng(box.try_send(1))\nf(box.try_send(1))\n";
    for (shown, errors) in repl_with_each_engine(input) {
        assert_eq!(shown, ["\"fine\""], "{errors}");
        let error = "`Full` is a variant of `std.mailbox.SendError`: write `mailbox.Full`\n \
                     --> <repl>:3:30\n";
        assert_eq!(errors.matches(error).count(), 2, "{errors}");
    }
}

// Issue #109: an error inside a function from an earlier entry was shown with
// the text of the current one. Lines are numbered from the first entry on, also
// after an entry that failed and in notes.
#[test]
fn fix_repl_error_in_an_earlier_entry() {
    let input = "fn d(x: int) -> int {\n  return 10 % x\n}\n\noops\n\
                 let zzzzzzzzzzzz = 1; show(d(0))\nshow(await pod[isolated] d(0))\n";
    for (_, errors) in repl_with_each_engine(input) {
        let shown = " --> <repl>:2:13\n  |\n2 |   return 10 % x\n  |             ^\n";
        assert_eq!(errors.matches(shown).count(), 2, "{errors}");
        assert!(
            errors.contains(" --> <repl>:4:1\n  |\n4 | oops\n"),
            "{errors}"
        );
        assert!(
            errors.contains("started at line 6 and awaited at line 6"),
            "{errors}"
        );
    }
}

// Every REPL entry was on line 1, so two calls could have the same span. A plain call must not be taken for an earlier line's method call
// and turned into an update (#44 review).
#[test]
fn fix_repl_method_call_span_reused() {
    let input = "import std.string\nvar qwert = \"  hi  \"\nvar s = \"  yo  \"\nqwert.upper()\nstring.trim(s)\ns\nstruct S { abc: fn(int) -> int }\nlet st = S { abc: (k) => k + 100 }\nvar n = 1\nshow(n.abs())\nst.abc(n)\nn\nexit\n";
    let (_, out, err) = flock_with_input(&["repl"], input);
    assert!(err.is_empty(), "stderr: {err}");
    let lines: Vec<&str> = out
        .lines()
        .map(|l| l.trim_start_matches("> ").trim())
        .filter(|l| !l.is_empty() && *l != ">" && !l.starts_with("flock "))
        .collect();
    for want in ["\"yo\"", "\"  yo  \"", "101", "1"] {
        assert!(lines.contains(&want), "expected a line {want}, got:\n{out}");
    }
    let yo = lines.iter().position(|l| *l == "\"yo\"").unwrap();
    assert_eq!(
        lines.get(yo + 1),
        Some(&"\"  yo  \""),
        "`s` changed:\n{out}"
    );
    assert_eq!(lines.last(), Some(&"1"), "`n` changed:\n{out}");
}

// At the REPL's top level, an `if` or `match` whose branches end in a
// method call updates, as in a file, instead of showing a value (#44
// re-review).
#[test]
fn fix_repl_method_update_in_if_and_match() {
    let input = "import std.string\nvar xs = [1]\nif len(xs) > 0 { xs.push(5) } else { xs.push(6) }\nif true { xs.push(3) }\nmatch Some(9) {\n  Some(v) => xs.push(v),\n  None => {}\n}\nxs\nlet n = if true { 1 } else { 2 }\nif n > 0 { \"shown\" } else { \"no\" }\n\
        if true { xs.len() } else { 0 }\nif true { \"ab\".upper() } else { \"x\" }\nmatch Some(-4) { Some(v) => v.abs(), None => 0 }\n\
        var zs = [1, 2]\nif true { zs.push(3)\n zs.len() } else { 0 }\nzs\nlet ys = [1]\nif true { ys.push(2) } else { ys }\nys\nexit\n";
    let (_, out, err) = flock_with_input(&["repl"], input);
    assert!(err.is_empty(), "stderr: {err}");
    let lines: Vec<&str> = out
        .lines()
        .map(|l| l.trim_start_matches(['>', '.', ' ']).trim())
        .filter(|l| !l.is_empty() && !l.starts_with("flock "))
        .collect();
    // Branches that end in a method call that isn't an update (it returns
    // another type, or the place can't change) show their value, as before.
    assert_eq!(
        lines,
        [
            "[1, 5, 3, 9]",
            "\"shown\"",
            "4",
            "\"AB\"",
            "4",
            "3",
            "[1, 2, 3]",
            "[1, 2]",
            "[1]"
        ],
        "stdout:\n{out}"
    );
}

// In the REPL, an `if`/`match` line ending in a method call is first
// checked as an update on a copy of the line. Lambdas in the line used to
// be shared between the copy and the kept original, so checking them
// panicked ("unshared AST") and ended the session.
#[test]
fn fix_repl_method_update_with_lambda() {
    let input = "var xs = [1, 2, 3]\nif true { xs.filter((x) => x > 1) }\nxs\n\
        if true { xs.map((x) => x * 10) } else { [0] }\nxs\n\
        match Some(1) { Some(k) => xs.map((x) => fold([x], k, (a, b) => a + b)), None => xs }\nxs\n\
        var ws = [3, 1]\nmatch Some(2) { Some(k) => ws.filter((w) => w > k), None => {} }\nws\nexit\n";
    let (_, out, err) = flock_with_input(&["repl"], input);
    assert!(err.is_empty(), "stderr: {err}");
    let lines: Vec<&str> = out
        .lines()
        .map(|l| l.trim_start_matches(['>', '.', ' ']).trim())
        .filter(|l| !l.is_empty() && !l.starts_with("flock "))
        .collect();
    // The first and last are updates. The two between can't be (a branch is a
    // plain value), so they show their value and leave `xs` as it was.
    assert_eq!(
        lines,
        ["[2, 3]", "[20, 30]", "[2, 3]", "[3, 4]", "[2, 3]", "[3]"],
        "stdout:\n{out}"
    );
}

// In the REPL, a method call on a value that can't be changed (a `let`)
// shows its result, as `push(ys, 6)` does, instead of failing as an update.
#[test]
fn fix_repl_method_call_on_let_shows_value() {
    let (_, out, err) = flock_with_input(&["repl"], "let ys = [5]\nys.push(6)\nys\nexit\n");
    assert!(err.is_empty(), "stderr: {err}");
    assert!(out.contains("[5, 6]"), "stdout: {out}");
    assert!(out.contains("[5]"), "stdout: {out}");
}

#[test]
fn unawaited_pod_failure_is_a_warning() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("flock-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("background_fail.flk");
    fs::write(
        &file,
        "fn bad() -> int { return 1 % 0 }\nlet _ = pod[thread] bad()\nshow(\"main done\")\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", file.to_str().unwrap()])
        .current_dir(root)
        .output()
        .expect("run flock");
    let _ = fs::remove_dir_all(&dir);

    // The main program succeeds; the lost error is still reported.
    assert!(out.status.success());
    assert_eq!(
        normalize(&String::from_utf8_lossy(&out.stdout)),
        "main done\n"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning: pod[thread] #1 (`bad`, started at line 2) failed and was never awaited: division by zero"),
        "stderr was: {stderr}"
    );
}

/// Run `flock` with arguments and stdin, returning (success, stdout, stderr).
fn flock_with_input(args: &[&str], stdin: &str) -> (bool, String, String) {
    flock_with_input_env(args, stdin, &[])
}

fn flock_with_input_env(
    args: &[&str],
    stdin: &str,
    env: &[(&str, &str)],
) -> (bool, String, String) {
    use std::io::Write;
    use std::process::Stdio;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(args)
        .envs(env.iter().copied())
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run flock");
    // A command that stops before reading its input (`flock repl --trace`
    // is an error at once) closes the pipe first: that isn't a failure.
    // Panicking on it made `fix_trace_only_for_run` fail now and then in CI.
    match child.stdin.take().unwrap().write_all(stdin.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => panic!("writing stdin: {e}"),
        _ => {}
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        normalize(&String::from_utf8_lossy(&out.stdout)),
        normalize(&String::from_utf8_lossy(&out.stderr)),
    )
}

/// Write a temporary program and run `flock run` on it.
fn run_temp(name: &str, src: &str, extra: &[&str]) -> (bool, String, String) {
    let dir = std::env::temp_dir().join(format!("flock-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{name}.flk"));
    fs::write(&file, src).unwrap();
    let mut args = vec!["run"];
    args.extend_from_slice(extra);
    args.push(file.to_str().unwrap());
    let r = flock_with_input(&args, "");
    let _ = fs::remove_dir_all(&dir);
    r
}

// Review #5: a pod that is awaited by another pod must not get a false
// "never awaited" warning. Only the outer pod (#2) was never awaited.
#[test]
fn fix_no_false_never_awaited_warning() {
    let src = "\
fn bad() -> int { return 1 % 0 }
fn wait_for(f: Future[int]) -> int {
  var n = 0
  for i in 0..300_000 { n = n + 1 }
  return await f
}
let b = pod[thread] bad()
let _ = pod[thread] wait_for(b)
show(\"main done\")
";
    let (ok, stdout, stderr) = run_temp("false_warning", src, &[]);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "main done\n");
    assert!(stderr.contains("pod[thread] #2"), "stderr: {stderr}");
    assert!(
        !stderr.contains("pod[thread] #1"),
        "false warning for #1: {stderr}"
    );
}

// Review #5: `--trace` must not crash the program when stderr can't be
// written (here: a full device), and `await` must not hang.
#[cfg(target_os = "linux")]
#[test]
fn fix_trace_to_broken_stderr() {
    use std::process::Stdio;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", "--trace", "examples/phase3/hello_threads.flk"])
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::from(full))
        .spawn()
        .expect("run flock");
    let start = std::time::Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if start.elapsed().as_secs() > 20 {
            let _ = child.kill();
            panic!("flock hung");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        normalize(&String::from_utf8_lossy(&out.stdout)),
        "main runs on thread 0\nhello Ada from thread 1\nhello Grace from thread 2\n"
    );
}

// Review #5: `--trace` belongs to `flock run` only; elsewhere it's an error.
#[test]
fn fix_trace_only_for_run() {
    let (ok, _, stderr) = flock_with_input(&["check", "--trace", "examples/phase2/ok.flk"], "");
    assert!(!ok);
    assert!(
        stderr.contains("`--trace` only works with `flock run`"),
        "stderr: {stderr}"
    );
    let (ok, _, stderr) = flock_with_input(&["repl", "--trace"], "exit\n");
    assert!(!ok);
    assert!(
        stderr.contains("`--trace` only works with `flock run`"),
        "stderr: {stderr}"
    );
    let (ok, stdout, _) = flock_with_input(&["run", "examples/phase0/calc.flk", "--trace"], "");
    assert!(ok);
    assert!(stdout.starts_with("7\n"));
}

// Review #4: after a runtime error in the REPL, the failed entry's names
// must not stay half-defined.
#[test]
fn fix_repl_runtime_error_rolls_back() {
    let (_, _, stderr) = flock_with_input(&["repl"], "let x = 1 % 0\nx + 1\nexit\n");
    assert!(stderr.contains("division by zero"), "stderr: {stderr}");
    assert!(stderr.contains("unknown name `x`"), "stderr: {stderr}");
    assert!(!stderr.contains("unit"), "stderr: {stderr}");
}

// `exit(code)` ends the program with exactly that code.
#[test]
fn exit_sets_the_exit_code() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", "tests/programs/exit_code.flk"])
        .current_dir(root)
        .output()
        .expect("run flock");
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(
        normalize(&String::from_utf8_lossy(&out.stdout)),
        "before exit\n"
    );
}

// The REPL sends isolated pods every entry it accepted so far (and skips
// entries that failed), so they see earlier structs, functions and constants.
#[test]
fn isolated_pods_in_the_repl() {
    let input = "\
struct P { a: int }
fn double(p: P) -> int {
  return p.a * 2
}
let bad = 1 % 0
let q = P { a: 21 }
await pod[isolated] double(q)
await pod[isolated] ((x) => x + q.a)(1)
exit
";
    let (_, stdout, stderr) = flock_with_input(&["repl"], input);
    assert!(stderr.contains("division by zero"), "stderr: {stderr}");
    assert!(stdout.contains("> 42\n"), "stdout: {stdout}");
    assert!(stdout.contains("> 22\n"), "stdout: {stdout}");
}

// Constants of earlier entries, reached in every way across entries, and
// after an entry that failed.
#[test]
fn isolated_pods_in_the_repl_get_the_globals_they_use() {
    let input = "\
let A = 5
fn get() -> int { return A }
let UNUSED = map(0..1000, (i) => i)
let bad = 1 % 0
let F = (x: int) => x + get()
let FS = [F]
fn call(x: int) -> int { return FS[0](x) }
await pod[isolated] call(1)
var g = (x: int) => call(x) * 10
await pod[isolated] g(2)
await pod[isolated] map([1], g)
exit
";
    let (_, stdout, stderr) = flock_with_input(&["repl"], input);
    assert_eq!(stderr.matches("error").count(), 1, "stderr: {stderr}");
    for line in ["> 6\n", "> 70\n", "> [60]\n"] {
        assert!(stdout.contains(line), "stdout: {stdout}");
    }
}

/// How many bytes of values each isolated pod was sent, from the lines of
/// `flock run --trace`, smallest first.
fn bytes_sent(trace: &str) -> Vec<usize> {
    let mut sent: Vec<usize> = trace
        .lines()
        .filter_map(|l| l.split_once("it is sent ")?.1.split_once(" bytes"))
        .map(|(n, _)| n.parse().unwrap())
        .collect();
    sent.sort();
    sent
}

// Every isolated pod was sent every top-level constant: with a million ints
// in one that no pod uses, a call took 15 ms instead of 1.6 ms.
#[test]
fn isolated_pods_are_sent_only_the_globals_they_use() {
    let src = "\
let BIG = map(0..1_000_000, (i) => i)
let SMALL = 3
let ALSO_BIG = (i: int) => BIG[i]
fn small(x: int) -> int { return x + SMALL }
fn nested(x: int) -> int { return await pod[isolated] small(x) }
fn big(i: int) -> int { return BIG[i] }
fn call(f: fn(int) -> int, x: int) -> int { return f(x) }
show(await pod[isolated] small(1), await pod[isolated] nested(1))
let ready_later = pod[thread] small(1)
show(await pod[isolated] small(ready_later))
";
    let (ok, stdout, trace) = run_temp("isolated-sent", src, &["--trace"]);
    assert!(ok, "{trace}");
    assert_eq!(stdout, "4 4\n7\n");
    let sent = bytes_sent(&trace);
    assert_eq!(sent.len(), 4, "{trace}");
    assert!(sent[3] < 200, "{sent:?}");

    // The first that uses it does get it. The next, in the same process,
    // already has it.
    let src =
        format!("{src}show(await pod[isolated] big(7), await pod[isolated] call(ALSO_BIG, 8))\n");
    let (ok, stdout, trace) = run_temp("isolated-sent-big", &src, &["--trace"]);
    assert!(ok, "{trace}");
    assert_eq!(stdout, "4 4\n7\n7 8\n");
    let sent = bytes_sent(&trace);
    assert_eq!(sent.len(), 6, "{trace}");
    assert!(sent[4] < 200, "{sent:?}");
    // 8 bytes an int, or 9 with `FLOCK_ARRAYS=boxed`.
    assert!((8_000_000..9_001_000).contains(&sent[5]), "{sent:?}");
}

// A typo in FLOCK_ENGINE must not quietly run the other engine.
#[test]
fn an_unknown_engine_is_an_error() {
    for (value, runs) in [("vm", true), ("tree", true), ("", true), ("TREE", false)] {
        let env = [("FLOCK_ENGINE", value)];
        let args = ["run", "tests/programs/vm_evaluation_order.flk"];
        let (ok, _, err) = flock_with_input_env(&args, "", &env);
        assert_eq!(ok, runs, "{value}: {err}");
        assert_eq!(err.contains("FLOCK_ENGINE is `TREE`"), !runs, "{err}");
    }
}

// The REPL on both engines: functions used in later entries (after they've
// been compiled), an entry that fails, lambdas in constants, and pods.
#[test]
fn repl_on_both_engines() {
    let input = "fn twice(n: int) -> int { return n * 2 }
twice(4)
let k = 10
fn plus(n: int) -> int { return twice(n) + k }
plus(1)
fn bad(xs: [int]) -> int { return xs[7] }
let broken = bad([1])
plus(2)
fn later(n: int) -> int { return plus(n) + 100 }
later(3)
let f = (x) => later(x) * k
map([1, 2], f)
var total = 0
for i in 0..4 { total = total + twice(i) }
total
await pod[thread] later(1) + await pod[isolated] later(2)
f(1)
exit
";
    let mut outputs = Vec::new();
    for engine in ["tree", "vm"] {
        let (_, out, err) = flock_with_input_env(&["repl"], input, &[("FLOCK_ENGINE", engine)]);
        assert!(err.contains("index 7 is out of bounds"), "{engine}: {err}");
        for shown in ["8", "12", "14", "116", "[1120, 1140]", "226", "1120"] {
            assert!(
                out.lines()
                    .any(|l| l.trim_start_matches("> ").trim_start_matches(". ") == shown),
                "{engine}: no {shown} in:\n{out}\n{err}"
            );
        }
        outputs.push((out, err));
    }
    assert_eq!(outputs[0], outputs[1]);
}

// A variable can still hold a lambda from an entry that failed. Its constant
// is gone, and sending the lambda to an isolated pod must not end the REPL.
#[test]
fn repl_isolated_pod_with_a_lambda_of_a_failed_entry() {
    let (ok, out, err) = flock_with_input(
        &["repl"],
        "var f = (x: int) => x
let N = 5; f = (x: int) => x + N; let bad = 1 % 0
await pod[isolated] f(1)
1 + 1
",
    );
    assert!(ok, "{out}\n{err}");
    assert!(!err.contains("out of bounds"), "{err}");
    assert!(
        out.lines().any(|l| l.trim_start_matches("> ") == "2"),
        "{out}\n{err}"
    );
}

// In the REPL, a variant declared after a function or a top-level variable
// of the same name would hide it (or be hidden), so it's an error.
#[test]
fn repl_variant_name_clashes() {
    let input = "fn Circle(x: int) -> int { return x }\n\
                 enum Shape { Circle(int), Sq }\n\
                 let Dot = 1\n\
                 enum Mark { Dot, Cross }\n\
                 exit\n";
    let (_, _, stderr) = flock_with_input(&["repl"], input);
    assert!(
        stderr.contains("variant `Circle` has the same name as a function"),
        "{stderr}"
    );
    assert!(
        stderr.contains("variant `Dot` has the same name as a top-level variable"),
        "{stderr}"
    );
}

/// Is the process with this id still running (and not just a zombie)?
fn is_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z')),
            Err(_) => false,
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
    }
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

// Review #7: if the parent program is killed, its isolated pods must stop
// too instead of running on with nobody to read their result.
#[test]
fn fix_orphaned_isolated_pod_stops() {
    use std::io::BufRead;
    use std::process::Stdio;
    let dir = std::env::temp_dir().join(format!("flock-orphan-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("orphan.flk");
    fs::write(
        &file,
        "fn spin() -> int {\n  show(pod_id())\n  var n = 0\n  while true { n = n + 1 }\n  return n\n}\nshow(await pod[isolated] spin())\n",
    )
    .unwrap();
    let mut parent = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", file.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("run flock");

    // The pod prints its own process id first (forwarded by the parent).
    let mut line = String::new();
    std::io::BufReader::new(parent.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let worker: u32 = line.trim().parse().expect("worker pid");
    assert!(is_alive(worker));

    parent.kill().unwrap();
    parent.wait().unwrap();

    let start = std::time::Instant::now();
    while is_alive(worker) && start.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let still_running = is_alive(worker);
    if still_running {
        kill_pid(worker); // don't leave it burning CPU
    }
    let _ = fs::remove_dir_all(&dir);
    assert!(
        !still_running,
        "the isolated pod kept running after its parent was killed"
    );
}

/// Run `flock` with extra environment variables; returns (success, stdout, stderr).
fn flock_env(args: &[&str], env: &[(&str, &str)]) -> (bool, String, String) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_flock"));
    cmd.args(args).current_dir(root);
    // Some Linux OpenGL drivers warn on stderr without this.
    let runtime_dir = std::env::temp_dir();
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run flock");
    (
        out.status.success(),
        normalize(&String::from_utf8_lossy(&out.stdout)),
        normalize(&String::from_utf8_lossy(&out.stderr)),
    )
}

fn gpu_available() -> bool {
    let (_, stdout, _) = flock_env(&["gpus"], &[]);
    stdout.contains("pod[gpu] uses:")
}

/// Whether the GPU tests can run here. On CI (where `CI` is set) a missing
/// GPU is a failure, so the GPU tests can't pass while testing nothing.
fn gpu_or_skip() -> bool {
    if gpu_available() {
        return true;
    }
    if std::env::var_os("CI").is_some() {
        let (_, stdout, _) = flock_env(&["gpus"], &[]);
        panic!("no usable GPU on CI, so the GPU tests can't run:\n{stdout}");
    }
    eprintln!("note: no usable GPU here, skipping (see `flock gpus`)");
    false
}

// Programs that really run on a GPU: tests/gpu/NAME.flk must print NAME.out.
// Skipped (with a note) on machines where no GPU can be used.
#[test]
fn gpu_programs() {
    run_gpu_programs(&[]);
}

// The same with arrays that store `Value`s: see `golden_programs_with_boxed_arrays`.
#[test]
fn gpu_programs_with_boxed_arrays() {
    run_gpu_programs(&[("FLOCK_ARRAYS", "boxed")]);
}

#[test]
fn gpu_programs_on_the_tree_walker() {
    run_gpu_programs(&[("FLOCK_ENGINE", "tree")]);
}

// Used GPU buffers are used again with their old data still in them. With
// NaN written over that data first, every program must print the same: each
// kernel writes its whole output, and nothing reads past an array's end.
// (`buffer_reuse.flk` uses buffers again for every kind of kernel.)
#[test]
fn gpu_programs_with_nan_in_used_buffers() {
    run_gpu_programs(&[("FLOCK_GPU_BUFFERS", "nan")]);
}

fn run_gpu_programs(env: &[(&str, &str)]) {
    if !gpu_or_skip() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut names: Vec<String> = fs::read_dir(root.join("tests/gpu"))
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            if p.extension()? == "flk" {
                Some(p.file_stem()?.to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    names.sort();
    assert!(!names.is_empty());
    for name in names {
        let (ok, stdout, stderr) = flock_env(&["run", &format!("tests/gpu/{name}.flk")], env);
        let expected =
            normalize(&fs::read_to_string(root.join(format!("tests/gpu/{name}.out"))).unwrap());
        assert!(ok, "{name} failed: {stderr}");
        assert_eq!(stdout, expected, "{name}");
    }
}

// With no usable GPU, `pod[gpu]` is an error at `await`, which `else` recovers from.
#[test]
fn gpu_unavailable_is_an_error_at_await() {
    let dir = std::env::temp_dir().join(format!("flock-nogpu-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("nogpu.flk");
    fs::write(
        &file,
        "fn double(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }\nlet a: [f32] = [1, 2]\nshow(await pod[gpu] double(a) else [])\nshow(await pod[gpu] double(a))\n",
    )
    .unwrap();
    let (ok, stdout, stderr) = flock_env(&["run", file.to_str().unwrap()], &[("FLOCK_GPU", "off")]);
    let _ = fs::remove_dir_all(&dir);
    assert!(!ok);
    assert_eq!(stdout, "[]\n");
    assert!(
        stderr.contains("no GPU available: disabled by FLOCK_GPU=off"),
        "stderr: {stderr}"
    );
    let (_, stdout, _) = flock_env(&["gpus"], &[("FLOCK_GPU", "off")]);
    assert!(
        stdout.contains("pod[gpu] can't run here: no GPU available"),
        "{stdout}"
    );
}

// A FLOCK_GPU value that matches no GPU is an error at `await` (no GPU needed).
#[test]
fn gpu_choice_that_matches_nothing_is_an_error_at_await() {
    let dir = std::env::temp_dir().join(format!("flock-gpuchoice-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("choice.flk");
    fs::write(
        &file,
        "fn double(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }\nlet a: [f32] = [1, 2]\nshow(await pod[gpu] double(a) else [])\nshow(await pod[gpu] double(a))\n",
    )
    .unwrap();
    for (value, message) in [
        ("no-such-gpu", "FLOCK_GPU=no-such-gpu matches no GPU"),
        ("99", "FLOCK_GPU=99, but there"),
    ] {
        let (ok, stdout, stderr) =
            flock_env(&["run", file.to_str().unwrap()], &[("FLOCK_GPU", value)]);
        assert!(!ok, "{value}");
        assert_eq!(stdout, "[]\n", "{value}");
        assert!(stderr.contains(message), "{value}: {stderr}");
        let (_, stdout, _) = flock_env(&["gpus"], &[("FLOCK_GPU", value)]);
        assert!(stdout.contains("pod[gpu] can't run here"), "{stdout}");
        assert!(stdout.contains(message), "{stdout}");
    }
    let _ = fs::remove_dir_all(&dir);
}

// FLOCK_GPU=<number> picks that entry of `flock gpus`, and every entry that
// can run compute shaders gives the same results.
#[test]
fn gpu_choice_by_number() {
    if !gpu_or_skip() {
        return;
    }
    let (_, listing, _) = flock_env(&["gpus"], &[]);
    let numbers: Vec<String> = listing
        .lines()
        .filter(|l| l.starts_with("  "))
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    assert!(!numbers.is_empty(), "{listing}");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let expected = normalize(&fs::read_to_string(root.join("tests/gpu/basics.out")).unwrap());
    for n in numbers {
        let (_, stdout, _) = flock_env(&["gpus"], &[("FLOCK_GPU", &n)]);
        if !stdout.contains("pod[gpu] uses:") {
            eprintln!("note: GPU entry {n} can't run compute shaders, skipping it");
            continue;
        }
        assert!(
            stdout.contains(&format!("pod[gpu] uses: #{n} ")),
            "{stdout}"
        );
        assert!(stdout.contains("<- pod[gpu]"), "{stdout}");
        let (ok, out, err) = flock_env(&["run", "tests/gpu/basics.flk"], &[("FLOCK_GPU", &n)]);
        assert!(ok, "entry {n}: {err}");
        assert_eq!(out, expected, "entry {n}");
    }
}

// Runtime errors inside a GPU pod are reported at `await`, like any pod.
#[test]
fn gpu_runtime_errors() {
    if !gpu_or_skip() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("flock-gpuerr-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("gpuerr.flk");
    fs::write(
        &file,
        "fn top(xs: [f32]) -> f32 { return reduce(xs, max) }\nfn add(a: [f32], b: [f32]) -> [f32] { return zip_with(a, b, (x, y) => x + y) }\nfn add2(a: [f32], b: [f32]) -> [f32] { return map(zip_with(map(a, (x) => x * 2.0), b, (x, y) => x + y), (x) => x - 1.0) }\nlet e: [f32] = []\nlet one: [f32] = [1]\nlet two: [f32] = [1, 2]\nshow(await pod[gpu] add(one, two) else [])\nshow(await pod[gpu] add2(one, two) else [])\nshow(await pod[gpu] top(pod[gpu] add(one, two)) else -1)\nshow(await pod[gpu] top(e))\n",
    )
    .unwrap();
    let (ok, stdout, stderr) = flock_env(&["run", file.to_str().unwrap()], &[]);
    let _ = fs::remove_dir_all(&dir);
    assert!(!ok);
    // The length check still happens when the zip_with is fused with maps.
    // ... and a pod[gpu] waiting for a failed one fails too.
    assert_eq!(stdout, "[]\n[]\n-1.0\n");
    assert!(
        stderr.contains("`reduce` of an empty array"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("inside `pod[gpu]` #5 (`top`)"),
        "stderr: {stderr}"
    );
}

// pod[gpu] results passed to other pod[gpu] calls stay on the GPU, and an
// array already on the GPU isn't uploaded again (see `--trace`).
#[test]
fn gpu_data_stays_on_the_gpu() {
    if !gpu_or_skip() {
        return;
    }
    let (ok, _, stderr) = flock_env(&["run", "--trace", "tests/gpu/chaining.flk"], &[]);
    assert!(ok, "{stderr}");
    let submitted: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("submitted to the GPU"))
        .collect();
    assert!(submitted.len() >= 6, "{stderr}");
    // `xs` is uploaded once, by the first pod; every later use finds it.
    let uploads = submitted
        .iter()
        .filter(|l| !l.contains(": 0 array(s) uploaded"))
        .count();
    assert_eq!(uploads, 1, "{stderr}");
    assert!(submitted[0].contains("1 array(s) uploaded"), "{stderr}");
    // `total(a)` gets `a` straight from the GPU; `shift(xs, s)` too for `s`.
    assert!(
        submitted[1].contains("1 result(s) of earlier pod[gpu]s used on the GPU"),
        "{stderr}"
    );
    assert!(
        submitted[2].contains("1 already on the GPU, 1 result(s)"),
        "{stderr}"
    );
    // The loop's steps chain two results each (`step(w, w)`).
    assert!(
        submitted.iter().any(|l| l.contains("2 result(s)")),
        "{stderr}"
    );
    // `total(r)`, with `r` awaited from an earlier pod[gpu], finds it on the GPU.
    assert!(
        submitted
            .last()
            .unwrap()
            .contains("0 array(s) uploaded, 1 already on the GPU, 0 result(s)"),
        "{stderr}"
    );
}

// `flock bench` runs the program once per placement and compares.
#[test]
fn bench_command() {
    let (ok, stdout, stderr) = flock_env(&["bench", "tests/bench/small.flk"], &[]);
    assert!(ok, "{stderr}");
    let header = stdout.lines().nth(2).unwrap();
    for col in ["as written", "inline", "thread", "isolated", "gpu"] {
        assert!(header.contains(col), "{stdout}");
    }
    assert!(
        stdout.lines().any(|l| l.starts_with("whole program")),
        "{stdout}"
    );
    assert!(stdout.lines().any(|l| l.starts_with("scale")), "{stdout}");
    assert!(stdout.lines().any(|l| l.starts_with("count")), "{stdout}");
    let output = stdout.lines().find(|l| l.starts_with("output")).unwrap();
    if gpu_available() {
        // Every run printed the same thing, and `count` can't go to the GPU.
        assert_eq!(
            output.split_whitespace().collect::<Vec<_>>(),
            ["output", "-", "same", "same", "same", "same"],
            "{stdout}"
        );
        assert!(
            stdout.contains("* gpu: `count` ran as written: pod[gpu] functions take `f32` and `[f32]` parameters"),
            "{stdout}"
        );
    }
    // A lambda run in a pod isn't mistaken for the first named function.
    if gpu_available() {
        let (ok, stdout, stderr) = flock_env(&["bench", "tests/bench/lambda.flk"], &[]);
        assert!(ok, "{stderr}");
        let output = stdout.lines().find(|l| l.starts_with("output")).unwrap();
        assert_eq!(
            output.split_whitespace().collect::<Vec<_>>(),
            ["output", "-", "same", "same", "same", "same"],
            "{stdout}"
        );
        assert!(
            stdout.contains("* gpu: `a lambda` ran as written"),
            "{stdout}"
        );
    }
    // Without a GPU, that column is skipped and the others still run.
    let (ok, stdout, _) = flock_env(&["bench", "tests/bench/small.flk"], &[("FLOCK_GPU", "off")]);
    assert!(ok);
    let output = stdout.lines().find(|l| l.starts_with("output")).unwrap();
    assert_eq!(
        output.split_whitespace().collect::<Vec<_>>(),
        // `as written` fails at the pod[gpu]'s await; the others don't use the GPU.
        ["output", "failed", "-", "same", "same", "-"],
        "{stdout}"
    );
    assert!(
        stdout.contains("* gpu: no GPU available: disabled by FLOCK_GPU=off"),
        "{stdout}"
    );
}

// The Phase 9 demo: three pods share the words, so the order varies.
#[test]
fn mailbox_pipeline_example() {
    let (ok, stdout, stderr) = flock_env(&["run", "examples/phase9/pipeline.flk"], &[]);
    assert!(ok, "{stderr}");
    let mut lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.split_off(9),
        [
            "9 words, 40 letters",
            "the answer is 42, and frames were drawn meanwhile: true"
        ]
    );
    lines.sort_unstable();
    let words = "a: 1|birds: 5|evening: 7|feather: 7|flock: 5|in: 2|of: 2|the: 3|together: 8";
    assert_eq!(lines.join("|"), words);
}

#[test]
fn shared_value_examples() {
    let (ok, stdout, stderr) = flock_env(&["run", "examples/phase9/counter.flk"], &[]);
    assert!(ok, "{stderr}");
    assert_eq!(
        stdout,
        "Stats { visits: 8000, pages: {\"about\": 4000, \"home\": 4000} }\ntwo ids, and they differ: true\n"
    );
    let (ok, _, stderr) = flock_env(&["check", "examples/phase9/bad_shared.flk"], &[]);
    assert!(!ok);
    assert!(
        stderr.contains("a `Shared` can't be sent to an isolated pod"),
        "{stderr}"
    );
}

// Futures of `pod[gpu]`s go through a mailbox, and their data stays on the GPU.
#[test]
fn gpu_results_through_a_mailbox_stay_on_the_gpu() {
    if !gpu_or_skip() {
        return;
    }
    let program = ["run", "--trace", "examples/phase9/gpu_pipeline.flk"];
    let (ok, stdout, stderr) = flock_env(&program, &[]);
    assert!(ok, "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 8);
    assert_eq!((lines[0], lines[7]), ("1.0 1.5 100000", "4.5 5.0 100000"));
    let count = |what: &str| stderr.lines().filter(|l| l.contains(what)).count();
    // The first stage uploads each frame, the second one uploads nothing.
    assert_eq!(count(": 1 array(s) uploaded, 0 already"), 8, "{stderr}");
    let second = ": 0 array(s) uploaded, 0 already on the GPU, 1 result(s)";
    assert_eq!(count(second), 8, "{stderr}");
}

// A reader run as a plain call would wait for a sender that hasn't started,
// so that column fails instead of hanging.
#[test]
fn bench_with_a_mailbox() {
    let bench = ["bench", "tests/bench/mailbox.flk"];
    let (ok, stdout, stderr) = flock_env(&bench, &[("FLOCK_GPU", "off")]);
    assert!(ok, "{stderr}");
    let output = stdout.lines().find(|l| l.starts_with("output")).unwrap();
    assert_eq!(
        output.split_whitespace().collect::<Vec<_>>(),
        ["output", "-", "failed", "same", "same", "-"],
        "{stdout}"
    );
    assert!(
        stdout.contains("a program with a mailbox needs pods that run at the same time"),
        "{stdout}"
    );
}

// The Phase 6 demo: GPU -> isolated -> thread, where the isolated detector
// crashes on some frames and only those frames are lost.
#[test]
fn pipeline_demo_loses_only_crashed_frames() {
    if !gpu_or_skip() {
        return;
    }
    let (ok, stdout, stderr) = flock_env(&["run", "examples/phase6/pipeline.flk"], &[]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.contains("frame 6: lost (the detector crashed)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("frame 13: lost (the detector crashed)"),
        "{stdout}"
    );
    assert!(stdout.contains("frame 7: 200 spikes"), "{stdout}");
    assert!(
        stdout.contains("14 frames, 2 lost, 2403 spikes"),
        "{stdout}"
    );
}

// Every example checks, except the ones that show an error on purpose.
#[test]
fn examples_check() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let on_purpose = [
        "bad.flk",
        "type_err.flk",
        "unused.flk",
        "bad_gpu.flk",
        "bad_effect.flk",
        "bad_shared.flk",
    ];
    for dir in fs::read_dir(&root).unwrap() {
        for f in fs::read_dir(dir.unwrap().path()).unwrap() {
            let path = f.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if !name.ends_with(".flk") || on_purpose.contains(&name.as_str()) {
                continue;
            }
            let (ok, _, stderr) = flock_env(&["check", path.to_str().unwrap()], &[]);
            assert!(ok, "{name}: {stderr}");
        }
    }
}

/// The "as written" time of `name` in a `flock bench` report, in ms.
fn bench_ms(report: &str, name: &str) -> f64 {
    let row = report
        .lines()
        .find(|l| l.split_whitespace().next() == Some(name))
        .unwrap_or_else(|| panic!("no row for {name}:\n{report}"));
    row.split_whitespace().nth(1).unwrap().parse().unwrap()
}

// `flock bench` times a pod from when its future arguments are ready, and
// doesn't count a pod[gpu]'s submission twice.
#[test]
fn bench_doesnt_count_waiting_for_arguments() {
    let (ok, stdout, stderr) = flock_env(&["bench", "tests/bench/waiting.flk"], &[]);
    assert!(ok, "{stderr}");
    let (slow, inc) = (bench_ms(&stdout, "slow"), bench_ms(&stdout, "inc"));
    assert!(inc < slow / 4.0, "inc {inc} ms, slow {slow} ms:\n{stdout}");
    if gpu_available() {
        let (make, total) = (bench_ms(&stdout, "make"), bench_ms(&stdout, "total"));
        assert!(
            total < make / 2.0,
            "total {total} ms, make {make} ms:\n{stdout}"
        );
    }
}

// `flock gpu-plan` shows how a GPU function is split into kernels (no GPU needed).
#[test]
fn gpu_plan_command() {
    let (ok, stdout, _) = flock_env(&["gpu-plan", "tests/gpu/softmax.flk"], &[]);
    assert!(ok);
    assert!(
        stdout
            .contains("pod[gpu] softmax: 1 array parameter(s), 0 scalar parameter(s), 4 kernel(s)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("kernel 1: reduce max of a0 -> r0"),
        "{stdout}"
    );
    assert!(stdout.contains("kernel 4: map (a1) -> a2"), "{stdout}");
    // Fusion: map∘map, zip_with fed by maps, and map→reduce are one kernel each;
    // an array used twice is not fused.
    let (ok, stdout, _) = flock_env(&["gpu-plan", "tests/gpu/fusion.flk"], &[]);
    assert!(ok);
    for (name, kernels) in [
        ("chain", 1),
        ("mixed", 1),
        ("norm", 1),
        ("dot_mean", 1),
        ("twice", 3),
        ("unused", 1),
        ("same_input", 1),
        ("wide", 2),
    ] {
        let s = if kernels == 1 { "" } else { "s" };
        assert!(
            stdout.contains(&format!("pod[gpu] {name}:")) && stdout.contains(&format!("{name}: ")),
            "{stdout}"
        );
        let line = stdout
            .lines()
            .find(|l| l.starts_with(&format!("pod[gpu] {name}:")))
            .unwrap();
        assert!(
            line.ends_with(&format!("{kernels} kernel(s)")),
            "{line} ({s})"
        );
    }
    assert!(
        stdout.contains("kernel 1: map (a0) -> a3 (lines 6, 7, 8, fused into one kernel)"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "kernel 1: map (a0) and reduce sum -> r0 (lines 20, 21, fused into one kernel)"
        ),
        "{stdout}"
    );
    // No fused kernel reads more than 6 arrays (+ output + scalars = 8).
    for line in stdout
        .lines()
        .filter(|l| l.contains("kernel ") && l.contains("map ("))
    {
        let inputs = line
            .split("map (")
            .nth(1)
            .unwrap()
            .split(')')
            .next()
            .unwrap();
        assert!(inputs.split(", ").count() <= 6, "{line}");
    }
    let (ok, stdout, _) = flock_env(&["gpu-plan", "--wgsl", "tests/gpu/softmax.flk"], &[]);
    assert!(ok);
    assert!(stdout.contains("@compute @workgroup_size(256)"), "{stdout}");
}

// Issue #40: functions that pod[gpu] code calls become WGSL functions; the
// plan names them and the kernels call them.
#[test]
fn gpu_plan_shows_helper_functions() {
    let (ok, stdout, stderr) = flock_env(&["gpu-plan", "--wgsl", "tests/gpu/helpers.flk"], &[]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.contains("pod[gpu] total: 1 array parameter(s), 1 scalar parameter(s), 1 kernel(s)\n  calls: positive, relu, scale (each one a GPU function)"),
        "{stdout}"
    );
    // `map(xs, relu)` calls the function directly.
    assert!(stdout.contains("fn fk_h0(a0: f32) -> f32 {"), "{stdout}");
    assert!(stdout.contains("fk_out[i] = fk_h0(e0);"), "{stdout}");
    // A helper returning bool, and one calling another.
    assert!(stdout.contains("fn fk_h0(a0: f32) -> bool {"), "{stdout}");
    assert!(
        stdout.contains("fn fk_h2(a0: f32, a1: f32) -> f32 {\n  return (fk_h1(a0) * a1);"),
        "{stdout}"
    );
    // A helper used by two fused maps is one function.
    let fused = stdout.split("pod[gpu] fused:").nth(1).unwrap();
    let fused = fused.split("pod[gpu] ").next().unwrap();
    assert!(fused.contains("calls: relu, scale"), "{fused}");
    assert_eq!(fused.matches("\n// relu\n").count(), 1, "{fused}");
}

// Issue #40 and rule 7: with no GPU, `else` runs the same function on the
// CPU, calling the same helpers, and prints the same as with a GPU.
#[test]
fn gpu_helper_fns_without_a_gpu() {
    let (ok, stdout, stderr) = flock_env(
        &["run", "tests/programs/gpu_helper_fns.flk"],
        &[("FLOCK_GPU", "off")],
    );
    assert!(ok, "{stderr}");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let expected =
        normalize(&fs::read_to_string(root.join("tests/programs/gpu_helper_fns.out")).unwrap());
    assert_eq!(stdout, expected);
}

// `flock test`: the standard library's own tests pass.
#[test]
fn std_library_tests_pass() {
    let (ok, out, err) = flock_with_input(&["test", "tests/std/"], "");
    assert!(ok, "flock test tests/std/ failed:\n{out}{err}");
    assert!(out.contains(" passed, 0 failed"), "{out}");
}

// `flock test`: a failing test is reported with its name and the error,
// and the exit code says so.
#[test]
fn flock_test_reports_failures() {
    let dir = std::env::temp_dir().join(format!("flock-tests-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("t.flk");
    fs::write(
        &file,
        "fn test_good() { assert_eq(1 + 1, 2) }\n\
         fn test_bad() { assert_eq([1, 2], [1, 3]) }\n\
         fn helper() { assert(false) }\n\
         fn main() { assert(false) }\n",
    )
    .unwrap();
    let (ok, out, _) = flock_with_input(&["test", file.to_str().unwrap()], "");
    let _ = fs::remove_dir_all(&dir);
    assert!(!ok, "a failing test must fail the run:\n{out}");
    assert!(out.contains("  ok    test_good"), "{out}");
    assert!(out.contains("  FAIL  test_bad (line 2)"), "{out}");
    assert!(
        out.contains("assertion failed: [1, 2] is not equal to [1, 3]"),
        "{out}"
    );
    // `main` and functions not named `test_*` aren't run.
    assert!(out.contains("1 passed, 1 failed"), "{out}");
}

// `flock test <path> <name>` and `--filter <name>` run only the tests whose
// name contains <name>, report the rest as skipped, and fail when nothing
// matched (so a typo doesn't pass silently).
#[test]
fn flock_test_filter() {
    let dir = std::env::temp_dir().join(format!("flock-test-filter-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("bank_test.flk"),
        "fn test_deposit() { assert_eq(1 + 1, 2) }\n\
         fn test_deposit_twice() { assert_eq(2 + 2, 4) }\n\
         fn test_withdraw() { assert(false) }\n",
    )
    .unwrap();
    fs::write(
        dir.join("other_test.flk"),
        "fn test_other() { assert(false) }\n",
    )
    .unwrap();
    let file = dir.join("bank_test.flk");
    let file = file.to_str().unwrap();
    let folder = dir.to_str().unwrap();

    // A second word after the file.
    let (ok, out, err) = flock_with_input(&["test", file, "deposit"], "");
    assert!(ok, "{out}{err}");
    assert!(out.contains("  ok    test_deposit\n"), "{out}");
    assert!(out.contains("  ok    test_deposit_twice\n"), "{out}");
    assert!(!out.contains("test_withdraw"), "{out}");
    assert!(out.ends_with("2 passed, 0 failed, 1 skipped\n"), "{out}");

    // `--filter` on a folder, before or after the path; a file with no
    // matching test isn't listed.
    for args in [
        ["test", "--filter", "deposit_twice", folder],
        ["test", folder, "--filter", "deposit_twice"],
    ] {
        let (ok, out, err) = flock_with_input(&args, "");
        assert!(ok, "{args:?}: {out}{err}");
        assert!(out.contains("  ok    test_deposit_twice\n"), "{out}");
        assert!(!out.contains("other_test.flk"), "{out}");
        assert!(out.ends_with("1 passed, 0 failed, 3 skipped\n"), "{out}");
    }
    let (ok, out, _) = flock_with_input(&["test", folder, "--filter=withdraw"], "");
    assert!(!ok, "a failing test still fails the run:\n{out}");
    assert!(out.contains("  FAIL  test_withdraw (line 3)"), "{out}");
    assert!(out.ends_with("0 passed, 1 failed, 3 skipped\n"), "{out}");

    // Nothing matched: an error, not a silent pass.
    let (ok, out, err) = flock_with_input(&["test", folder, "depsoit"], "");
    assert!(!ok, "{out}{err}");
    assert!(out.ends_with("0 passed, 0 failed, 4 skipped\n"), "{out}");
    assert!(
        err.contains("error: no test name contains `depsoit`"),
        "{err}"
    );

    // Bad arguments are reported, not read as a path.
    let (ok, _, err) = flock_with_input(&["test", folder, "--filter"], "");
    assert!(!ok);
    assert!(err.contains("`--filter` needs a name"), "{err}");
    let (ok, _, err) = flock_with_input(&["test", folder, "a", "b"], "");
    assert!(!ok);
    assert!(err.contains("`flock test` takes one name filter"), "{err}");
    let (ok, _, err) = flock_with_input(&["test", folder, "--filtr", "a"], "");
    assert!(!ok);
    assert!(err.contains("unknown option `--filtr`"), "{err}");
    let _ = fs::remove_dir_all(&dir);
}

// `flock run file.flk a b`: the words after the file are `env.args()`.
#[test]
fn program_arguments() {
    let (ok, out, err) = run_temp("args", "import std.env\nshow(env.args())\n", &[]);
    assert!(ok, "{err}");
    assert_eq!(out, "[]\n");
    let dir = std::env::temp_dir().join(format!("flock-args2-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.flk");
    fs::write(&file, "import std.env\nshow(env.args())\n").unwrap();
    let (ok, out, err) = flock_with_input(&["run", file.to_str().unwrap(), "x", "y z"], "");
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "[\"x\", \"y z\"]\n");
}

// `io.read_line` reads standard input line by line, and gives None at the end.
#[test]
fn read_line_from_stdin() {
    let dir = std::env::temp_dir().join(format!("flock-stdin-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("r.flk");
    fs::write(
        &file,
        "import std.io\nio.print(\"name? \")\nshow(io.read_line(), io.read_line(), io.read_line())\n",
    )
    .unwrap();
    let (ok, out, err) = flock_with_input(&["run", file.to_str().unwrap()], "Ada\r\nBob\n");
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "name? Some(\"Ada\") Some(\"Bob\") None\n");
}

// Imports are paths from the project root (the folder with `flock.mod`), like
// Go: the same program gives the same result from the root or a subfolder,
// and from any working directory.
#[test]
fn imports_start_at_the_project_root() {
    let want = "5.0\n10.0\n";
    for file in [
        "tests/projects/game/main.flk",
        "tests/projects/game/app/main.flk",
    ] {
        let (ok, out, err) = flock_with_input(&["run", file], "");
        assert!(ok, "{file}: {err}");
        assert_eq!(out, want, "{file}");
    }
    // Run from inside the project, with a path relative to there.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", "main.flk"])
        .current_dir(root.join("tests/projects/game/app"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(normalize(&String::from_utf8_lossy(&out.stdout)), want);
}

/// Runs `flock` with `args` in `dir`, killing it after `secs` seconds.
/// Returns (finished in time, success, stdout, stderr).
fn flock_timed(args: &[&str], dir: &Path, secs: u64) -> (bool, bool, String, String) {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run flock");
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().expect("wait") {
            break Some(s);
        }
        if start.elapsed().as_secs() >= secs {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let (mut out, mut err) = (String::new(), String::new());
    let _ = child.stdout.take().unwrap().read_to_string(&mut out);
    let _ = child.stderr.take().unwrap().read_to_string(&mut err);
    (
        status.is_some(),
        status.is_some_and(|s| s.success()),
        normalize(&out),
        normalize(&err),
    )
}

/// A fresh temporary folder for one test.
fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("flock-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

// QA on #22: `io.read_line()` in `pod[isolated]` hung forever: the worker's
// stdin is the pipe its request came in on. It's an error at the call now.
#[test]
fn fix_isolated_read_line_doesnt_hang() {
    let dir = temp_dir("isoread");
    fs::write(
        dir.join("r.flk"),
        "import std.io\nfn ask() -> Option[str] { return io.read_line() }\nshow(await pod[isolated] ask())\n",
    )
    .unwrap();
    let (done, ok, out, err) = flock_timed(&["run", "r.flk"], &dir, 20);
    let _ = fs::remove_dir_all(&dir);
    assert!(done, "it hung:\n{out}{err}");
    assert!(!ok, "{out}");
    assert!(
        err.contains("an isolated pod has no input to read"),
        "{err}"
    );
}

// QA on #22: `flock run tool.flk --trace x` removed `--trace` from the
// program's arguments and turned tracing on. Only before the file is it
// flock's option.
#[test]
fn fix_trace_after_file_is_the_programs() {
    let dir = temp_dir("tracearg");
    fs::write(
        dir.join("a.flk"),
        "import std.env\nfn one() -> int { return 1 }\nshow(env.args(), await pod[thread] one())\n",
    )
    .unwrap();
    let (_, ok, out, err) = flock_timed(&["run", "a.flk", "--trace", "x"], &dir, 30);
    assert!(ok, "{err}");
    assert_eq!(out, "[\"--trace\", \"x\"] 1\n");
    assert!(!err.contains("pod #"), "traced:\n{err}");
    // Before the file it's still flock's.
    let (_, ok, out, err) = flock_timed(&["run", "--trace", "a.flk", "y"], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "[\"y\"] 1\n");
    assert!(err.contains("pod #"), "not traced:\n{err}");
}

// QA on #22: `env.args()` was `[]` inside `pod[isolated]`.
#[test]
fn fix_isolated_pod_sees_args() {
    let dir = temp_dir("isoargs");
    fs::write(
        dir.join("p.flk"),
        "import std.env\nfn args() -> [str] { return env.args() }\nshow(await pod[isolated] args(), env.args())\n",
    )
    .unwrap();
    let (_, ok, out, err) = flock_timed(&["run", "p.flk", "a", "b"], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "[\"a\", \"b\"] [\"a\", \"b\"]\n");
}

// QA on #22: an `exit()` in `flock test` ended the whole run early, with no
// summary and exit code 0. It now fails that test (or that file) only.
#[test]
fn fix_exit_in_flock_test() {
    let dir = temp_dir("testexit");
    fs::write(
        dir.join("a_top.flk"),
        "exit(0)\nfn test_never() { assert(true) }\n",
    )
    .unwrap();
    fs::write(
        dir.join("b_test.flk"),
        "fn test_exits() { exit(0) }\nfn test_fine() { assert(true) }\n",
    )
    .unwrap();
    fs::write(dir.join("c_ok.flk"), "fn test_last() { assert(true) }\n").unwrap();
    let (done, ok, out, err) = flock_timed(&["test", "."], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(done, "{out}{err}");
    assert!(!ok, "a run with failures must fail:\n{out}{err}");
    assert!(out.contains("  FAIL  test_exits"), "{out}");
    assert!(
        out.contains("`exit(0)` was called while testing"),
        "{out}{err}"
    );
    assert!(out.contains("  ok    test_fine"), "{out}");
    assert!(out.contains("  ok    test_last"), "{out}");
    assert_eq!(out.lines().last(), Some("2 passed, 2 failed"), "{out}");
}

// QA on #22: `flock test` followed symlinked folders (`loop -> ..` recursed
// until the stack overflowed) and ignored folders it couldn't read.
#[cfg(unix)]
#[test]
fn fix_flock_test_folder_errors() {
    let dir = temp_dir("testloop");
    fs::create_dir_all(dir.join("t")).unwrap();
    fs::write(dir.join("t/a.flk"), "fn test_a() { assert(true) }\n").unwrap();
    std::os::unix::fs::symlink("..", dir.join("t/loop")).unwrap();
    let (done, ok, out, err) = flock_timed(&["test", "t"], &dir, 30);
    assert!(done && ok, "{out}{err}");
    // Exactly once: following the link found the same file again and again.
    assert_eq!(out.lines().last(), Some("1 passed, 0 failed"), "{out}");
    // A folder it can't read is an error (exit code 2), not "0 passed".
    // (Root can read anything, so this part needs another user.)
    let root = Command::new("id")
        .arg("-u")
        .output()
        .map(|o| o.stdout == b"0\n")
        .unwrap_or(true);
    if !root {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir.join("secret")).unwrap();
        fs::set_permissions(dir.join("secret"), fs::Permissions::from_mode(0o000)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_flock"))
            .args(["test", "secret"])
            .current_dir(&dir)
            .output()
            .unwrap();
        fs::set_permissions(dir.join("secret"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

// QA on #22: `fs.remove` on a symlink to a folder failed ("Not a
// directory"): it removes the link now, and leaves the folder.
#[cfg(unix)]
#[test]
fn fix_fs_remove_dir_symlink() {
    let dir = temp_dir("rmlink");
    fs::create_dir_all(dir.join("real")).unwrap();
    std::os::unix::fs::symlink("real", dir.join("link")).unwrap();
    fs::write(
        dir.join("r.flk"),
        "import std.fs\nshow(fs.remove(\"link\"), fs.exists(\"link\"), fs.exists(\"real\"))\n",
    )
    .unwrap();
    let (_, ok, out, err) = flock_timed(&["run", "r.flk"], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "Ok(()) false true\n");
}

/// Writes `files` (path → text) under a fresh project folder with a
/// `flock.mod`, and returns the folder.
fn project(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = temp_dir(name);
    fs::write(dir.join("flock.mod"), "").unwrap();
    for (path, text) in files {
        let p = dir.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    dir
}

// QA on #23: a project module named like a std module (`list`) got the
// same prefix as `std.list`, so each hid the other: "module list has no
// chunks" inside std/pods.flk, or a false circle error. The standard
// library's prefixes now start with `std.`.
#[test]
fn fix_project_module_named_like_std() {
    let dir = project(
        "stdnames",
        &[
            (
                "list.flk",
                "import std.list\npub fn hello(xs: [int]) -> int { return list.sum(xs) }\n",
            ),
            (
                "main.flk",
                "import \"list\"\nimport std.pods\nimport std.list as sl\nshow(list.hello([1, 2]), pods.pmap([1, 2], (x) => x * 10), sl.sum([3]))\n",
            ),
            (
                "swapped.flk",
                "import std.pods\nimport \"list\"\nshow(list.hello([4]), len(pods.pmap([1], (x) => x)))\n",
            ),
        ],
    );
    let (_, ok, out, err) = flock_timed(&["run", "main.flk"], &dir, 60);
    assert!(ok, "{err}");
    assert_eq!(out, "3 [10, 20] 3\n");
    let (_, ok, out, err) = flock_timed(&["run", "swapped.flk"], &dir, 60);
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "4 1\n");
}

// QA on #23: a folder module failed because of an entry that isn't a real
// `.flk` file: an editor's dangling `.#a.flk` lock link, or a folder named
// `x.flk`.
#[cfg(unix)]
#[test]
fn fix_folder_module_skips_odd_entries() {
    let dir = project(
        "oddentries",
        &[
            ("geo/a.flk", "pub fn one() -> int { return 1 }\n"),
            ("geo/x.flk/readme.txt", "not a module file\n"),
            ("main.flk", "import \"geo\"\nshow(geo.one())\n"),
        ],
    );
    std::os::unix::fs::symlink("user@host.1234", dir.join("geo/.#a.flk")).unwrap();
    let (_, ok, out, err) = flock_timed(&["run", "main.flk"], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "1\n");
}

// QA on #23: `import "app"` from app/main.flk pulled in main.flk itself
// and gave a misleading circle error; and `import "geometry"` with
// `import "geometry/point"` loaded point.flk twice, as two modules.
#[test]
fn fix_folder_module_self_and_double_import() {
    let dir = project(
        "selfimport",
        &[
            ("app/main.flk", "import \"app\"\nshow(1)\n"),
            ("app/util.flk", "pub fn two() -> int { return 2 }\n"),
            (
                "geometry/point.flk",
                "show(\"loaded\")\npub fn p() -> int { return 3 }\n",
            ),
            ("geometry/line.flk", "pub fn l() -> int { return 4 }\n"),
            (
                "both.flk",
                "import \"geometry\"\nimport \"geometry/point\"\nshow(geometry.p())\n",
            ),
        ],
    );
    let (_, ok, _, err) = flock_timed(&["run", "app/main.flk"], &dir, 30);
    assert!(!ok);
    assert!(
        err.contains("is the folder this program's own file is in (app/main.flk)"),
        "{err}"
    );
    let (_, ok, out, err) = flock_timed(&["run", "both.flk"], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(!ok, "{out}");
    assert!(
        err.contains("geometry/point.flk is already part of module \"geometry\""),
        "{err}"
    );
}

// QA on #23: the search for `flock.mod` walked up `a/../b` through `a`, so
// an `a/flock.mod` became the root of a program in `b`.
#[test]
fn fix_project_root_normalizes_path() {
    let dir = temp_dir("rootdots");
    fs::create_dir_all(dir.join("a")).unwrap();
    fs::create_dir_all(dir.join("b")).unwrap();
    fs::write(dir.join("a/flock.mod"), "").unwrap();
    fs::write(dir.join("b/util.flk"), "pub fn n() -> int { return 7 }\n").unwrap();
    fs::write(dir.join("b/main.flk"), "import \"util\"\nshow(util.n())\n").unwrap();
    let (_, ok, out, err) = flock_timed(&["run", "a/../b/main.flk"], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(ok, "{err}");
    assert_eq!(out, "7\n");
}

// QA re-review of #23: the double-import check compared paths, so a folder
// reached through a symlink (`lnk/geo2 -> ../geo`) loaded the same files as
// a second module. It compares the files' real paths now.
#[cfg(unix)]
#[test]
fn fix_folder_module_through_symlink() {
    let dir = project(
        "symlinkmod",
        &[
            (
                "geo/a.flk",
                "show(\"loaded\")\npub fn one() -> int { return 1 }\n",
            ),
            (
                "main.flk",
                "import \"geo\"\nimport \"lnk/geo2\"\nshow(geo.one(), geo2.one())\n",
            ),
        ],
    );
    fs::create_dir_all(dir.join("lnk")).unwrap();
    std::os::unix::fs::symlink("../geo", dir.join("lnk/geo2")).unwrap();
    let (_, ok, out, err) = flock_timed(&["run", "main.flk"], &dir, 30);
    let _ = fs::remove_dir_all(&dir);
    assert!(!ok, "loaded twice:\n{out}");
    assert!(
        err.contains(
            "lnk/geo2/a.flk (the same file as geo/a.flk) is already part of module \"geo\""
        ),
        "{err}"
    );
}

// ---------- isolated pods' processes are used again ----------

/// `flock run` on `src`, which must succeed: the lines it printed.
fn lines_of(name: &str, src: &str) -> Vec<String> {
    let (ok, stdout, stderr) = run_temp(name, src, &[]);
    assert!(ok, "{stderr}");
    stdout.lines().map(String::from).collect()
}

// Each call started a process of its own.
#[test]
fn isolated_pods_reuse_a_process() {
    let pids = lines_of(
        "warm-many",
        "import std.list
fn id(x: int) -> int { return pod_id() }
for i in 0..1000 { show(await pod[isolated] id(i)) }
",
    );
    assert_eq!(pids.len(), 1000);
    assert!(pids.iter().all(|p| *p == pids[0]), "{pids:?}");

    // Also started inside an isolated pod.
    let pids = lines_of(
        "warm-nested",
        "fn id(x: int) -> int { return pod_id() }
fn outer() -> [int] { return map([1, 2, 3], (x) => await pod[isolated] id(x)) }
let ids = await pod[isolated] outer()
show(ids[0] == ids[1], ids[1] == ids[2], ids[0] == pod_id())
",
    );
    assert_eq!(pids, ["true true false"]);
}

// An error of the call leaves the process usable. One that ended doesn't
// get another call, and the error is the same as for a new process.
#[test]
fn isolated_pod_after_a_failed_one() {
    let src = "\
fn id() -> int { return pod_id() }
fn bad(x: int) -> int { return x % 0 }
fn quit(x: int) -> int { exit(x)
return 0 }
fn deep(n: int) -> int { return deep(n + 1) }
let first = await pod[isolated] id()
show(await pod[isolated] bad(1) else 0 - 1, await pod[isolated] deep(1) else 0 - 1)
show(first == await pod[isolated] id())
show(await pod[isolated] quit(3) else 0 - 2)
let second = await pod[isolated] id()
show(first == second, second == await pod[isolated] id())
show(await pod[isolated] quit(3))
";
    let (ok, stdout, stderr) = run_temp("warm-errors", src, &[]);
    assert!(!ok);
    assert_eq!(stdout, "-1 -1\ntrue\n-2\nfalse true\n");
    assert!(
        stderr.contains("the isolated pod's process ended without a result: it exited with code 3"),
        "{stderr}"
    );
}

/// `flock run` on `src` with its stdin open, to do something to its
/// processes meanwhile.
struct Running {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: std::io::BufReader<std::process::ChildStdout>,
    dir: std::path::PathBuf,
}

impl Running {
    fn start(name: &str, src: &str) -> Running {
        use std::process::Stdio;
        let dir = temp_dir(name);
        let file = dir.join("main.flk");
        fs::write(&file, src).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_flock"))
            .arg("run")
            .arg(&file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Running {
            stdin: child.stdin.take(),
            stdout: std::io::BufReader::new(child.stdout.take().unwrap()),
            child,
            dir,
        }
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut self.stdout, &mut line).unwrap();
        line.trim_end().to_string()
    }

    /// Lets the program's `io.read_line()` go on.
    fn go_on(&mut self) {
        use std::io::Write;
        self.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Waits (10 s at most) until `done`.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs() < 10, "still waiting: {what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

// A process that was killed while it waited for a call doesn't fail the
// next call. One killed while a call runs does: the call isn't run twice.
#[test]
fn killed_isolated_worker() {
    let mut p = Running::start(
        "warm-killed",
        "import std.io
fn id() -> int { return pod_id() }
fn spin() -> int {
  show(\"runs in\", pod_id())
  while true { }
  return 0
}
show(await pod[isolated] id())
let _ = io.read_line()
show(await pod[isolated] id())
show(await pod[isolated] spin() else 0 - 1)
show(await pod[isolated] id())
",
    );
    let first: u32 = p.line().parse().unwrap();
    kill_pid(first);
    // (`is_alive` says yes on macOS until the program notices.)
    std::thread::sleep(std::time::Duration::from_millis(300));
    p.go_on();
    let second: u32 = p.line().parse().unwrap();
    assert_ne!(first, second);
    assert_eq!(p.line(), format!("runs in {second}"));
    kill_pid(second);
    assert_eq!(p.line(), "-1");
    let third: u32 = p.line().parse().unwrap();
    assert_ne!(second, third);
}

// Waiting processes stop when the program is killed, and when it ends.
#[test]
fn idle_isolated_workers_stop_with_the_program() {
    let src = "import std.io
fn id() -> int { return pod_id() }
show(await pod[isolated] id())
let _ = io.read_line()
";
    for kill in [true, false] {
        let mut p = Running::start("warm-orphan", src);
        let worker: u32 = p.line().parse().unwrap();
        assert!(is_alive(worker));
        if kill {
            p.child.kill().unwrap();
        } else {
            p.go_on();
        }
        p.child.wait().unwrap();
        wait_until("the waiting process stops", || !is_alive(worker));
    }
}

// Calls at the same time run at the same time: each waits for the other.
// Afterwards at most one process per core is kept, and none is left behind
// as a zombie.
#[test]
fn isolated_pods_run_at_the_same_time() {
    let dir = temp_dir("warm-meet");
    let src = format!(
        "import std.fs
import std.io
import std.time
fn meet(i: int, n: int) -> int {{
  let _ = fs.write_file(\"{dir}/\" + str(i), \"\")
  let start = clock()
  while len(filter(0..n, (k) => fs.exists(\"{dir}/\" + str(k)))) < n {{
    if clock() - start > 20.0 {{ return 0 - 1 }}
    time.sleep(0.01)
  }}
  return i
}}
show(await pod[isolated] meet(0, 1))
let pods = map(0..12, (i) => pod[isolated] meet(i, 12))
show(map(pods, (p) => await p))
let _ = io.read_line()
",
        dir = dir.to_string_lossy().replace('\\', "/")
    );
    let mut p = Running::start("warm-parallel", &src);
    assert_eq!(p.line(), "0");
    assert_eq!(p.line(), "[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]");
    #[cfg(target_os = "linux")]
    {
        let parent = p.child.id().to_string();
        let cores = std::thread::available_parallelism().unwrap().get();
        // The states of the program's child processes.
        let children = || -> Vec<String> {
            fs::read_dir("/proc")
                .unwrap()
                .filter_map(|e| fs::read_to_string(e.ok()?.path().join("stat")).ok())
                .filter_map(|stat| {
                    let mut rest = stat.rsplit_once(") ")?.1.split(' ');
                    let state = rest.next()?.to_string();
                    (rest.next()? == parent).then_some(state)
                })
                .collect()
        };
        wait_until("the extra processes end", || {
            let c = children();
            c.len() <= cores && !c.contains(&"Z".to_string())
        });
        assert!(!children().is_empty());
    }
    let _ = fs::remove_dir_all(&dir);
}

// A process isn't kept after a call with very large values.
#[test]
fn isolated_worker_ends_after_a_large_call() {
    let ids = lines_of(
        "warm-large",
        "import std.string
fn id() -> int { return pod_id() }
fn size(s: str) -> int { return len(s) }
fn make(n: int) -> str { return string.repeat(\"x\", n) }
let first = await pod[isolated] id()
show(await pod[isolated] size(make(1000000)), first == await pod[isolated] id())
show(await pod[isolated] size(make(70000000)), first == await pod[isolated] id())
let second = await pod[isolated] id()
show(len(await pod[isolated] make(70000000)), second == await pod[isolated] id())
",
    );
    assert_eq!(ids, ["1000000 true", "70000000 false", "70000000 false"]);
}

// Entries added between calls reach the process that is there already.
#[test]
fn repl_entries_reach_a_running_isolated_worker() {
    let input = "\
fn id() -> int { return pod_id() }
let first = await pod[isolated] id()
struct P { a: int }
let A = 20
fn get(p: P) -> int { return p.a + A }
await pod[isolated] get(P { a: 1 })
let A = 30
await pod[isolated] get(P { a: 2 })
fn get(p: P) -> int { return p.a + A }
await pod[isolated] get(P { a: 3 })
import std.math
await pod[isolated] ((x) => x + math.pi)(1.0)
if first == await pod[isolated] id() { show(\"same process\") }
exit
";
    let (_, stdout, stderr) = flock_with_input(&["repl"], input);
    assert_eq!(stderr, "");
    for line in [
        "> 21\n",
        "> 22\n",
        "> 33\n",
        "> 4.14159",
        "> same process\n",
    ] {
        assert!(stdout.contains(line), "{line}: {stdout}");
    }
}

// #77: an entry that failed while running gave its lambda numbers back, but
// `f` still held its lambda: the pod ran the next one, `k`, and gave 7.
#[test]
fn fix_repl_isolated_pod_after_a_failed_entry() {
    let input = "\
var f = (x: int) => x
await pod[isolated] f(1)
if true { f = (x: int) => x + 100; show(await pod[isolated] f(1)); let _ = 1 % 0 }
let k = (x: int) => x * 7
f(1)
await pod[isolated] f(1)
await pod[isolated] k(1)
let gone = [(x: int) => x, (x: int) => 1 % 0][1](1)
let C = 5
fn c(x: int) -> int { return x * C }
await pod[isolated] c(3)
await pod[isolated] f(2)
gone
let Dot = [await pod[isolated] f(3), 1 % 0]
enum Mark { Dot, Cross }
await pod[isolated] f(4)
exit
";
    let (_, stdout, stderr) = flock_with_input(&["repl"], input);
    let shown: Vec<&str> = stdout
        .lines()
        .skip(1)
        .map(|l| l.trim_start_matches(['>', ' ']))
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        shown,
        ["1", "101", "101", "101", "7", "15", "102", "104"],
        "{stderr}"
    );
    assert_eq!(stderr.matches("division by zero").count(), 3, "{stderr}");
    assert!(stderr.contains("unknown name `gone`"), "{stderr}");
}

/// What the REPL shows for `input`, on each engine: its output without the
/// prompts, and its errors.
fn repl_with_each_engine(input: &str) -> Vec<(Vec<String>, String)> {
    ["vm", "tree"]
        .map(|engine| {
            use std::io::Write;
            let mut child = Command::new(env!("CARGO_BIN_EXE_flock"))
                .arg("repl")
                .env("FLOCK_ENGINE", engine)
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
            let out = child.wait_with_output().unwrap();
            let shown = normalize(&String::from_utf8_lossy(&out.stdout))
                .lines()
                .skip(1)
                .map(|l| l.trim_start_matches(['>', ' ']).to_string())
                .filter(|l| !l.is_empty())
                .collect();
            let errors = normalize(&String::from_utf8_lossy(&out.stderr));
            (shown, errors)
        })
        .into()
}

// QA on #84: a lambda that a failed entry left in a variable names a
// constant of that entry. Its number was given to the next one, and the REPL
// panicked.
#[test]
fn fix_repl_lambda_of_a_failed_entry_keeps_its_constants() {
    let input = "\
var f = (x: int) => x
let N = 5; f = (x: int) => x + N; let bad = 1 % 0
f(1)
await pod[isolated] f(1)
1 + 1
exit
";
    for (shown, errors) in repl_with_each_engine(input) {
        assert_eq!(shown, ["6", "6", "2"], "{errors}");
    }
}

// The failed entry has changed `xs`, but what it showed about its type was
// forgotten: the array could then hold an int and a string.
#[test]
fn fix_repl_type_after_a_failed_entry() {
    let input = "\
var xs = []
xs = [1]; let z = 1 % 0
xs = push(xs, \"a\")
xs = push(xs, 2)
xs
exit
";
    for (shown, errors) in repl_with_each_engine(input) {
        assert_eq!(shown, ["[1, 2]"], "{errors}");
        assert_eq!(errors.matches("error[check]").count(), 1, "{errors}");
    }
}

// Files of an import that failed stayed in the list of files, but an
// isolated pod's process never saw them: its errors named the wrong file.
#[test]
fn fix_repl_isolated_error_after_a_failed_import() {
    let input = "\
import \"tests/programs/modules/broken\"
import \"tests/programs/modules/scope_boom\"
await pod[isolated] scope_boom.boom([1])
scope_boom.boom([1])
exit
";
    for (_, errors) in repl_with_each_engine(input) {
        assert_eq!(errors.matches("broken.flk:3:").count(), 1, "{errors}");
        assert_eq!(errors.matches("scope_boom.flk:2:").count(), 2, "{errors}");
    }
}
