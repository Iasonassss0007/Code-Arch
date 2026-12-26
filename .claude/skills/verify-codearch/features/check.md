# Feature: `check`

- **User-POV path:** Agent validates architectural layer boundaries and cycle limits defined in `.codearch.toml` before committing.
- **How to drive:**
  - MCP: `tools/call` `check` with `{"repo": "<dir>"}` (optional `config`, `include_types`, `limit`).
  - CLI: `codearch check [--config .codearch.toml] [--include-types] [--limit N] --refresh --json`.
- **Observable end state:**
  - Returns `ok: false`, `violations: [{from, to, rule, reason}]`, `cycles`, and `cycle_limit_exceeded` when a rule or `max_cycles` fails (CLI exits 1).
  - Boundary `deny` rules inspect all edges; `max_cycles` respects `include_types` (default runtime-only).
  - Missing `.codearch.toml` returns an inline schema hint so agents never need `--help`.
  - `codearch check --update-baseline` writes `.codearch.baseline.json` next to the config. Later runs, CLI and MCP, list only new problems and add `baseline: {accepted_violations, accepted_cycles, fixed}`.
- **Gotchas:**
  - A cycle is new if it uses an import that was not part of a cycle in the baseline. Removing imports never creates a new problem.
  - Renaming a file makes its accepted problems new again.
  - Changing the `from` or `to` of a deny rule makes its accepted violations new again.
  - MCP only reads the baseline. An invalid baseline file is an error (CLI exit 2), never ignored.
  - `check` returning `ok: false` is a normal tool response (`isError: false`) over MCP, while CLI exits 1 for CI gating.
