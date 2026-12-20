# Verification Entry Points

Use these commands before and after changing `parse`, `resolve`, `contract`, `render`, `query`, `freshness`, `check`, `agents`, or `mcp`.

## Commands

| Goal | Command |
|---|---|
| Full unit, golden, adversarial, stress, schema-sync & property tests | `cargo test --locked` |
| Strict lint gate (CI-identical) | `cargo clippy --all-targets --locked -- -D warnings` |
| End-to-end metrics, token counts & live MCP check | `cargo run --release --quiet --example verify_pipeline -- --json` |
| 10k-file scale check (JSON diffable) | `cargo run --release --quiet --example verify_pipeline -- --scale 10000 --json` |
| Real stdio JSON-RPC + CLI empirical driver (saves `verify-artifacts/<ts>/`) | `python scripts/verify/mcp_session.py` |
| Layer A deterministic eval CI gate (in-repo fixtures) | `python evals/score.py --suite ci` |
| Layer A deterministic eval (all suites incl. pinned Hono/Commerce/TypeDI/paperless-ngx) | `python evals/score.py --suite all` |
| Layer B blinded agent eval harness (on-demand, >=3 replicates/condition) | `python evals/run_agent_eval.py --suite ci --replicates 3 --agent-cmd "<cmd>"` |
| Formal TLA+ freshness/lock model check + broken-variant counterexamples | `python formal/freshness/run_tlc.py --verify-bugs` |
| Multi-process OS concurrency stress test | `cargo test --locked --test freshness_stress` |
| MCP/agents/SKILL.md schema & mirror drift guard | `cargo test --locked --test schema_sync` |
| Nightly fuzz targets (requires Linux + nightly `cargo-fuzz`) | `cargo +nightly fuzz run mcp_handle_line -- -max_total_time=15` |
| Mutation testing (requires `cargo-mutants`) | `cargo mutants --in-place=false -f src/freshness.rs -f src/agents.rs -f src/check.rs` |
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

Publish invariant: `imports.md` and `routes.md` are atomically renamed into place **before** `cache/manifest.json` updates, and `resolve()` never runs `rebuild()` without holding `.rebuild.lock`. Formally verified in `formal/freshness/Freshness.tla` and stress-tested in `tests/freshness_stress.rs`.
