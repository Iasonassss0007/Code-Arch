---
name: codearch
description: Static code-graph lookups for TS/JS/Vue/Svelte, Python, Go, and Rust repos — file/symbol importers (barrel-aware), deps, backend-to-frontend route callers (Django/Flask/FastAPI/Express/Hono/Fastify/Next.js/NestJS/Go/Rust), blast radius / affected tests, import cycles, broken imports, API mismatches, and .codearch.toml boundary checks.
---

# codearch

Prefer MCP tools when connected (auto-indexes outside the repo; always returns JSON; pass `repo` or absolute `path` across repos; `limit` caps any list):
- `importers(path, symbol?, depth?, limit?)` — direct/transitive importers of a file or exported symbol (barrel-aware); `path` can also be a package name (`lodash`, `yaml`, `serde_json`)
- `deps(path, limit?)` — first-party files imported by a file
- `route_callers(view? | path?, limit?)` — frontend callers of a backend route + direct importers
- `impact(paths?, base?, depth?, limit?, tests_only?)` — affected source, tests, and routes (defaults to `git diff`)
- `cycles(path?, include_types?, limit?)` — circular import chains globally or involving a file (excludes TS type-only imports by default)
- `check(config?, include_types?, limit?)` — verify `.codearch.toml` boundary deny rules and `max_cycles`. If `.codearch.baseline.json` exists, only new problems fail. Fix those; do not run `--update-baseline` to hide them unless the user asks
- `broken_imports(path?, base?, limit?)` — first-party imports that point at missing files; run after moving, renaming, or deleting files
- `api_mismatches(limit?)` — frontend HTTP calls with no matching backend route (wrong path or method), and routes with no caller found (not proof of unused); run after changing a route or API call

CLI fallback (`codearch <subcommand> --refresh --json`; add `--limit N` to bound output):
- `codearch importers <file|package> [--symbol <Name>] [--depth 1] [--limit N] --refresh --json`
- `codearch deps <file> [--limit N] --refresh --json`
- `codearch callers <View> | --path <route> [--limit N] --refresh --json`
- `codearch impact [files... | --diff [--base main]] [--tests-only] [--limit N] --refresh --json`
- `codearch cycles [file] [--include-types] [--limit N] --refresh --json`
- `codearch check [--config .codearch.toml] [--include-types] [--update-baseline] [--limit N] --refresh --json`
- `codearch broken-imports [file] [--base main] [--limit N] --refresh --json` (exit 1 when any are found)
- `codearch api-mismatches [--limit N] --refresh --json` (exit 1 when a call has no route)

Use grep instead for literal text, in-file symbol usages, or languages outside TS/JS/Vue/Svelte/Python/Go/Rust.
