# Feature: `deps`

- **User-POV path:** Agent asks "what first-party files does this file directly import?" to scope context reads.
- **How to drive:**
  - MCP: `tools/call` `deps` with `{"path": "frontend/src/routes/_layout/items.tsx"}`.
  - CLI: `codearch deps <file> [--limit N] --refresh --json`.
- **Observable end state:**
  - Returns `deps: [...]` containing resolved first-party repo-relative paths (e.g. `frontend/src/client/index.ts`), excluding third-party packages.
  - Unknown path returns `isError: true`, `in_index: false`, and `"error"` inside JSON.
- **Gotchas:**
  - `tsconfig.json` `paths` aliases (`@/*`) must resolve even without `baseUrl`.
  - Generated OpenAPI SDK barrels (`index.ts`, `sdk.gen.ts`) must remain analyzed (`FileClass::Source`).
