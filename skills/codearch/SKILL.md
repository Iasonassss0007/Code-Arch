---
name: codearch
description: Find who imports a file, what a file imports, which frontend files call a backend route, and the blast radius / affected tests of changes, from a static code graph instead of grep. Use in TypeScript, JavaScript, or Python repositories (including .vue/.svelte scripts and monorepos) before changing a file, when tracing impact, or when linking Django, Flask, FastAPI, Express, Hono, Fastify, Next.js, or NestJS routes to frontend callers.
---

# codearch

`codearch` answers file-dependency and cross-language route questions from a static code graph. It is faster and more complete than grep for transitive impact, and uses far less context.

## Preferred: MCP tools

If the `codearch` MCP server is connected, call its tools directly — indexing and refresh happen automatically without writing files into the repository:

| Question | Tool call |
|---|---|
| Which files depend on this file? | `importers(path="src/auth.ts")` (optional `depth: 1` for direct only) |
| What does this file import? | `deps(path="src/auth.ts")` |
| Which frontend files call this backend view? | `route_callers(view="TagViewSet")` |
| Which frontend files call this route? | `route_callers(path="/api/tags/")` |
| What is the blast radius / which tests to run for my changes? | `impact()` (uses `git diff`, or pass `paths: [...]`, `base: "main"`, `tests_only: true`) |

Pass an absolute `path` or `repo` if working across multiple repositories.

## Fallback: CLI

If MCP is not connected:

1. Install once with `npm install -g @iasonas/codearch` (or configure MCP via `npx -y @iasonas/codearch setup`).
2. Run from the repository root (add `--refresh` to auto-build/update, `--json` for structured output):
   - `codearch importers <file> [--depth 1] --refresh`
   - `codearch deps <file> --refresh`
   - `codearch callers <ViewName> --refresh`
   - `codearch callers --path /api/tags/ --refresh`
   - `codearch impact [files... | --diff [--base main]] [--tests-only] --refresh`

## When to use grep instead

- The question is about text, symbols, or call sites inside a file rather than file-level imports or routes.
- The language is not TypeScript, JavaScript, or Python.
