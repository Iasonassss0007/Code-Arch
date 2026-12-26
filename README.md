# codearch

Give your AI coding agent a real map of your codebase so it stops guessing with grep.

`codearch` runs locally on TypeScript, JavaScript, Vue, Svelte, Python, Go, and Rust repos. Over MCP, it auto-indexes on the first call, refreshes when files change, and keeps its cache outside your repo so `git status` stays clean.

## Setup

Auto-configure Claude Code, Cursor, Windsurf, Claude Desktop, or Antigravity:

```sh
npx -y @iasonas/codearch setup
```

Or add it to Claude Code directly:

```sh
claude mcp add codearch -- npx -y @iasonas/codearch mcp
```

## What your agent can ask

- **Who imports this file or symbol?** — traces direct, transitive, and re-exported barrel imports (`importers`)
- **Who uses this package?** — lists every file that imports `lodash`, `yaml` or `serde_json`, before you upgrade or remove it (`importers`)
- **What does this file depend on?** — lists first-party files it imports (`deps`)
- **Which frontend files call this backend route?** — connects Django, Flask, FastAPI, Express, Hono, Fastify, Next.js, NestJS, Nuxt, SvelteKit, Go (`net/http`, Gin, Echo, Chi, Fiber), and Rust (Axum, Actix-web, Rocket) routes to frontend callers (`route_callers`)
- **What breaks if I change this?** — finds affected files, routes, and tests from paths or `git diff` (`impact`)
- **Are there circular imports?** — finds import cycles across the repo or for one file (`cycles`)
- **Did I break any layer rules?** — checks import boundaries and cycle limits from `.codearch.toml` (`check`). In a repo that already breaks its rules, `codearch check --update-baseline` accepts today's problems, and later runs fail only on new ones
- **Did I leave any imports dangling?** — lists first-party imports that point at missing files (`broken_imports`)
- **Do the frontend and backend still agree?** — lists HTTP calls with no matching route, and routes with no caller found (`api_mismatches`)

## Results

Across 26 live tasks on Hono, Next.js Commerce, TypeDI, and paperless-ngx (impact, backend-to-frontend routes, affected tests, import cycles, and barrel symbols), agents with `codearch` scored **94% F1** (**77% exact**) vs **52% F1** (**12% exact**) with grep — reading **79% less context**, using **77% fewer billed tokens**, and making **2.9× fewer tool calls**.

![codearch vs grep accuracy and cost savings](docs/images/agent-quality.svg)

## License

[MIT](LICENSE)
