//! `import`: finds the modules a program uses, parses them, and puts them
//! in front of the program as one combined program.
//!
//! - `import std.math` is a module of the standard library (`std/*.flk`,
//!   built into the `flock` binary).
//! - `import "./player.flk"` is a file, relative to the importing file.
//!
//! Each module's top-level names are renamed to `module.name` (`math.sqrt`),
//! so modules can't clash with each other or with the program; the checker
//! resolves a module's own names, and `alias.name` from other modules (see
//! `Checker::global_name`). A `Module` marker statement before each part
//! says which module the statements after it belong to.
//!
//! Module code keeps its own line numbers: module `i` (1, 2, ...) has its
//! lines moved up by `i * MODULE_LINE`, so an error in it can be shown with
//! the module's file and source (see [`locate`]).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::ast::{ImportPath, LetPattern, Program, Stmt, StmtKind};
use crate::error::{FlockError, Span};

/// Line numbers of module `i` start at `i * MODULE_LINE`.
pub const MODULE_LINE: usize = 1 << 20;

/// The standard library modules: name and source.
const STD: &[(&str, &str)] = &[
    ("string", include_str!("../std/string.flk")),
    ("list", include_str!("../std/list.flk")),
    ("map", include_str!("../std/map.flk")),
    ("math", include_str!("../std/math.flk")),
    ("vec", include_str!("../std/vec.flk")),
    ("random", include_str!("../std/random.flk")),
    ("json", include_str!("../std/json.flk")),
    ("io", include_str!("../std/io.flk")),
    ("fs", include_str!("../std/fs.flk")),
    ("env", include_str!("../std/env.flk")),
    ("time", include_str!("../std/time.flk")),
    ("pods", include_str!("../std/pods.flk")),
];

/// The directory relative imports in the main program start from.
static BASE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Each loaded module's file name and source, for error messages; module
/// `i` is at index `i - 1`.
static SOURCES: Mutex<Vec<(String, Arc<str>)>> = Mutex::new(Vec::new());

/// Reads a program file and remembers its directory, which `import "./x.flk"`
/// in that program is relative to.
pub fn read_program_file(path: &str) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    let dir = Path::new(path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    *BASE_DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
    Ok(text)
}

/// For an error at `span`: the module file it's in, that file's source and
/// the span with the module's real line number. `None` for the main program.
pub fn locate(span: Span) -> Option<(String, Arc<str>, Span)> {
    let i = span.line / MODULE_LINE;
    if i == 0 {
        return None;
    }
    let sources = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
    let (name, text) = sources.get(i - 1)?.clone();
    let mut real = span;
    real.line -= i * MODULE_LINE;
    Some((name, text, real))
}

/// The real line number of `span` in its own file (a module's lines are
/// numbered from `i * MODULE_LINE` inside the combined program).
pub fn real_line(span: Span) -> usize {
    span.line % MODULE_LINE
}

/// A line for a message that can point into another file: `12`, or
/// `12 of std/math.flk` for a line in a module.
pub fn line_text(span: Span) -> String {
    match locate(span) {
        Some((file, _, real)) => format!("{} of {file}", real.line),
        None => real_line(span).to_string(),
    }
}

/// What a program needs from outside: its modules' sources, so an isolated
/// pod (another process) can build the same combined program without
/// reading any files.
const BUNDLE: &str = "\u{0}flock-bundle\u{0}";

/// Parses `source` and every module it imports, and combines them into one
/// program. Returns it with the text to give isolated pods instead of
/// `source` (the same text when nothing is imported).
pub fn load(source: &str) -> Result<(Program, String), FlockError> {
    let (main_text, given, base) = match source.strip_prefix(BUNDLE) {
        Some(rest) => {
            let (base, files, main) = decode_bundle(rest);
            (main, Some(files), Some(PathBuf::from(base)))
        }
        None => (
            source.to_string(),
            None,
            BASE_DIR.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        ),
    };
    // `SOURCES` isn't cleared: in the REPL, code from a module imported by
    // an earlier entry still runs, and its errors still need the file.
    let mut main = crate::parser::parse(crate::lexer::lex(&main_text)?)?;
    no_extern(&main)?;
    let mut loader = Loader {
        given,
        modules: Vec::new(),
        keys: HashMap::new(),
        by_id: HashMap::new(),
        loading: Vec::new(),
    };
    loader.visit(&mut main, base.as_deref())?;
    if loader.modules.is_empty() {
        return Ok((main, main_text));
    }
    let bundle = encode_bundle(base.as_deref(), &loader.modules, &main_text);
    let mut stmts = Vec::new();
    for m in loader.modules {
        stmts.push(marker(Some(m.key), m.program.pubs));
        stmts.extend(m.program.stmts);
    }
    stmts.push(marker(None, main.pubs.clone()));
    stmts.extend(main.stmts);
    Ok((
        Program {
            stmts,
            pubs: main.pubs,
        },
        bundle,
    ))
}

fn marker(key: Option<String>, pubs: Vec<String>) -> Stmt {
    Stmt {
        kind: StmtKind::Module { key, pubs },
        span: Span::new(1, 1, 1),
    }
}

struct Module {
    /// Where it came from: `std.math`, or the file's path.
    id: String,
    /// Its prefix: `math`.
    key: String,
    text: Arc<str>,
    program: Program,
}

struct Loader {
    /// Module sources sent along to an isolated pod, by id.
    given: Option<HashMap<String, String>>,
    /// Loaded modules, in the order they must come (a module after the
    /// modules it imports).
    modules: Vec<Module>,
    /// Module prefix → id: each module's prefix is different.
    keys: HashMap<String, String>,
    /// Id → module prefix, for a module imported again.
    by_id: HashMap<String, String>,
    /// Ids being loaded, to catch import cycles.
    loading: Vec<String>,
}

/// `extern fn` binds a function the interpreter implements in Rust, by
/// name. Only the standard library may: a program's own `random.flk` could
/// otherwise declare `random.mix` with any signature it likes.
fn no_extern(program: &Program) -> Result<(), FlockError> {
    for stmt in &program.stmts {
        if let StmtKind::Fn(def) = &stmt.kind {
            if def.intrinsic {
                return Err(FlockError::check(
                    "`extern fn` is only for the standard library: write the function's body in Flock",
                    stmt.span,
                ));
            }
        }
    }
    Ok(())
}

impl Loader {
    /// Loads the modules `program` imports (and theirs), and fills in each
    /// import's module prefix. `dir`: the directory of the importing file.
    fn visit(&mut self, program: &mut Program, dir: Option<&Path>) -> Result<(), FlockError> {
        for stmt in &mut program.stmts {
            let StmtKind::Import(imp) = &mut stmt.kind else {
                continue;
            };
            let (id, key, file) = match &imp.path {
                ImportPath::Std(name) => (
                    format!("std.{name}"),
                    name.clone(),
                    format!("std/{name}.flk"),
                ),
                ImportPath::File(f) => {
                    // No directory (the REPL): relative to the current one.
                    let full = normalize(&dir.unwrap_or(Path::new("")).join(f));
                    let stem = full
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let shown = full.to_string_lossy().replace('\\', "/");
                    (shown.clone(), stem, shown)
                }
            };
            if self.loading.contains(&id) {
                return Err(FlockError::check(
                    format!("modules can't import each other in a circle: `{file}` is already being imported"),
                    imp.span,
                ));
            }
            if let Some(k) = self.by_id.get(&id) {
                imp.key = k.clone();
                continue;
            }
            let text = self.source(&id, &imp.path, &file, imp.span)?;
            // Its number: where its line numbers start (see `locate`).
            let index = {
                let mut sources = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
                sources.push((file.clone(), text.as_str().into()));
                sources.len()
            };
            let mut module = parse_module(&text, index)?;
            if let ImportPath::File(_) = imp.path {
                no_extern(&module)?;
            }
            self.loading.push(id.clone());
            let module_dir = match &imp.path {
                ImportPath::Std(_) => None,
                ImportPath::File(_) => Path::new(&id).parent().map(Path::to_path_buf),
            };
            self.visit(&mut module, module_dir.as_deref())?;
            self.loading.pop();
            // A module imported by another one first may be in the list by now.
            if let Some(k) = self.by_id.get(&id) {
                imp.key = k.clone();
                continue;
            }
            // Two files with the same name (`std.math` and `lib/math.flk`):
            // the second gets its folder's name too (`lib.math`). Programs
            // use them by their import names, which `as` can make differ.
            let key = self.unique_key(key, &id);
            rename(&mut module, &key);
            self.keys.insert(key.clone(), id.clone());
            self.by_id.insert(id.clone(), key.clone());
            imp.key = key.clone();
            self.modules.push(Module {
                id,
                key,
                text: text.into(),
                program: module,
            });
        }
        Ok(())
    }

    /// `name`, or, when another module already has it, `folder.name`
    /// (then `name2`, `name3`, ...).
    fn unique_key(&self, name: String, id: &str) -> String {
        if !self.keys.contains_key(&name) {
            return name;
        }
        let folder = Path::new(id)
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|f| f.to_str())
            .filter(|f| f.chars().all(|c| c.is_alphanumeric() || c == '_'));
        if let Some(f) = folder {
            let k = format!("{f}.{name}");
            if !self.keys.contains_key(&k) {
                return k;
            }
        }
        (2..)
            .map(|n| format!("{name}{n}"))
            .find(|k| !self.keys.contains_key(k))
            .expect("a free name")
    }

    fn source(
        &self,
        id: &str,
        path: &ImportPath,
        file: &str,
        span: Span,
    ) -> Result<String, FlockError> {
        if let Some(given) = &self.given {
            if let Some(t) = given.get(id) {
                return Ok(t.clone());
            }
        }
        match path {
            ImportPath::Std(name) => match STD.iter().find(|(n, _)| n == name) {
                Some((_, text)) => Ok(text.to_string()),
                None => {
                    let names: Vec<&str> = STD.iter().map(|(n, _)| *n).collect();
                    Err(FlockError::check(
                        format!(
                            "the standard library has no module `{name}` (it has: {})",
                            names.join(", ")
                        ),
                        span,
                    ))
                }
            },
            ImportPath::File(_) => std::fs::read_to_string(id).map_err(|e| {
                // The OS's own wording differs between systems, so say it ourselves.
                let why = match e.kind() {
                    std::io::ErrorKind::NotFound => "there is no such file".to_string(),
                    _ => e.to_string(),
                };
                FlockError::check(format!("can't read the module `{file}`: {why}"), span)
            }),
        }
    }
}

/// Lexes and parses module number `index`, with its line numbers moved up.
fn parse_module(text: &str, index: usize) -> Result<Program, FlockError> {
    let shift = |mut span: Span| {
        span.line += index * MODULE_LINE;
        span
    };
    let mut tokens = crate::lexer::lex(text).map_err(|mut e| {
        e.span = shift(e.span);
        e
    })?;
    for t in &mut tokens {
        t.span = shift(t.span);
    }
    crate::parser::parse(tokens)
}

/// Renames a module's top-level definitions to `key.name`.
fn rename(program: &mut Program, key: &str) {
    let q = |name: &str| format!("{key}.{name}");
    for stmt in &mut program.stmts {
        match &mut stmt.kind {
            StmtKind::Fn(def) => {
                let def = Arc::get_mut(def).expect("unshared AST");
                def.name = def.name.as_deref().map(q);
            }
            StmtKind::Struct(def) => def.name = q(&def.name),
            StmtKind::Enum(def) => def.name = q(&def.name),
            StmtKind::Let { name, .. } if name != "_" => *name = q(name),
            StmtKind::LetTuple { pattern, .. } => rename_pattern(pattern, &q),
            _ => {}
        }
    }
}

fn rename_pattern(p: &mut LetPattern, q: &dyn Fn(&str) -> String) {
    match p {
        LetPattern::Name { name, .. } => *name = q(name),
        LetPattern::Skip => {}
        LetPattern::Tuple(parts, _) => parts.iter_mut().for_each(|p| rename_pattern(p, q)),
    }
}

/// `a/./b/../c.flk` → `a/c.flk`, without touching the file system (so an
/// isolated pod gets the same ids).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn encode_bundle(base: Option<&Path>, modules: &[Module], main: &str) -> String {
    let mut out = String::from(BUNDLE);
    out.push_str(
        &base
            .map(|b| b.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    out.push('\u{0}');
    for m in modules {
        out.push_str(&format!("{}\u{0}{}\u{0}{}", m.id, m.text.len(), m.text));
    }
    out.push('\u{0}');
    out.push_str(main);
    out
}

/// The base directory, the module sources by id, and the main program.
fn decode_bundle(rest: &str) -> (String, HashMap<String, String>, String) {
    let (base, mut rest) = rest.split_once('\u{0}').unwrap_or(("", rest));
    let mut files = HashMap::new();
    while let Some((id, after)) = rest.split_once('\u{0}') {
        if id.is_empty() {
            return (base.to_string(), files, after.to_string());
        }
        let Some((len, after)) = after.split_once('\u{0}') else {
            break;
        };
        let n: usize = len.parse().unwrap_or(0);
        files.insert(id.to_string(), after[..n].to_string());
        rest = &after[n..];
    }
    (base.to_string(), files, String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_is_lexical() {
        assert_eq!(
            normalize(Path::new("a/./b/../c.flk")),
            PathBuf::from("a/c.flk")
        );
        assert_eq!(normalize(Path::new("../x.flk")), PathBuf::from("../x.flk"));
    }

    // What an isolated pod gets must give back the same base directory,
    // module sources and main program.
    #[test]
    fn bundle_round_trip() {
        let modules = vec![Module {
            id: "lib/a.flk".into(),
            key: "a".into(),
            text: "pub let x = 1 // has \"quotes\" and 0 bytes? no".into(),
            program: Program {
                stmts: Vec::new(),
                pubs: Vec::new(),
            },
        }];
        let b = encode_bundle(Some(Path::new("dir")), &modules, "import \"./lib/a.flk\"");
        let (base, files, main) = decode_bundle(b.strip_prefix(BUNDLE).unwrap());
        assert_eq!(base, "dir");
        assert_eq!(files["lib/a.flk"], modules[0].text.as_ref());
        assert_eq!(main, "import \"./lib/a.flk\"");
    }
}
