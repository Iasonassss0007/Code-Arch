# codearch

Local code-graph MCP server for AI coding agents — TypeScript, JavaScript, and Python (including `.vue`/`.svelte` and monorepos).

Gives agents three instant lookups without grepping:
- **`importers`** — every file that imports a file, directly or transitively
- **`deps`** — every first-party file a file imports
- **`route_callers`** — frontend files calling a Django, Flask, or FastAPI route (by view name or route path)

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
```

</details>

## Results

Asked *"if I change this file, which files are affected?"*, agents using codearch found the right files **98%** of the time (**100%** on cross-language tasks), vs **61%** (**87%**) without it — while reading **34–56% less context** and using up to **38x fewer tokens** than grep on transitive impact.

![Answer quality: lookup tool 98% vs map 58% vs no help 61% on navigation; lookup tool 100% vs no help 87% on cross-language](docs/images/agent-quality.svg)

Tested on Hono, Next.js Commerce, TypeDI, and paperless-ngx (100% recall, 99.8–100% precision against `tsc` on a 245-package monorepo).

## License

[MIT](LICENSE)
