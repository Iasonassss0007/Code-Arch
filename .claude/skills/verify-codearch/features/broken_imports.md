# Feature: `broken_imports` / `broken-imports`

- **User-POV path:** Agent moves, renames, or deletes files and asks "did I leave any imports dangling?"
- **How to drive:**
  - MCP: `tools/call` `broken_imports` with `{}` or `{"path": "src/a.ts"}`.
  - CLI: `codearch broken-imports [file] [--limit N] --refresh --json`.
- **Observable end state:**
  - Returns `count` and `broken: [{file, line, specifier}]`, sorted by file and line.
  - CLI exits 1 when any broken import is found, 0 when none is.
- **Gotchas:**
  - It checks files, not names: importing a missing export from an existing file is not reported.
  - A deleted top-level Python module (`import helper`) looks like a third-party package, so it is not reported. `impact --diff` does report its importers.
  - Imports of gitignored generated files are reported, because the index does not see those files.
