//! The speed gate: each `tests/perf/NAME.flk` must print `NAME.out` within
//! the time limit on its first line (`// limit: 5s`). The limits are loose
//! (tests run as debug builds, on slow CI machines); they're there to catch
//! a fast path that turns quadratic again, not small slowdowns.

use std::fs;
use std::path::Path;
use std::process::Command;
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

#[test]
fn speed_gate() {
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
        let start = Instant::now();
        let out = Command::new(env!("CARGO_BIN_EXE_flock"))
            .arg("run")
            .arg(&path)
            .output()
            .unwrap();
        let took = start.elapsed();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        if !out.status.success() || stdout != expected.replace("\r\n", "\n") {
            failures.push(format!(
                "{name}: wrong output\n{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            ));
        } else if took > max {
            failures.push(format!("{name}: took {took:.1?}, the limit is {max:?}"));
        } else {
            eprintln!("{name}: {took:.2?} (limit {max:?})");
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
