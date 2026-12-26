# Feature: `broken_imports` / `broken-imports`

- **User-POV path:** Agent moves, renames, or deletes files and asks "did I leave any imports dangling?"
- **How to drive:**
  - MCP: `tools/call` `broken_imports` with `{}` or `{"path": "src/a.ts"}`.
  - CLI: `codearch broken-imports [file] [--base <ref>] [--limit N] --refresh --json`.
- **Observable end state:**
  - Returns `count` and `broken: [{file, line, specifier}]`, sorted by file and line.
  - CLI exits 1 when any broken import is found, 0 when none is.
- **Gotchas:**
  - It checks files, not names: importing a missing export from an existing file is not reported.
  - A deleted Python module (`import helper`, `from pkg import member`) is found through git: against the last commit, or against `base` once the deletion is committed. Without git, or for an older deletion, it looks like a third-party package and is not reported.
  - A deleted module whose name is now in the standard library or in the project's Python dependencies is not reported, because the import finds the package.
  - `from pkg import member` is not reported if `pkg/__init__.py` can define `member` itself.
  - Imports of gitignored generated files are reported, because the index does not see those files.
