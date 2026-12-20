---
name: verify-freshness-formal
description: Run TLC formal verification on codearch's freshness and advisory-locked auto-rebuild lifecycle (`formal/freshness/Freshness.tla`) plus its broken-variant counterexample checks and paired multi-process Rust concurrency stress test.
---

# verify-freshness-formal

Formally verifies the freshness/rebuild state machine documented in `docs/VERIFY.md` using TLC (`tla2tools.jar` **v1.8.0**, SHA-256 `b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7`) and pairs it with a real multi-process Rust stress test.

## Sync Metadata

- **Pinned `tla2tools` version:** `v1.8.0` (SHA-256 verified by `formal/freshness/run_tlc.py`)
- **Sync commit SHA:** `498dd47fcb7208f02038ad84b782bf70e202a7b1`
- **Covered files & functions (1:1 action mapping):**
  - `src/freshness.rs::check` -> `CheckFreshness` / `CheckState`
  - `src/freshness.rs::acquire_rebuild_lock` -> `AcquireLock`, `RecoverCrashedLock`, `StealActiveLock`
  - `src/freshness.rs::resolve_with_wait` -> `ContendedRecheck`, `DoubleCheckAfterLock`
  - `src/freshness.rs::RebuildLock::drop` -> `ReleaseLock`
  - `src/lib.rs::write_indexes` -> `WriteIndexes`
  - `src/cache.rs::Store::save` & `write_atomic` -> `WriteManifest`

## One-Command TLC Run

```sh
python formal/freshness/run_tlc.py --verify-bugs
```

Checks:
1. `Freshness.cfg` (real design): **PASS** on `TypeOK`, `PublishOrderSafe`, `NoFreshOnHalfWritten`, `RebuildRequiresLock`, `SingleWriter`, `EventualFresh`, `LockReleasedOrOrphanedWhileFresh`, and deadlock freedom.
2. `FreshnessBugSwapPublish.cfg` (`SwapPublishOrder = TRUE`): **FAIL** on `PublishOrderSafe`.
3. `FreshnessBugSkipLock.cfg` (`SkipLock = TRUE`): **FAIL** on `RebuildRequiresLock`.
4. `FreshnessStaleStealFinding.cfg` (`AllowStaleStealWhileActive = TRUE`): **FAIL** on `RebuildRequiresLock` (documents the real `STALE_LOCK_AGE = 60s` slow-writer race finding in `src/freshness.rs:143-151`).

## Paired Empirical Multi-Process Stress Test

```sh
cargo test --locked --test freshness_stress
```

Spawns 6 concurrent `codearch` OS processes contending on one repo and shared cache directory across multiple source mutations plus an orphaned `.rebuild.lock`, verifying zero corrupt indexes, clean lock cleanup, and eventual `fresh` convergence.
