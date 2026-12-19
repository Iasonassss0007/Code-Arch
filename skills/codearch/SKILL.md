---
name: codearch
description: Static code-graph lookups for TS/JS/Vue/Svelte and Python repos — transitive importers, deps, backend-to-frontend route callers (Django, Flask, FastAPI, Express, Hono, Fastify, Next.js, NestJS), and blast radius / affected tests.
---

# codearch

Prefer MCP tools when connected (auto-indexes outside the repo; pass `repo` or an absolute `path` across repos):
- `importers(path, symbol?, depth?, limit?)` — direct/transitive importers of a file or exported symbol (barrel-aware)
- `deps(path)` — first-party files imported by a file
- `route_callers(view? | path?)` — frontend callers of a backend route + their direct importers
- `impact(paths?, base?, depth?, limit?, tests_only?)` — affected source, tests, and routes (defaults to `git diff`)
- `cycles(path?, limit?)` — circular import chains globally or involving a file
- `check(config?)` — verify `.codearch.toml` boundary rules and cycle limits

CLI fallback (`npx -y @iasonas/codearch setup` or `npm i -g @iasonas/codearch`; add `--refresh --json`):
- `codearch importers <file> [--symbol <Name>] [--depth 1] --refresh --json`
- `codearch deps <file> --refresh --json`
- `codearch callers <View> | --path <route> --refresh --json`
- `codearch impact [files... | --diff [--base main]] [--tests-only] --refresh --json`
- `codearch cycles [file] [--limit 20] --refresh --json`
- `codearch check [--config .codearch.toml] --refresh --json`

Use grep instead for literal text, in-file symbol usages, or languages outside TS/JS/Python.
