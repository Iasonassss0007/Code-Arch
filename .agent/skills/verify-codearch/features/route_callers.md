# Feature: `route_callers` / `callers`

- **User-POV path:** Agent edits a backend endpoint and asks "which frontend files call this route?" (by handler view name or HTTP path).
- **How to drive:**
  - MCP: `tools/call` `route_callers` with `{"view": "read_items"}`, `{"view": "read_item"}` (zero callers), or `{"path": "/api/v1/items/"}`.
  - CLI: `codearch callers <View> | --path <route> --refresh --json`.
- **Observable end state:**
  - `read_items` returns exact caller `["frontend/src/routes/_layout/items.tsx"]` (not `AddItem.tsx` or `EditItem.tsx`).
  - Zero-caller routes (`read_item`) stay in `routes.md` and return `matches: [{..., callers: []}]` (not a missing-view error).
  - `--path /api/v1/items/` returns only collection routes (`create_item`, `read_items`), not `/{id}` item routes.
- **Gotchas:**
  - Git Bash rewrites `--path /api/x` to `<Git root>/api/x`; the CLI undoes the rewrite.
  - React Query `queryKey: ["items"]` and TanStack Router `createFileRoute` must never produce false callers.
  - `view` and `path` are mutually exclusive; passing neither or both returns an error.
