//! Golden tests: every `tests/programs/NAME.flk` is run with the real
//! `flock` binary. Its stdout must equal `NAME.out`, and if `NAME.err`
//! exists, its stderr must equal that too (and the run must fail).
//!
//! To add a test: drop a `.flk` file plus its expected `.out` (and `.err`)
//! into tests/programs/.

use std::fs;
use std::path::Path;
use std::process::Command;

fn normalize(s: &str) -> String {
    s.replace("\r\n", "\n")
}

#[test]
fn golden_programs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join("tests").join("programs");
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

    let mut failures = Vec::new();
    for name in &names {
        // Use a forward-slash relative path so error messages match on every OS.
        let rel = format!("tests/programs/{name}.flk");
        let output = Command::new(env!("CARGO_BIN_EXE_flock"))
            .args(["run", &rel])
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
    }

    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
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
