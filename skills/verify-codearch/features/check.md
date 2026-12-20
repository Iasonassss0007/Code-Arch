# Feature: `check`

- **User-POV path:** Agent validates architectural layer boundaries and cycle limits defined in `.codearch.toml` before committing.
- **How to drive:**
  - MCP: `tools/call` `check` with `{"repo": "<dir>"}` (optional `config`, `include_types`, `limit`).
  - CLI: `codearch check [--config .codearch.toml] [--include-types] [--limit N] --refresh --json`.
- **Observable end state:**
  - Returns `ok: false`, `violations: [{from, to, rule, reason}]`, `cycles`, and `cycle_limit_exceeded` when a rule or `max_cycles` fails (CLI exits 1).
  - Boundary `deny` rules inspect all edges; `max_cycles` respects `include_types` (default runtime-only).
  - Missing `.codearch.toml` returns an inline schema hint so agents never need `--help`.
- **Gotchas:**
  - `check` returning `ok: false` is a normal tool response (`isError: false`) over MCP, while CLI exits 1 for CI gating.
