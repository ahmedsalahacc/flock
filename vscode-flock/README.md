# Flock for VS Code

Syntax highlighting, comment toggling (`Ctrl+/`), bracket matching and auto-indent for `.flk` files.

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
