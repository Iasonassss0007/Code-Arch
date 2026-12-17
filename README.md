# codearch

Local code-graph MCP server for AI coding agents — TypeScript, JavaScript, and Python (including `.vue`/`.svelte` and monorepos).

Gives agents four instant lookups without grepping:
- **`importers`** — every file that imports a file, directly or transitively
- **`deps`** — every first-party file a file imports
- **`route_callers`** — frontend files calling a backend route (Django, Flask, FastAPI, Express, Hono, Fastify, Next.js, or NestJS — by handler name or route path)
- **`impact`** — combined blast radius for changed files or `git diff`: affected source files, affected tests (`--tests-only`), and cross-language route callers

Indexes automatically on first call, refreshes when files change, and stores its cache outside your repo so `git status` stays clean.

## Setup

Auto-configure installed agents (Claude Code, Cursor, Windsurf, Claude Desktop, Antigravity):

```sh
npx -y @iasonas/codearch setup
```

Or add it directly:

**Claude Code:**
```sh
claude mcp add codearch -- npx -y @iasonas/codearch mcp
```

**Cursor / Windsurf / Claude Desktop / other MCP clients:**
```json
{
  "mcpServers": {
    "codearch": {
      "command": "npx",
      "args": ["-y", "@iasonas/codearch", "mcp"]
    }
  }
}
```

<details>
<summary>CLI & standalone installers</summary>

```sh
npm install -g @iasonas/codearch
codearch setup
```

No Node:
```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/Iasonassss0007/Code-Arch/releases/latest/download/codearch-installer.sh | sh
```
```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/Iasonassss0007/Code-Arch/releases/latest/download/codearch-installer.ps1 | iex"
```

CLI lookups:
```sh
codearch                           # index current repo
codearch importers src/lib/auth.ts # who imports this file
codearch deps src/lib/auth.ts      # what this file imports
codearch callers TagViewSet        # frontend callers of a backend view
codearch callers --path /tags/     # same, by route path
codearch impact --diff --tests-only # affected tests for current git diff
```

</details>

## Results

Asked *"if I change this file, which files are affected?"*, agents using codearch found the right files **98%** of the time (**100%** on cross-language tasks), vs **61%** (**87%**) without it — while reading **34–56% less context** and using **18–77% fewer billed tokens** (up to **38x fewer tokens** than grep on transitive impact).

![codearch vs grep: 98% vs 61% accuracy and 34% less context on JS/TS impact; 100% vs 87% accuracy and 56% less context on Python to TS routes](docs/images/agent-quality.svg)

## License

[MIT](LICENSE)
