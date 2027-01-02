//! The `flock` command-line tool.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use flock::value::Value;
use flock::{check_source, lexer, run_source, Session, STACK_SIZE};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = "\
Flock — a small functional language

USAGE:
    flock run <file.flk> [args]  Check and run a program (args: see std.env)
    flock run --trace <f>   ...and log when pods start, finish and are awaited
    flock run --record <recording> <f>
                            ...and write down what the player of a game does
    flock run --replay <recording> <f>
                            ...and play that game again
    flock check <file.flk>  Check a program for errors without running it
    flock test <file|dir>   Run every test_* function in the file(s)
    flock test <f> <name>   ...only the tests whose name contains <name>
                            (same as `--filter <name>`)
    flock gpus              List the GPUs Flock can use for pod[gpu]
    flock gpu-plan <f> [--wgsl]  Show how pod[gpu] functions become GPU kernels
    flock bench <file.flk>  Run a program with every pod call inline, on threads,
                            isolated and on the GPU, and compare the times
    flock repl              Start an interactive session
    flock --version         Print the version
    flock help              Show this message
";

fn main() -> ExitCode {
    // Run on a thread with a big stack so deep recursion reports a clean
    // error instead of crashing. This one is for windows (`std.game`).
    flock::game::window::run_program(STACK_SIZE, cli)
}

fn cli() -> ExitCode {
    flock::interp::pool::has_big_stack();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `--trace` is an option of `flock run` only, before the file: after
    // the file, every word is the program's (`env.args()`).
    let mut trace = false;
    let mut game = None;
    if args.first().map(String::as_str) == Some("run") {
        while let Some(option) = args.get(1).cloned() {
            match option.as_str() {
                "--trace" => trace = true,
                "--record" | "--replay" => {
                    args.remove(1);
                    let Some(file) = args.get(1).cloned() else {
                        eprintln!("error: `{option}` needs a file, e.g. `flock run {option} game.rec main.flk`");
                        return ExitCode::from(2);
                    };
                    if game.replace((option, file)).is_some() {
                        eprintln!("error: `flock run` takes one `--record` or `--replay`");
                        return ExitCode::from(2);
                    }
                }
                _ => break,
            }
            args.remove(1);
        }
    } else if args.iter().any(|a| a == "--trace") {
        eprintln!(
            "error: `--trace` only works with `flock run`, e.g. `flock run --trace main.flk`"
        );
        return ExitCode::from(2);
    }
    if let (Some("run" | "test" | "repl" | "bench"), Err(e)) = (
        args.first().map(String::as_str),
        flock::interp::vm::check_setting(),
    ) {
        eprintln!("error: {e}");
        return ExitCode::from(2);
    }
    match args.first().map(String::as_str) {
        Some("run") => match args.get(1) {
            Some(path) => {
                // The words after the file are the program's (`env.args()`).
                flock::interp::stdlib::set_args(args[2..].to_vec());
                run_file(path, trace, game)
            }
            None => {
                eprintln!("error: `flock run` needs a file, e.g. `flock run main.flk`");
                ExitCode::from(2)
            }
        },
        Some("check") => match args.get(1) {
            Some(path) => check_file(path),
            None => {
                eprintln!("error: `flock check` needs a file, e.g. `flock check main.flk`");
                ExitCode::from(2)
            }
        },
        Some("test") => match test_args(&args[1..]) {
            Ok((path, filter)) => test(&path, filter.as_deref()),
            Err(msg) => {
                eprintln!("error: {msg}");
                ExitCode::from(2)
            }
        },
        Some("repl") => repl(),
        Some("gpus") => gpus(),
        Some("gpu-plan") => {
            let wgsl = args.iter().any(|a| a == "--wgsl");
            match args.iter().skip(1).find(|a| *a != "--wgsl") {
                Some(path) => gpu_plan(path, wgsl),
                None => {
                    eprintln!(
                        "error: `flock gpu-plan` needs a file, e.g. `flock gpu-plan main.flk`"
                    );
                    ExitCode::from(2)
                }
            }
        }
        Some("bench") => match args.get(1) {
            Some(path) => bench(path),
            None => {
                eprintln!("error: `flock bench` needs a file, e.g. `flock bench main.flk`");
                ExitCode::from(2)
            }
        },
        // Internal: started by `pod[isolated]`, not meant to be run by hand.
        Some("__worker") => flock::run_worker(),
        // Internal: one run of `flock bench`.
        Some("__bench") => match (args.get(1), args.get(2)) {
            (Some(mode), Some(path)) => match flock::modules::read_program_file(path) {
                Ok(source) => flock::bench::run_one(mode, &source),
                Err(e) => {
                    eprintln!("error: could not read `{path}`: {e}");
                    ExitCode::from(2)
                }
            },
            _ => ExitCode::from(2),
        },
        Some("--version") | Some("-V") | Some("version") => {
            println!("flock {VERSION}");
            ExitCode::SUCCESS
        }
        Some("help") | Some("--help") | Some("-h") | None => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("error: unknown command `{other}`\n\n{HELP}");
            ExitCode::from(2)
        }
    }
}

fn bench(path: &str) -> ExitCode {
    let source = match flock::modules::read_program_file(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: could not read `{path}`: {e}");
            return ExitCode::from(2);
        }
    };
    // Don't time a program that doesn't check.
    if let Err(e) = check_source(&source) {
        eprintln!("{}", e.render(path, &source));
        return ExitCode::FAILURE;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: can't find the flock executable: {e}");
            return ExitCode::FAILURE;
        }
    };
    let gpu = flock::gpu::device::gpu()
        .map(|_| ())
        .map_err(|e| e.to_string());
    let progress = {
        use std::io::IsTerminal;
        io::stderr().is_terminal()
    };
    let mut runs = Vec::new();
    for (name, arg) in flock::bench::MODES {
        if arg == "gpu" {
            if let Err(e) = &gpu {
                runs.push((name, Err(e.clone())));
                continue;
            }
        }
        if progress {
            eprint!("running {name}...{}\r", " ".repeat(12));
        }
        let r = std::process::Command::new(&exe)
            .args(["__bench", arg, path])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("couldn't start a run: {e}"))
            .map(|o| {
                flock::bench::parse_run(
                    String::from_utf8_lossy(&o.stdout).into_owned(),
                    &String::from_utf8_lossy(&o.stderr),
                )
            });
        runs.push((name, r));
    }
    if progress {
        eprint!("{}\r", " ".repeat(30));
    }
    print!("{}", flock::bench::report(path, &runs));
    ExitCode::SUCCESS
}

/// `game`: `--record` or `--replay`, and its file.
fn run_file(path: &str, trace: bool, game: Option<(String, String)>) -> ExitCode {
    let source = match flock::modules::read_program_file(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: could not read `{path}`: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some((option, file)) = game {
        use flock::game::record;
        let started = match option.as_str() {
            "--record" => record::start(&file, &source),
            _ => record::replay(&file, &source),
        };
        if let Err(e) = started {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    }
    let result = run_source(&source, Box::new(io::stdout()), trace);
    let _ = io::stdout().flush();
    match result {
        Ok(_) => {
            if let Some(warning) = flock::game::record::finish() {
                eprintln!("warning: {warning}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprint!("{}", err.render(path, &source));
            ExitCode::FAILURE
        }
    }
}

/// Reads the words after `flock test`: a file or folder, and optionally a
/// name filter, given either as a second word or with `--filter <name>`
/// (or `--filter=<name>`), before or after the path.
fn test_args(args: &[String]) -> Result<(String, Option<String>), String> {
    let mut path = None;
    let mut filter = None;
    let mut set_filter = |f: String| match filter.replace(f) {
        None => Ok(()),
        Some(_) => Err("`flock test` takes one name filter".to_string()),
    };
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--filter" {
            match words.next() {
                Some(f) => set_filter(f.clone())?,
                None => {
                    return Err(
                        "`--filter` needs a name, e.g. `flock test tests/ --filter deposit`".into(),
                    )
                }
            }
        } else if let Some(f) = word.strip_prefix("--filter=") {
            set_filter(f.to_string())?;
        } else if word.starts_with("--") {
            return Err(format!(
                "unknown option `{word}` for `flock test` (it has `--filter <name>`)"
            ));
        } else if path.is_none() {
            path = Some(word.clone());
        } else {
            set_filter(word.clone())?;
        }
    }
    match path {
        Some(p) => Ok((p, filter)),
        None => Err("`flock test` needs a file or a folder, e.g. `flock test tests/`".into()),
    }
}

/// `flock test`: runs every `test_*` function in a file, or in every
/// `.flk` file in a folder (and the folders inside it). With a `filter`,
/// only the tests whose name contains it run.
fn test(path: &str, filter: Option<&str>) -> ExitCode {
    // A folder it can't read is an error, not "0 passed". Symlinked
    // folders are skipped: `loop -> ..` would recurse forever.
    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir).map_err(|e| {
            format!(
                "could not read the folder `{}`: {e}",
                dir.to_string_lossy().replace('\\', "/")
            )
        })?;
        let mut paths = Vec::new();
        for e in entries {
            let e = e.map_err(|e| format!("could not read the folder `{}`: {e}", dir.display()))?;
            let is_link = e.file_type().is_ok_and(|t| t.is_symlink());
            paths.push((e.path(), is_link));
        }
        paths.sort();
        for (p, is_link) in paths {
            if p.is_dir() {
                if !is_link {
                    collect(&p, out)?;
                }
            } else if p.extension().is_some_and(|e| e == "flk") {
                out.push(p);
            }
        }
        Ok(())
    }
    let root = std::path::Path::new(path);
    let mut files = Vec::new();
    if root.is_dir() {
        if let Err(msg) = collect(root, &mut files) {
            eprintln!("error: {msg}");
            return ExitCode::from(2);
        }
    } else {
        files.push(root.to_path_buf());
    }
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for file in files {
        let shown = file.to_string_lossy().replace('\\', "/");
        let source = match flock::modules::read_program_file(&shown) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: could not read `{shown}`: {e}");
                return ExitCode::from(2);
            }
        };
        let mut session = Session::new(Box::new(io::stdout()), false, false);
        let results = match session.run_tests(&source, filter) {
            Ok(run) => {
                skipped += run.skipped;
                run.results
            }
            Err(err) => {
                eprint!("{}", err.render(&shown, &source));
                failed += 1;
                continue;
            }
        };
        if results.is_empty() {
            continue;
        }
        let _ = io::stdout().flush();
        println!("{shown}");
        for t in results {
            match t.error {
                None => {
                    passed += 1;
                    println!("  ok    {}", t.name);
                }
                Some(err) => {
                    failed += 1;
                    println!("  FAIL  {} (line {})", t.name, t.span.line);
                    for line in err.render(&shown, &source).lines() {
                        println!("        {line}");
                    }
                }
            }
        }
    }
    match filter {
        None => println!("{passed} passed, {failed} failed"),
        Some(f) => {
            println!("{passed} passed, {failed} failed, {skipped} skipped");
            // A typo in the filter must not pass silently.
            if passed + failed == 0 {
                eprintln!("error: no test name contains `{f}`");
                return ExitCode::FAILURE;
            }
        }
    }
    if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn check_file(path: &str) -> ExitCode {
    let source = match flock::modules::read_program_file(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: could not read `{path}`: {e}");
            return ExitCode::from(2);
        }
    };
    match check_source(&source) {
        Ok(()) => {
            println!("ok: {path} has no errors");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprint!("{}", err.render(path, &source));
            ExitCode::FAILURE
        }
    }
}

fn gpus() -> ExitCode {
    use flock::gpu::device;
    let (list, cards) = device::adapters();
    let chosen = device::gpu();
    let used = chosen.as_ref().ok().map(|g| g.number);
    if list.is_empty() {
        println!("no GPUs found");
    }
    for card in &cards {
        println!("{} — {}", card.name, device::kind_name(card.kind));
        for &i in &card.entries {
            let mark = if used == Some(i + 1) {
                "  <- pod[gpu]"
            } else {
                ""
            };
            println!(
                "  {:>2}  {}{mark}",
                i + 1,
                device::api_name(list[i].backend)
            );
        }
    }
    println!();
    match chosen {
        Ok(g) => println!("pod[gpu] uses: #{} {}", g.number, device::describe(&g.info)),
        Err(e) => println!("pod[gpu] can't run here: {e}"),
    }
    println!(
        "Choose with FLOCK_GPU=<number>, an API (vulkan, metal, dx12, gl) or part of a name; FLOCK_GPU=off turns pod[gpu] off."
    );
    ExitCode::SUCCESS
}

fn gpu_plan(path: &str, wgsl: bool) -> ExitCode {
    let source = match flock::modules::read_program_file(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: could not read `{path}`: {e}");
            return ExitCode::from(2);
        }
    };
    match flock::gpu_plan(&source, wgsl) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprint!("{}", err.render(path, &source));
            ExitCode::FAILURE
        }
    }
}

/// Net count of open brackets, to know when a multi-line entry is complete.
fn open_brackets(text: &str) -> i64 {
    match lexer::lex(text) {
        Ok(tokens) => tokens.iter().fold(0, |n, t| match t.kind {
            lexer::TokenKind::LParen | lexer::TokenKind::LBracket | lexer::TokenKind::LBrace => {
                n + 1
            }
            lexer::TokenKind::RParen | lexer::TokenKind::RBracket | lexer::TokenKind::RBrace => {
                n - 1
            }
            _ => n,
        }),
        Err(_) => 0,
    }
}

fn repl() -> ExitCode {
    println!("flock {VERSION} repl — enter code, `exit` to quit. Open brackets continue onto the next line.");
    let stdin = io::stdin();
    let mut session = Session::new(Box::new(io::stdout()), true, false);
    // Everything entered so far. Its lines are numbered from the first entry
    // on, so an error in a function from an earlier one shows the right line.
    let mut entered = String::new();
    let mut buffer = String::new();
    loop {
        print!("{}", if buffer.is_empty() { "> " } else { ". " });
        let _ = io::stdout().flush();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break, // Ctrl+D / Ctrl+Z
            Ok(_) => {}
            Err(e) => {
                eprintln!("error: {e}");
                break;
            }
        }
        if buffer.is_empty() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if t == "exit" || t == "quit" {
                break;
            }
        }
        buffer.push_str(&line);
        if open_brackets(&buffer) > 0 {
            continue;
        }
        let above = entered.matches('\n').count();
        let input = "\n".repeat(above) + &buffer;
        entered.push_str(&buffer);
        buffer.clear();
        let result = session.run(&input);
        match result {
            Ok(Some(Value::Unit)) | Ok(None) => {}
            Ok(Some(v)) => println!("{}", v.repr()),
            Err(err) => eprint!("{}", err.render("<repl>", &entered)),
        }
    }
    ExitCode::SUCCESS
}
