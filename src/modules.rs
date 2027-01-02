//! `import`: finds the modules a program uses, parses them, and puts them
//! in front of the program as one combined program.
//!
//! - `import std.math` is a module of the standard library (`std/*.flk`,
//!   built into the `flock` binary).
//! - `import "geometry"` / `import "game/enemies"` is a module of the
//!   project, like a Go package: the path starts at the project root (the
//!   folder with `flock.mod`, or the main file's folder), and names either
//!   `geometry.flk` or a folder `geometry/` whose `.flk` files together make
//!   one module.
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
    ("bits", include_str!("../std/bits.flk")),
    ("vec", include_str!("../std/vec.flk")),
    ("random", include_str!("../std/random.flk")),
    ("json", include_str!("../std/json.flk")),
    ("io", include_str!("../std/io.flk")),
    ("fs", include_str!("../std/fs.flk")),
    ("env", include_str!("../std/env.flk")),
    ("time", include_str!("../std/time.flk")),
    ("mailbox", include_str!("../std/mailbox.flk")),
    ("shared", include_str!("../std/shared.flk")),
    ("game", include_str!("../std/game.flk")),
    ("pods", include_str!("../std/pods.flk")),
];

/// Does standard-library module `key` (`std.list`) export a function
/// `name`? Used for the hint when a method call needs a module that isn't
/// imported.
pub fn exports(key: &str, name: &str) -> bool {
    let Some(module) = key.strip_prefix("std.") else {
        return false;
    };
    let Some((_, text)) = STD.iter().find(|(n, _)| *n == module) else {
        return false;
    };
    text.lines().any(|line| {
        let rest = line
            .strip_prefix("pub extern fn ")
            .or_else(|| line.strip_prefix("pub fn "));
        rest.and_then(|r| r.strip_prefix(name))
            .is_some_and(|r| r.starts_with('(') || r.starts_with('['))
    })
}

/// The folder the main program's file is in (where the search for
/// `flock.mod` starts).
static BASE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Each loaded file's name and source, for error messages; file `i` is at
/// index `i - 1`.
static SOURCES: Mutex<Vec<(String, Arc<str>)>> = Mutex::new(Vec::new());

/// The main program's file, so a folder module can't include it.
static MAIN_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// How many files are loaded.
pub fn file_count() -> usize {
    SOURCES.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Forgets the files loaded after the first `n`: those of a REPL entry that
/// didn't pass the checks, once its error has been shown. An isolated pod's
/// process never loads them, and the files' numbers must be the same there.
pub fn forget_files_after(n: usize) {
    SOURCES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .truncate(n);
}

/// Reads a program file and remembers its folder, where the search for the
/// project root starts.
pub fn read_program_file(path: &str) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    *MAIN_FILE.lock().unwrap_or_else(|e| e.into_inner()) = Path::new(path).canonicalize().ok();
    let dir = Path::new(path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    *BASE_DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
    Ok(text)
}

/// The project root for a program in `dir`: the nearest folder at or
/// above it with a `flock.mod` file, or `dir` itself.
pub fn project_root(dir: &Path) -> PathBuf {
    // `a/../b` is `b`: walking up `a/../b` would look in `a` too.
    let dir = &normalize(dir);
    let start = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let mut d = Some(start);
    while let Some(p) = d {
        if p.join("flock.mod").is_file() {
            return p.to_path_buf();
        }
        // `..` and `.` have no parent to look in; go by the absolute path.
        d = p.parent().filter(|q| !q.as_os_str().is_empty());
    }
    if let Ok(abs) = start.canonicalize() {
        if let Some(found) = abs.ancestors().find(|a| a.join("flock.mod").is_file()) {
            return found.to_path_buf();
        }
    }
    dir.to_path_buf()
}

/// For an error at `span`: the module file it's in, that file's source and
/// the span with the file's real line number. `None` for the main program.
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

/// The sources of the project's modules, without the standard library's.
#[cfg(feature = "game")]
pub(crate) fn project_sources() -> Vec<Arc<str>> {
    let sources = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
    let files = sources.iter().map(|(_, text)| text);
    let own = files.filter(|text| !STD.iter().any(|(_, std)| *std == &***text));
    own.cloned().collect()
}

/// Is `span` in a file of the standard library?
pub fn in_std(span: Span) -> bool {
    locate(span).is_some_and(|(name, ..)| name.starts_with("std/"))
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

/// What a program needs from outside: its project root and its modules'
/// files, so an isolated pod (another process) builds the same combined
/// program without reading any files.
const BUNDLE: &str = "\u{0}flock-bundle\u{0}";

/// Parses `source` and every module it imports, and combines them into one
/// program. Returns it with the text to give isolated pods instead of
/// `source` (the same text when nothing is imported).
pub fn load(source: &str) -> Result<(Program, String), FlockError> {
    let (main_text, files) = match source.strip_prefix(BUNDLE) {
        Some(rest) => {
            let (root, given, main) = decode_bundle(rest);
            (main, Files::Given(PathBuf::from(root), given))
        }
        None => {
            let base = BASE_DIR
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_default();
            (source.to_string(), Files::Disk(project_root(&base)))
        }
    };
    // `SOURCES` isn't cleared: in the REPL, code from a module imported by
    // an earlier entry still runs, and its errors still need the file.
    let mut main = crate::parser::parse(crate::lexer::lex(&main_text)?)?;
    no_extern(&main)?;
    let main_file = match files {
        Files::Disk(_) => MAIN_FILE.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        Files::Given(..) => None,
    };
    let mut loader = Loader {
        files,
        modules: Vec::new(),
        keys: HashMap::new(),
        loading: Vec::new(),
        owners: HashMap::new(),
        main_file,
    };
    loader.visit(&mut main)?;
    if loader.modules.is_empty() {
        return Ok((main, main_text));
    }
    let bundle = encode_bundle(loader.files.root(), &loader.modules, &main_text);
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

/// Where module files come from.
enum Files {
    /// The disk, under this project root.
    Disk(PathBuf),
    /// An isolated pod: the files its parent sent (path from the root →
    /// text), and the root, for error messages.
    Given(PathBuf, HashMap<String, String>),
}

impl Files {
    fn root(&self) -> &Path {
        match self {
            Files::Disk(r) | Files::Given(r, _) => r,
        }
    }

    /// The files of project module `path` (`game/enemies`): `path.flk`, or
    /// every `.flk` file directly in the folder `path/`, sorted. Each is
    /// (path from the root, text). `Ok(None)`: no such module.
    fn module(&self, path: &str) -> Result<Option<Vec<(String, String)>>, String> {
        let file = format!("{path}.flk");
        match self {
            Files::Given(_, given) => {
                if let Some(t) = given.get(&file) {
                    return Ok(Some(vec![(file, t.clone())]));
                }
                let prefix = format!("{path}/");
                let mut found: Vec<(String, String)> = given
                    .iter()
                    .filter(|(k, _)| {
                        k.strip_prefix(&prefix)
                            .is_some_and(|rest| !rest.contains('/'))
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                found.sort();
                Ok((!found.is_empty()).then_some(found))
            }
            Files::Disk(root) => {
                let as_file = root.join(&file);
                let as_dir = root.join(path);
                let shown = |p: &Path| p.to_string_lossy().replace('\\', "/");
                match (as_file.is_file(), as_dir.is_dir()) {
                    (true, true) => Err(format!(
                        "`{path}` is both a file ({}) and a folder ({}/): rename or move one of them",
                        shown(&as_file),
                        shown(&as_dir)
                    )),
                    (true, false) => {
                        let text = std::fs::read_to_string(&as_file)
                            .map_err(|e| format!("can't read {}: {e}", shown(&as_file)))?;
                        Ok(Some(vec![(file, text)]))
                    }
                    (false, true) => {
                        // Only real `.flk` files: not hidden ones (an
                        // editor's `.#a.flk` lock link), folders named
                        // `x.flk`, or links to nothing.
                        let mut names: Vec<String> = std::fs::read_dir(&as_dir)
                            .map_err(|e| format!("can't read the folder {}: {e}", shown(&as_dir)))?
                            .filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().to_string())
                            .filter(|n| {
                                n.ends_with(".flk") && !n.starts_with('.') && as_dir.join(n).is_file()
                            })
                            .collect();
                        names.sort();
                        if names.is_empty() {
                            return Err(format!("the folder {}/ has no .flk files", shown(&as_dir)));
                        }
                        let mut out = Vec::new();
                        for n in names {
                            let p = as_dir.join(&n);
                            let text = std::fs::read_to_string(&p)
                                .map_err(|e| format!("can't read {}: {e}", shown(&p)))?;
                            out.push((format!("{path}/{n}"), text));
                        }
                        Ok(Some(out))
                    }
                    (false, false) => Ok(None),
                }
            }
        }
    }
}

struct Module {
    /// Its prefix: `math`, `geometry`, `game.enemies`.
    key: String,
    /// The files it was made from (path from the root, text); empty for
    /// the standard library, which every `flock` has built in.
    files: Vec<(String, String)>,
    program: Program,
}

struct Loader {
    files: Files,
    /// Loaded modules, in the order they must come (a module after the
    /// modules it imports).
    modules: Vec<Module>,
    /// Module prefix → where it came from, to load each module once.
    keys: HashMap<String, String>,
    /// Modules being loaded, to catch import cycles.
    loading: Vec<String>,
    /// Each loaded file (see `file_id`) → its path from the root, and the
    /// module it's part of.
    owners: HashMap<PathBuf, (String, String)>,
    /// The main program's file, when it's read from disk.
    main_file: Option<PathBuf>,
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
    /// A file's identity: its real path on disk (symlinks followed), or its
    /// path from the root for an isolated pod's given files and the
    /// standard library.
    fn file_id(&self, rel: &str) -> PathBuf {
        match &self.files {
            Files::Disk(root) => root
                .join(rel)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(rel)),
            Files::Given(..) => PathBuf::from(rel),
        }
    }

    /// Loads the modules `program` imports (and theirs), and fills in each
    /// import's module prefix.
    fn visit(&mut self, program: &mut Program) -> Result<(), FlockError> {
        for stmt in &mut program.stmts {
            let StmtKind::Import(imp) = &mut stmt.kind else {
                continue;
            };
            // The prefix is the whole path, so two `util` folders in
            // different places are different modules; the standard
            // library's start with `std.`, which no project path can (see
            // `check_import_path`), so a project's `list.flk` isn't
            // `std.list`.
            let (key, shown) = match &imp.path {
                ImportPath::Std(name) => (format!("std.{name}"), format!("std.{name}")),
                ImportPath::Project(path) => (path.replace('/', "."), format!("\"{path}\"")),
            };
            if self.loading.contains(&key) {
                return Err(FlockError::check(
                    format!("modules can't import each other in a circle: {shown} is already being imported"),
                    imp.span,
                ));
            }
            if self.keys.contains_key(&key) {
                imp.key = key;
                continue;
            }
            let files = match &imp.path {
                ImportPath::Std(name) => match STD.iter().find(|(n, _)| n == name) {
                    Some((_, text)) => vec![(format!("std/{name}.flk"), text.to_string())],
                    None => {
                        let names: Vec<&str> = STD.iter().map(|(n, _)| *n).collect();
                        return Err(FlockError::check(
                            format!(
                                "the standard library has no module `{name}` (it has: {})",
                                names.join(", ")
                            ),
                            imp.span,
                        ));
                    }
                },
                ImportPath::Project(path) => match self.files.module(path) {
                    Ok(Some(files)) => files,
                    Ok(None) => {
                        let root = self.files.root().to_string_lossy().replace('\\', "/");
                        let root = if root.is_empty() {
                            ".".to_string()
                        } else {
                            root
                        };
                        return Err(FlockError::check(
                            format!(
                                "there's no module {shown}: no file {path}.flk or folder {path}/ in the project root ({root})"
                            ),
                            imp.span,
                        ));
                    }
                    Err(msg) => return Err(FlockError::check(msg, imp.span)),
                },
            };
            for (rel, _) in &files {
                // `import "app"` from app/main.flk would include the program
                // itself.
                if let (ImportPath::Project(_), Some(main)) = (&imp.path, &self.main_file) {
                    if self.files.root().join(rel).canonicalize().ok().as_ref() == Some(main) {
                        return Err(FlockError::check(
                            format!("{shown} is the folder this program's own file is in ({rel}): a program can't import its own folder; move the code it needs into another folder"),
                            imp.span,
                        ));
                    }
                }
                // `import "geometry"` and `import "geometry/point"`: the
                // same file would be loaded twice, as two modules. Compared
                // by the file's real path, so a folder reached through a
                // symlink is the same folder.
                if let Some((first, other)) = self.owners.get(&self.file_id(rel)) {
                    let same = if first == rel {
                        rel.clone()
                    } else {
                        format!("{rel} (the same file as {first})")
                    };
                    return Err(FlockError::check(
                        format!("{same} is already part of module {other}, so it can't also be imported as {shown}: import one or the other"),
                        imp.span,
                    ));
                }
            }
            for (rel, _) in &files {
                self.owners
                    .insert(self.file_id(rel), (rel.clone(), shown.clone()));
            }
            // Parse each file, then put them together as one module.
            let mut module = Program {
                stmts: Vec::new(),
                pubs: Vec::new(),
            };
            for (rel, text) in &files {
                let shown_file = match &imp.path {
                    ImportPath::Std(_) => rel.clone(),
                    ImportPath::Project(_) => {
                        let full = self.files.root().join(rel);
                        normalize(&full).to_string_lossy().replace('\\', "/")
                    }
                };
                let index = {
                    let mut sources = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
                    sources.push((shown_file, text.as_str().into()));
                    sources.len()
                };
                let part = parse_module(text, index)?;
                if let ImportPath::Project(_) = imp.path {
                    no_extern(&part)?;
                }
                module.stmts.extend(part.stmts);
                module.pubs.extend(part.pubs);
            }
            self.loading.push(key.clone());
            self.visit(&mut module)?;
            self.loading.pop();
            rename(&mut module, &key);
            self.keys.insert(key.clone(), shown);
            imp.key = key.clone();
            self.modules.push(Module {
                key,
                files: match imp.path {
                    ImportPath::Std(_) => Vec::new(),
                    ImportPath::Project(_) => files,
                },
                program: module,
            });
        }
        Ok(())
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

fn encode_bundle(root: &Path, modules: &[Module], main: &str) -> String {
    let mut out = String::from(BUNDLE);
    out.push_str(&root.to_string_lossy());
    out.push('\u{0}');
    for m in modules {
        for (path, text) in &m.files {
            out.push_str(&format!("{path}\u{0}{}\u{0}{text}", text.len()));
        }
    }
    out.push('\u{0}');
    out.push_str(main);
    out
}

/// The project root, the module files by path, and the main program.
fn decode_bundle(rest: &str) -> (String, HashMap<String, String>, String) {
    let (root, mut rest) = rest.split_once('\u{0}').unwrap_or(("", rest));
    let mut files = HashMap::new();
    while let Some((path, after)) = rest.split_once('\u{0}') {
        if path.is_empty() {
            return (root.to_string(), files, after.to_string());
        }
        let Some((len, after)) = after.split_once('\u{0}') else {
            break;
        };
        let n: usize = len.parse().unwrap_or(0);
        files.insert(path.to_string(), after[..n].to_string());
        rest = &after[n..];
    }
    (root.to_string(), files, String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `pub fn` / `pub extern fn` in a std source: its name, its
    /// signature (the declaration without `pub extern fn` and the body) and
    /// the `//` comment lines directly above it, joined by spaces. The
    /// generator in `vscode-flock/scripts/gen-std-docs.js` reads the files
    /// the same way.
    fn std_fns(text: &str) -> Vec<(String, String, String)> {
        let lines: Vec<&str> = text.lines().collect();
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let Some(rest) = line
                .strip_prefix("pub extern fn ")
                .or_else(|| line.strip_prefix("pub fn "))
            else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            // The signature ends at the body's `{`, which is at depth 0 and
            // doesn't follow `->` (a map return type, `-> {K: V}`, does).
            let mut sig = String::new();
            let mut depth = 0i32;
            for c in rest.chars() {
                match c {
                    '{' if depth == 0 && !sig.trim_end().ends_with("->") => break,
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
                sig.push(c);
            }
            out.push((name, sig.trim().to_string(), comment_above(&lines, i)));
        }
        out
    }

    /// The `//` comment lines directly above line `i`, joined by spaces.
    fn comment_above(lines: &[&str], i: usize) -> String {
        let mut doc = Vec::new();
        for above in lines[..i].iter().rev() {
            let Some(c) = above.trim().strip_prefix("//") else {
                break;
            };
            doc.push(c.strip_prefix(' ').unwrap_or(c).trim_end());
        }
        doc.reverse();
        doc.join(" ")
    }

    /// Every `pub let` constant in a std source: its name, its signature
    /// (`pi = 3.14...`) and the comment above it, as the generator lists it.
    fn std_consts(text: &str) -> Vec<(String, String, String)> {
        let lines: Vec<&str> = text.lines().collect();
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let Some(rest) = line.strip_prefix("pub let ") else {
                continue;
            };
            let Some((name, value)) = rest.split_once('=') else {
                continue;
            };
            let name = name.trim().to_string();
            let sig = format!("{name} = {}", value.trim());
            out.push((name, sig, comment_above(&lines, i)));
        }
        out
    }

    // Every public std function says what it does, in a comment directly
    // above it: the editor's hover and completion docs come from these.
    #[test]
    fn every_public_std_function_has_a_doc_comment() {
        let mut missing = Vec::new();
        for (module, text) in STD {
            for (name, _, doc) in std_fns(text) {
                if doc.trim().is_empty() {
                    missing.push(format!("std.{module}.{name}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "these public std functions need a `// ...` comment directly above them \
             (see docs/STDLIB.md): {}",
            missing.join(", ")
        );
    }

    #[test]
    fn std_fns_reads_signatures_and_comments() {
        let text = "// Two\n// lines.\npub extern fn a[T](xs: [T]) -> [T]\n\n\
                    pub fn b(m: {str: int}) -> {str: int} { return m }\n\
                    fn hidden() {}\n";
        assert_eq!(
            std_fns(text),
            vec![
                (
                    "a".into(),
                    "a[T](xs: [T]) -> [T]".into(),
                    "Two lines.".into()
                ),
                (
                    "b".into(),
                    "b(m: {str: int}) -> {str: int}".into(),
                    String::new()
                ),
            ]
        );
    }

    /// `s` as a JSON string, escaped the way JavaScript's `JSON.stringify`
    /// does it.
    fn json_str(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    // vscode-flock/std-docs.json is generated from std/*.flk and committed.
    // This fails when a std function (or its comment) changes without
    // running `node vscode-flock/scripts/gen-std-docs.js`.
    #[test]
    fn editor_std_docs_are_up_to_date() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vscode-flock/std-docs.json");
        let json = std::fs::read_to_string(&path).expect("vscode-flock/std-docs.json exists");
        let json = json.replace("\r\n", "\n");
        let mut stale = Vec::new();
        let mut total = 0;
        for (module, text) in STD {
            let fns = std_fns(text).into_iter().map(|f| ("function", f));
            let consts = std_consts(text).into_iter().map(|c| ("constant", c));
            for (kind, (name, sig, doc)) in fns.chain(consts) {
                total += 1;
                let entry = format!(
                    "{{\"module\":{},\"name\":{},\"kind\":\"{kind}\",\"signature\":{},\"doc\":{}}}",
                    json_str(module),
                    json_str(&name),
                    json_str(&sig),
                    json_str(&doc)
                );
                if !json.contains(&entry) {
                    stale.push(format!("std.{module}.{name}"));
                }
            }
        }
        let listed = json.matches("\"kind\":\"function\"").count()
            + json.matches("\"kind\":\"constant\"").count();
        assert!(
            stale.is_empty() && listed == total,
            "vscode-flock/std-docs.json is out of date ({listed} functions and constants listed, \
             {total} in std; missing or changed: {}). Run `node vscode-flock/scripts/gen-std-docs.js`.",
            stale.join(", ")
        );
        // The built-ins a program can call, no more and no fewer.
        let builtins: Vec<&str> = crate::builtins::Builtin::ALL
            .iter()
            .map(|b| b.name())
            .filter(|name| !name.starts_with('#'))
            .collect();
        for name in &builtins {
            let entry = format!("{{\"name\":{},\"kind\":\"builtin\"", json_str(name));
            assert!(
                json.contains(&entry),
                "built-in `{name}` is missing from vscode-flock/std-docs.json; \
                 add it to BUILTINS in vscode-flock/scripts/gen-std-docs.js"
            );
        }
        let listed = json.matches("\"kind\":\"builtin\"").count();
        assert_eq!(
            listed,
            builtins.len(),
            "vscode-flock/std-docs.json lists {listed} built-ins, but the checker has {}: \
             remove the extra ones from BUILTINS in vscode-flock/scripts/gen-std-docs.js",
            builtins.len()
        );
    }

    #[test]
    fn std_consts_reads_constants_and_comments() {
        let text = "// Half a turn.\npub let pi = 3.14\nlet hidden = 1\npub let two=2\n";
        assert_eq!(
            std_consts(text),
            vec![
                ("pi".into(), "pi = 3.14".into(), "Half a turn.".into()),
                ("two".into(), "two = 2".into(), String::new()),
            ]
        );
    }

    // The "add `import std.list`" hint for a method call: whole names only,
    // `pub` functions only, standard-library modules only.
    #[test]
    fn exports_finds_public_std_functions() {
        assert!(exports("std.list", "sum"));
        assert!(exports("std.list", "first"));
        assert!(exports("std.string", "join"));
        assert!(!exports("std.list", "su"));
        assert!(!exports("std.list", "join"));
        assert!(!exports("std.nope", "sum"));
        assert!(!exports("geo", "sum"));
    }

    #[test]
    fn normalize_is_lexical() {
        assert_eq!(
            normalize(Path::new("a/./b/../c.flk")),
            PathBuf::from("a/c.flk")
        );
        assert_eq!(normalize(Path::new("../x.flk")), PathBuf::from("../x.flk"));
    }

    // What an isolated pod gets must give back the same root, module files
    // and main program.
    #[test]
    fn bundle_round_trip() {
        let modules = vec![Module {
            key: "geo".into(),
            files: vec![
                ("geo/a.flk".into(), "pub let x = 1".into()),
                ("geo/b.flk".into(), "let y = \"quoted\"".into()),
            ],
            program: Program {
                stmts: Vec::new(),
                pubs: Vec::new(),
            },
        }];
        let b = encode_bundle(Path::new("proj"), &modules, "import \"geo\"");
        let (root, files, main) = decode_bundle(b.strip_prefix(BUNDLE).unwrap());
        assert_eq!(root, "proj");
        assert_eq!(files["geo/b.flk"], "let y = \"quoted\"");
        assert_eq!(main, "import \"geo\"");
        // The pod finds the folder module from the files it was given.
        let given = Files::Given(PathBuf::from(root), files);
        let found = given.module("geo").unwrap().unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].0, "geo/a.flk");
        assert!(given.module("nope").unwrap().is_none());
    }
}
