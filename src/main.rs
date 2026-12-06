//! The `flock` command-line tool.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use flock::interp::{Interpreter, Value};
use flock::{lexer, parser, run_source};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = "\
Flock — a small functional language

USAGE:
    flock run <file.flk>    Run a program
    flock repl              Start an interactive session
    flock --version         Print the version
    flock help              Show this message
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => match args.get(1) {
            Some(path) => run_file(path),
            None => {
                eprintln!("error: `flock run` needs a file, e.g. `flock run main.flk`");
                ExitCode::from(2)
            }
        },
        Some("repl") => repl(),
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

fn run_file(path: &str) -> ExitCode {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: could not read `{path}`: {e}");
            return ExitCode::from(2);
        }
    };
    let stdout = io::stdout();
    match run_source(&source, stdout.lock()) {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprint!("{}", err.render(path, &source));
            ExitCode::FAILURE
        }
    }
}

fn repl() -> ExitCode {
    println!("flock {VERSION} repl — type an expression, or `exit` to quit");
    let stdin = io::stdin();
    let mut interp = Interpreter::new(io::stdout());
    loop {
        print!("> ");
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
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if input == "exit" || input == "quit" {
            break;
        }
        let result = lexer::lex(input)
            .and_then(parser::parse)
            .and_then(|prog| interp.run(&prog));
        match result {
            Ok(Some(Value::Unit)) | Ok(None) => {}
            Ok(Some(v)) => println!("{v}"),
            Err(err) => eprint!("{}", err.render("<repl>", input)),
        }
    }
    ExitCode::SUCCESS
}
