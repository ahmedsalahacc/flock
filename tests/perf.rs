//! The speed gate: each `tests/perf/NAME.flk` must print `NAME.out` within
//! the time limit on its first line (`// limit: 5s`). The limits are loose
//! (tests run as debug builds, on slow CI machines); they're there to catch
//! a fast path that turns quadratic again, not small slowdowns.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn limit(source: &str) -> Duration {
    let first = source.lines().next().unwrap_or("");
    let secs = first
        .strip_prefix("// limit:")
        .and_then(|s| s.trim().strip_suffix('s'))
        .and_then(|s| s.trim().parse::<u64>().ok())
        .expect("the first line must be `// limit: <seconds>s`");
    Duration::from_secs(secs)
}

/// What one program did: its exit status (None if it was killed for
/// running past `max`), stdout, stderr and how long it ran.
struct Run {
    status: Option<ExitStatus>,
    stdout: String,
    stderr: String,
    took: Duration,
}

/// Runs `flock run path`, killing it once it runs longer than `max`, so a
/// program that hangs fails the test instead of hanging `cargo test`.
fn run(path: &Path, max: Duration, engine: &str) -> Run {
    let start = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_flock"))
        .arg("run")
        .arg(path)
        .env("FLOCK_ENGINE", engine)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Drain both pipes while waiting, so a full pipe can't block the child.
    let drain = |mut pipe: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).replace("\r\n", "\n")
        })
    };
    let out = drain(Box::new(child.stdout.take().unwrap()));
    let err = drain(Box::new(child.stderr.take().unwrap()));
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if start.elapsed() > max {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let took = start.elapsed();
    Run {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
        took,
    }
}

// The VM keeps values in temporaries. One left there would make in-place
// changes copy the whole array.
#[test]
fn speed_gate() {
    speed_gate_on("vm");
}

#[test]
fn speed_gate_on_the_tree_walker() {
    speed_gate_on("tree");
}

// The reason the VM exists. Both engines run on the same machine, one after
// the other, so this holds on a slow one too.
#[test]
fn the_vm_is_faster_than_the_tree_walker() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/phase8/calls.flk");
    let mut best = [[f64::MAX; 2]; 2];
    for _ in 0..3 {
        for (engine, best) in ["tree", "vm"].into_iter().zip(&mut best) {
            let r = run(&path, Duration::from_secs(60), engine);
            for (name, best) in ["fib", "loop"].into_iter().zip(best) {
                let line = r.stdout.lines().find(|l| l.starts_with(name)).unwrap();
                let ms: f64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
                *best = best.min(ms);
            }
        }
    }
    let [tree, vm] = best;
    eprintln!("fib and loop: {tree:?} ms on the tree-walker, {vm:?} ms on the VM");
    for (tree, vm) in tree.iter().zip(vm) {
        assert!(
            vm < tree * 0.75,
            "{vm} ms on the VM, {tree} ms on the tree-walker"
        );
    }
}

fn speed_gate_on(engine: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/perf");
    let mut paths: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "flk"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty());
    let mut failures = Vec::new();
    for path in paths {
        let source = fs::read_to_string(&path).unwrap();
        let max = limit(&source);
        let expected = fs::read_to_string(path.with_extension("out")).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let r = run(&path, max, engine);
        match r.status {
            None => failures.push(format!(
                "{name}: still running after the {max:?} limit, so it was stopped\n{}{}",
                r.stdout, r.stderr
            )),
            Some(status) if !status.success() || r.stdout != expected.replace("\r\n", "\n") => {
                failures.push(format!("{name}: wrong output\n{}{}", r.stdout, r.stderr))
            }
            Some(_) if r.took > max => {
                failures.push(format!("{name}: took {:.1?}, the limit is {max:?}", r.took))
            }
            Some(_) => eprintln!("{name}: {:.2?} (limit {max:?})", r.took),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// Review of PR #106: the check of what an update of a `Shared` calls went
// through the same functions again for each update.
#[test]
fn many_updates_of_shared_values_are_checked_fast() {
    let n = 3000;
    let mut source = String::from("import std.shared\nfn f0(x: int) -> int { return x }\n");
    for i in 1..n {
        source += &format!("fn f{i}(x: int) -> int {{ return f{}(x) }}\n", i - 1);
    }
    source += "fn never(s: Shared[int]) {\n";
    source += &format!("  s.update((n) => f{}(n))\n", n - 1).repeat(n);
    source += "}\nshow(1)\n";
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("many_updates.flk");
    fs::write(&path, source).unwrap();
    let r = run(&path, Duration::from_secs(15), "vm");
    assert_eq!(r.stdout, "1\n", "after {:?}: {}", r.took, r.stderr);
}

// Review of PR #12: a program that never finishes must be stopped at its
// limit, not hang `cargo test`.
#[test]
fn a_hanging_program_is_stopped_at_the_limit() {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("hangs.flk");
    fs::write(&path, "var i = 0\nwhile true { i = i + 1 }\n").unwrap();
    let r = run(&path, Duration::from_millis(500), "tree");
    assert!(r.status.is_none(), "the program should have been stopped");
    assert!(r.took < Duration::from_secs(10), "took {:?}", r.took);
}
