//! `flock bench <file>`: run a program once per placement and compare.
//!
//! Each run is a separate process (`flock __bench <mode> <file>`), so a
//! crash or `exit` in one run doesn't stop the others, and every run starts
//! cold. In each run every `pod[...]` call is made one way: inline (a plain
//! call), on a thread, in an isolated process, or on the GPU. A function
//! that can't run that way runs as written, and the report says why.

use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

use crate::ast::PodKind;
use crate::interp::BenchMode;
use crate::Session;

/// The runs, in report order: (column name, `__bench` argument).
pub const MODES: [(&str, &str); 5] = [
    ("as written", "written"),
    ("inline", "inline"),
    ("thread", "thread"),
    ("isolated", "isolated"),
    ("gpu", "gpu"),
];

fn mode(arg: &str) -> Option<BenchMode> {
    Some(match arg {
        "written" => BenchMode::AsWritten,
        "inline" => BenchMode::Inline,
        "thread" => BenchMode::Pod(PodKind::Thread),
        "isolated" => BenchMode::Pod(PodKind::Isolated),
        "gpu" => BenchMode::Pod(PodKind::Gpu),
        _ => return None,
    })
}

/// Separates the program's error output from the timings on stderr.
const MARK: &str = "\u{1}flock-bench";

/// `flock __bench <mode> <file>`: run once, then print the timings to
/// stderr (after the program's own output and errors).
pub fn run_one(mode_arg: &str, source: &str) -> std::process::ExitCode {
    let Some(mode) = mode(mode_arg) else {
        eprintln!("error: unknown bench mode `{mode_arg}`");
        return std::process::ExitCode::from(2);
    };
    let mut session = Session::new_bench(Box::new(std::io::stdout()), mode);
    let start = Instant::now();
    let result = session.run(source);
    let total = start.elapsed();
    let _ = std::io::stdout().flush();
    let ok = result.is_ok();
    if let Err(e) = result {
        eprintln!("{}", e.render("program", source));
    }
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{MARK}");
    let _ = writeln!(err, "total\t{}\t{}", ok as u8, total.as_micros());
    for (name, st) in session.bench_stats() {
        let why = st.fallback.unwrap_or_default().replace(['\t', '\n'], " ");
        let _ = writeln!(
            err,
            "fn\t{name}\t{}\t{}\t{why}",
            st.calls,
            st.time.as_micros()
        );
    }
    std::process::ExitCode::SUCCESS
}

/// One run's results.
#[derive(Debug, Default, Clone)]
pub struct Run {
    pub ok: bool,
    pub total: Duration,
    pub stdout: String,
    /// The program's error, if it failed.
    pub error: String,
    /// By function: (calls, time, why it ran as written instead).
    pub fns: BTreeMap<String, (u64, Duration, String)>,
}

/// Parse what `flock __bench` wrote.
pub fn parse_run(stdout: String, stderr: &str) -> Run {
    let mut run = Run {
        stdout,
        ..Run::default()
    };
    let Some((before, after)) = stderr.split_once(MARK) else {
        run.error = stderr.trim().to_string();
        if run.error.is_empty() {
            run.error = "the program stopped before finishing (exit or crash)".into();
        }
        return run;
    };
    run.error = before.trim().to_string();
    for line in after.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["total", ok, us] => {
                run.ok = *ok == "1";
                run.total = Duration::from_micros(us.parse().unwrap_or(0));
            }
            ["fn", name, calls, us, why] => {
                run.fns.insert(
                    name.to_string(),
                    (
                        calls.parse().unwrap_or(0),
                        Duration::from_micros(us.parse().unwrap_or(0)),
                        why.to_string(),
                    ),
                );
            }
            _ => {}
        }
    }
    run
}

/// Where two outputs first differ, for the report.
fn first_difference(a: &str, b: &str) -> String {
    let (la, lb): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    for i in 0..la.len().max(lb.len()) {
        let (x, y) = (la.get(i).copied(), lb.get(i).copied());
        if x != y {
            let show = |l: Option<&str>| match l {
                Some(l) => format!("`{l}`"),
                None => "nothing".to_string(),
            };
            let hint = if x.is_some_and(|x| x.contains("ms")) {
                " (a program that prints its own timings always differs)"
            } else {
                " (GPU f32 results can differ in the last digits)"
            };
            return format!("line {} is {} instead of {}{hint}", i + 1, show(y), show(x));
        }
    }
    "the output differs".into()
}

fn ms(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms >= 100.0 {
        format!("{ms:.0} ms")
    } else if ms >= 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.2} ms")
    }
}

/// The report: one column per run, a row for the whole program, a row per
/// function that runs in pods, and whether each run printed the same output.
/// `runs` are in [`MODES`] order; `None` means the run was skipped (`why`).
pub fn report(file: &str, runs: &[(&str, Result<Run, String>)]) -> String {
    // Outputs are compared with the first run that finished.
    let reference_at = runs
        .iter()
        .position(|(_, r)| r.as_ref().is_ok_and(|r| r.ok));
    let reference = reference_at.and_then(|i| runs[i].1.as_ref().ok());
    let mut names: Vec<String> = Vec::new();
    for (_, r) in runs {
        if let Ok(r) = r {
            for n in r.fns.keys() {
                if !names.contains(n) {
                    names.push(n.clone());
                }
            }
        }
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut header = vec![String::new()];
    header.extend(runs.iter().map(|(m, _)| m.to_string()));
    rows.push(header);
    let mut total = vec!["whole program".to_string()];
    let mut notes: Vec<String> = Vec::new();
    for (m, r) in runs {
        total.push(match r {
            Ok(r) if r.ok => ms(r.total),
            Ok(_) => "failed".into(),
            Err(why) => {
                notes.push(format!("{m}: {why}"));
                "-".into()
            }
        });
    }
    rows.push(total);
    for n in &names {
        let mut row = vec![n.clone()];
        for (m, r) in runs {
            row.push(match r {
                Ok(r) => match r.fns.get(n) {
                    Some((calls, t, why)) => {
                        if !why.is_empty() {
                            notes.push(format!("{m}: `{n}` ran as written: {why}"));
                            format!("{}*", ms(*t))
                        } else if *calls == 1 {
                            ms(*t)
                        } else {
                            format!("{} ({calls}x)", ms(*t))
                        }
                    }
                    None => "-".into(),
                },
                Err(_) => "-".into(),
            });
        }
        rows.push(row);
    }
    let mut out_row = vec!["output".to_string()];
    for (i, (m, r)) in runs.iter().enumerate() {
        out_row.push(match (r, reference) {
            (Ok(r), _) if !r.ok => {
                let first = r.error.lines().next().unwrap_or("").to_string();
                notes.push(format!("{m}: the program failed: {first}"));
                "failed".into()
            }
            (Ok(_), _) if Some(i) == reference_at => "-".into(),
            (Ok(r), Some(reference)) if r.stdout == reference.stdout => "same".into(),
            (Ok(r), Some(reference)) => {
                notes.push(format!(
                    "{m}: printed something different from `{}`: {}",
                    runs[reference_at.unwrap_or(0)].0,
                    first_difference(&reference.stdout, &r.stdout)
                ));
                "differs".into()
            }
            _ => "-".into(),
        });
    }
    rows.push(out_row);

    let cols = rows[0].len();
    let widths: Vec<usize> = (0..cols)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    let mut text = format!("flock bench {file}\n\n");
    for (i, r) in rows.iter().enumerate() {
        let mut line = String::new();
        for (c, cell) in r.iter().enumerate() {
            let pad = widths[c] - cell.chars().count();
            if c == 0 {
                line.push_str(cell);
                line.push_str(&" ".repeat(pad));
            } else {
                line.push_str("   ");
                line.push_str(&" ".repeat(pad));
                line.push_str(cell);
            }
        }
        text.push_str(line.trim_end());
        text.push('\n');
        if i == 0 {
            text.push_str(&"-".repeat(widths.iter().sum::<usize>() + 3 * (cols - 1)));
            text.push('\n');
        }
    }
    text.push_str(
        "\nEach column runs the whole program once (in its own process), with every pod[...] call made that way.\n\
         A function's time is the time spent running its calls (for the GPU: submitting the work, plus waiting for results at `await`).\n\
         In the isolated column, pods started inside an isolated pod run as written and count as part of that pod's time.\n",
    );
    let mut seen = std::collections::HashSet::new();
    notes.retain(|n| seen.insert(n.clone()));
    if !notes.is_empty() {
        text.push('\n');
        for n in notes {
            text.push_str(&format!("* {n}\n"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(total_ms: u64, out: &str, fns: &[(&str, u64, u64, &str)]) -> Run {
        Run {
            ok: true,
            total: Duration::from_millis(total_ms),
            stdout: out.into(),
            error: String::new(),
            fns: fns
                .iter()
                .map(|(n, c, t, w)| {
                    (
                        n.to_string(),
                        (*c, Duration::from_millis(*t), w.to_string()),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn parses_what_a_run_prints() {
        let r = parse_run(
            "hi\n".into(),
            &format!("{MARK}\ntotal\t1\t1500\nfn\tf\t3\t1200\t\nfn\tg\t1\t10\tno GPU here\n"),
        );
        assert!(r.ok);
        assert_eq!(r.total, Duration::from_micros(1500));
        assert_eq!(r.fns["f"], (3, Duration::from_micros(1200), String::new()));
        assert_eq!(r.fns["g"].2, "no GPU here");
        // No timings at all: the program exited or crashed.
        let r = parse_run(String::new(), "");
        assert!(!r.ok);
        assert!(r.error.contains("stopped before finishing"), "{}", r.error);
    }

    #[test]
    fn report_compares_runs() {
        let runs = vec![
            ("as written", Ok(run(100, "1\n2\n", &[("f", 2, 80, "")]))),
            ("inline", Ok(run(150, "1\n2\n", &[("f", 2, 120, "")]))),
            ("thread", Ok(run(90, "1\n3\n", &[("f", 2, 70, "")]))),
            (
                "gpu",
                Ok(run(50, "1\n2\n", &[("f", 2, 30, "can't: loops")])),
            ),
            ("isolated", Err("no luck".to_string())),
        ];
        let text = report("x.flk", &runs);
        assert!(text.contains("whole program"), "{text}");
        assert!(text.contains("150 ms"), "{text}");
        assert!(text.contains("120 ms (2x)"), "{text}");
        assert!(text.contains("30.0 ms*"), "{text}");
        let output = text.lines().find(|l| l.starts_with("output")).unwrap();
        let cells: Vec<&str> = output.split_whitespace().collect();
        assert_eq!(
            cells,
            ["output", "-", "same", "differs", "same", "-"],
            "{text}"
        );
        assert!(
            text.contains("* gpu: `f` ran as written: can't: loops"),
            "{text}"
        );
        assert!(text.contains("* isolated: no luck"), "{text}");
        // Pods inside isolated pods run in the worker process, as written.
        assert!(
            text.contains("pods started inside an isolated pod run as written"),
            "{text}"
        );
        assert!(
            text.contains("* thread: printed something different from `as written`: line 2 is `3` instead of `2`"),
            "{text}"
        );
    }
}
