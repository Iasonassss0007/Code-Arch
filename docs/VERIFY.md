# Verification Entry Points

Use these commands before and after changing `parse`, `resolve`, `contract`, `render`, `query`, `freshness`, or `mcp`.

## Commands

| Goal | Command |
|---|---|
| Full unit, golden, adversarial & property tests | `cargo test --locked` |
| Strict lint gate (CI-identical) | `cargo clippy --all-targets --locked -- -D warnings` |
| End-to-end metrics, token counts & live MCP check | `cargo run --release --quiet --example verify_pipeline` |
| 10k-file scale check (JSON diffable) | `cargo run --release --quiet --example verify_pipeline -- --scale 10000 --json` |
| Microbenchmarks | `cargo bench --bench polyglot_10k` |

## Freshness & Auto-Rebuild Lifecycle

```mermaid
stateDiagram-v2
    [*] --> Unknown: no imports.md or unreadable manifest
    [*] --> Fresh: stored stats match current repo
    [*] --> Stale: source or config file changed

    Unknown --> Rebuilding: allow_rebuild=true & lock acquired
    Stale --> Rebuilding: allow_rebuild=true & lock acquired

    Unknown --> Contended: lock held past timeout
    Stale --> Contended: lock held past timeout

    Contended --> Fresh: re-check finds peer finished
    Contended --> Stale: peer still active (refresh_error set, no unlocked rebuild)

    Rebuilding --> Fresh: write_indexes -> store.save -> release lock
    Rebuilding --> Unknown: rebuild failed (refresh_error set, lock released)
```

Publish invariant: `imports.md` and `routes.md` are atomically renamed into place **before** `cache/manifest.json` updates, and `resolve()` never runs `rebuild()` without holding `.rebuild.lock`.
