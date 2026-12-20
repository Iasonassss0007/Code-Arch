# Feature: `cycles`

- **User-POV path:** Agent checks whether a refactor introduced circular imports globally or touching a specific file.
- **How to drive:**
  - MCP: `tools/call` `cycles` with `{"repo": "<dir>"}` (runtime-only default) and `{"repo": "<dir>", "include_types": true}`.
  - CLI: `codearch cycles [file] [--include-types] [--limit N] --refresh --json`.
- **Observable end state:**
  - Returns `count` and canonical closed simple cycle paths `[["a.ts", "b.ts", "a.ts"]]`.
  - TypeScript `import type` / `export type` cycles are excluded by default (`count: 0`) and included when `include_types: true` (`count: 1`).
- **Gotchas:**
  - Requires `cache/symbols.json` (`type_only_edges`) for default runtime filtering; stale/missing `symbols.json` triggers rebuild on `--refresh`/MCP.
