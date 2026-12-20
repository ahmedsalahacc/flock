# Flock for VS Code

Syntax highlighting, comment toggling (`Ctrl+/`), bracket matching and auto-indent for `.flk` files, plus:

- **Hover docs** for standard-library functions and built-ins: hover `slice` in `list.slice(...)` to see `list.slice[T](xs: [T], start: int, end: int) -> [T]` and what it does.
- **Completion**: typing `list.` lists the functions of `std.list`; built-ins (`len`, `push`, `map`, ...) are offered everywhere.
- **Snippets** for every standard-library function: `sum` expands to `list.sum(xs)`.

These don't run the checker. Method calls (`xs.slice(...)`) are matched by name only, among the std modules the file imports, so a hover can show both `list.slice` and `string.slice`.

## Install (no tools needed)

From the repo root in PowerShell, copy this folder into VS Code's extensions folder:

```powershell
Copy-Item -Recurse -Force vscode-flock "$env:USERPROFILE\.vscode\extensions\flock-lang.flock-lang-0.0.1"
```

Then fully restart VS Code. Open any `.flk` file: the language indicator in the bottom-right should say **Flock**.
After editing the grammar, run the same command again and restart.

## Alternative: install as a .vsix (needs Node.js)

```powershell
cd vscode-flock
npx @vscode/vsce package          # creates flock-lang-0.0.1.vsix
code --install-extension flock-lang-0.0.1.vsix
```

## Standard-library docs: `std-docs.json` and snippets

`std-docs.json` and `snippets/flock.json` are generated from the standard library sources (`std/*.flk`): each `pub fn`'s signature and the `//` comment directly above it. The built-ins are listed in `scripts/gen-std-docs.js`. Both files are committed, so the extension needs no build step.

After changing a function in `std/` (or adding one), regenerate them from the repo root (Node.js 18 or newer, no packages needed):

```
node vscode-flock/scripts/gen-std-docs.js
```

`cargo test` fails when `std-docs.json` is out of date (`editor_std_docs_are_up_to_date`), or when a public std function has no comment (`every_public_std_function_has_a_doc_comment`).

## Tests

```
cd vscode-flock
node --test          # or: npm test
```

They check the generator (every std function is listed with its signature and description; the committed files are up to date), the hover and completion lookups in `lib/docs.js`, and `extension.js` against a stand-in for the `vscode` module.
