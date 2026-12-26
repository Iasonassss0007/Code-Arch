---
name: verify-codearch
description: End-to-end empirical verification of the real compiled codearch binary over MCP stdio JSON-RPC and CLI — Launch, Doctor, Drive (all 8 tools, concurrent clients, mid-session edits, repo cleanliness, AGENTS/CLAUDE merge), Evidence capture, and safe Cleanup.
---

# verify-codearch

Empirically verify `codearch` by driving the compiled release binary the exact way an AI coding agent uses it. No mocks; every assertion checks real stdio JSON-RPC responses and real filesystem side effects.

## Launch

1. Build the release binary (or reuse an up-to-date build with `--no-build`):
   ```sh
   cargo build --release --bin codearch --locked
   ```
2. Create an isolated scratch root and isolated external cache directory (`CODEARCH_CACHE_DIR=<scratch>/ext-cache`) containing scratch copies of fixture repos (`tests/fixtures/fastapi_template` + a boundary/cycle repo initialized with `git init`).
3. Spawn `target/release/codearch mcp` over stdio with `CODEARCH_CACHE_DIR` set.

## Doctor

1. Confirm `codearch --version` matches `version` in `Cargo.toml`.
2. Send MCP `initialize` (`protocolVersion: "2025-11-25"`, `rootUri: "file://..."`) and verify `serverInfo.name == "codearch"` and `serverInfo.version == Cargo.toml version`.
3. Send `tools/list` and verify **exactly** 8 tools exist with their expected parameter schemas:
   - `importers` (`path`, `symbol`, `depth`, `limit`, `repo`)
   - `deps` (`path`, `limit`, `repo`)
   - `route_callers` (`view`, `path`, `limit`, `repo`)
   - `impact` (`paths`, `base`, `depth`, `limit`, `tests_only`, `repo`)
   - `cycles` (`path`, `include_types`, `limit`, `repo`)
   - `check` (`config`, `include_types`, `limit`, `repo`)
   - `broken_imports` (`path`, `limit`, `repo`)
   - `api_mismatches` (`limit`, `repo`)

## Drive

Run the checked-in real JSON-RPC driver:

```sh
python scripts/verify/mcp_session.py
```

Pass `--no-build` if `target/release/codearch` is already compiled. The driver executes:
- Multi-turn JSON-RPC calls covering all 8 tools (see `features/` for per-tool expectations and gotchas).
- Mid-session file creation and tracked-file edit -> verifies `freshness.refreshed == true` and updated callers / `git diff` impact.
- 3 concurrent `codearch mcp` OS processes hitting the same stale repo + shared external cache -> verifies consistent `fresh` results.
- Filesystem invariants: no `.codearch/` created inside the repo, `git status --porcelain` stays clean of `.codearch`, cache lives under `CODEARCH_CACHE_DIR`.
- `codearch agents --write` on both CRLF `AGENTS.md` and LF `CLAUDE.md` -> verifies idempotency and line-ending preservation.

## Evidence

Every run writes surviving JSON artifacts under `verify-artifacts/<UTC-timestamp>/` (gitignored):
- `summary.json` — pass/fail status, binary path, version, tool list, concurrent count, cleanliness, and agents-merge checks.
- `transcript.json` — raw JSON-RPC request/response pairs with per-turn latency (`elapsed_ms`).
- `concurrent.json` — raw transcripts from all concurrent worker processes.

## Cleanup

The driver tracks every PID it spawns and terminates **only** its own subprocesses in a `finally` block, deletes scratch repos and scratch caches, and preserves `verify-artifacts/<timestamp>/`.

## Feature Maps

- `features/importers.md`
- `features/deps.md`
- `features/route_callers.md`
- `features/impact.md`
- `features/cycles.md`
- `features/check.md`
- `features/broken_imports.md`
- `features/api_mismatches.md`
- `features/setup_agents.md`
