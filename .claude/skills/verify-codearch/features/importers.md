# Feature: `importers`

- **User-POV path:** Agent asks "who imports this file or exported symbol?" before refactoring or renaming a file/symbol.
- **How to drive:**
  - MCP: `tools/call` `importers` with `{"path": "frontend/src/client/sdk.gen.ts", "symbol": "ItemsService"}` and unknown path `{"path": "frontend/src/does-not-exist.ts"}`.
  - CLI: `codearch importers <file> [--symbol <Name>] [--depth N] [--limit N] --refresh --json`.
- **Observable end state:**
  - Known file/symbol returns `importers: [{path, depth}]` ordered by depth then path, tracing through barrels (e.g. `src/client/index.ts` -> `items.tsx`), with `isError: false`.
  - Unknown path returns `isError: true` (CLI exit 1), `in_index: false`, and an inline `"error"` string with similar-path suggestions.
  - A package name (`{"path": "lodash"}`) returns the files that import it. A file with the same path wins.
- **Gotchas:**
  - Packages are matched by import name, so Python's PyYAML is `yaml`. Submodules answer for the whole package, but only if some file imports that submodule. Any other path is an unknown file.
  - Barrel tracing relies on `cache/symbols.json`; verify cache format matches `cache::FORMAT` after rebuild.
  - Files with zero importers that ARE in the index return `isError: false` (CLI exit 0) with `importers: []` and `"message"`.
