## Architecture & Stack
- Rust static-analysis CLI & MCP server (`src/`, Cargo) + Python/Node evaluation suite (`eval/`).
- Core pipeline: `parse.rs` -> `resolve.rs` -> `graph.rs` / `cluster.rs` / `profile.rs` -> `query.rs` & `render.rs`.

## Active Conventions
- Run `cargo test` (including `tests/golden.rs`) for Rust changes and `pytest eval/` for evaluation harness changes.
- Query `codearch` before multi-round `grep` searches for import, caller, or route lookups.

## Known Pitfalls
- `eval/results-*` holds ~45 MB of committed `checkpoint.json` and `report.json` dumps; never commit new raw checkpoints.
- `profile.rs` (65 KB), `parse.rs` (59 KB), `resolve.rs` (57 KB), and `lib.rs` (48 KB) are large monoliths; keep edits scoped to avoid cross-worktree conflicts.
- `.ai/` was untracked, so each clone (`code-arch`, `code-arch-worker`) held its own copy that could drift. Once it's committed, edit it only through git.

## Subsystem Decisions
| Subsystem | Decision Doc | Summary |
| :--- | :--- | :--- |
