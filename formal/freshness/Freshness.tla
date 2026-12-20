---------------------------- MODULE Freshness ----------------------------
(*
  Formal TLA+ model of codearch's freshness check and advisory-locked
  auto-rebuild lifecycle.

  1:1 Code Mapping:
    - CheckFreshness(p)       -> src/freshness.rs::check
    - AcquireLock(p)          -> src/freshness.rs::acquire_rebuild_lock (create_new)
    - ContendedRecheck(p)     -> src/freshness.rs::resolve_with_wait (LockOutcome::Contended)
    - DoubleCheckAfterLock(p) -> src/freshness.rs::resolve_with_wait (post-lock check)
    - WriteIndexes(p)         -> src/lib.rs::write_indexes (cache::write_atomic on imports.md/routes.md/symbols.json)
    - WriteManifest(p)        -> src/cache.rs::Store::save (cache::write_atomic on store.json then manifest.json)
    - ReleaseLock(p)          -> src/freshness.rs::RebuildLock::drop (remove_file .rebuild.lock)
    - CrashMidRebuild(p)      -> Process crash (SIGKILL/OOM) while holding .rebuild.lock
    - RecoverCrashedLock(p)   -> src/freshness.rs::acquire_rebuild_lock (STALE_LOCK_AGE > 60s unlink)
    - StealActiveLock(p)      -> src/freshness.rs::acquire_rebuild_lock (STALE_LOCK_AGE expiry while slow peer still live)
    - RepoEdit                -> External user/agent edit bumping repo stat snapshot

  Bounds & Assumptions:
    - Bounded Processes (Procs, e.g. 2 or 3 concurrent MCP/CLI processes)
    - Bounded repo mutations (1..MaxRepoVer) so liveness (EventualFresh) is checkable
    - Bounded crashes (crashCount <= MaxCrashes)
    - Atomic rename (`cache::write_atomic`) is modeled as an atomic version step per file
    - Does NOT model OS filesystem corruption, non-atomic rename, or clock rollback
*)

EXTENDS Naturals, FiniteSets

CONSTANTS
    Procs,                      \* Set of concurrent MCP/CLI process IDs (cardinality >= 2)
    MaxRepoVer,                 \* Bound on repo edits (e.g. 2)
    MaxCrashes,                 \* Bound on mid-rebuild crashes (e.g. 1)
    SwapPublishOrder,           \* FALSE = real code (indexes before manifest); TRUE = deliberate bug
    SkipLock,                   \* FALSE = real code (lock required); TRUE = deliberate bug
    AllowStaleStealWhileActive  \* FALSE = lock only stolen after crash; TRUE = models 60s timeout while peer live

VARIABLES
    repoVer,        \* Current version of repo source/config stats (1..MaxRepoVer)
    indexVer,       \* Version of imports.md / routes.md / symbols.json on disk (0 = absent)
    manifestVer,    \* Version of cache/manifest.json on disk (0 = absent)
    lockHolder,     \* "None" or p \in Procs currently owning .rebuild.lock on disk
    pc,             \* Per-process program counter
    snapVer,        \* Snapshot of repoVer captured when process starts rebuild
    lastSeenState,  \* Last freshness state returned to caller ("None"|"Unknown"|"Fresh"|"Stale"|"Contended")
    crashed,        \* Set of processes that crashed while rebuilding
    crashCount      \* Number of crashes occurred so far

vars == <<repoVer, indexVer, manifestVer, lockHolder, pc, snapVer, lastSeenState, crashed, crashCount>>

PCs == {
    "Idle",
    "NeedRebuild",
    "HoldingLock",
    "WriteIndexes",
    "WriteManifest",
    "ReleaseLock",
    "Crashed"
}

States == {"None", "Unknown", "Fresh", "Stale", "Contended"}

TypeOK ==
    /\ repoVer \in 1..MaxRepoVer
    /\ indexVer \in 0..MaxRepoVer
    /\ manifestVer \in 0..MaxRepoVer
    /\ lockHolder \in Procs \cup {"None"}
    /\ pc \in [Procs -> PCs]
    /\ snapVer \in [Procs -> 0..MaxRepoVer]
    /\ lastSeenState \in [Procs -> States]
    /\ crashed \subseteq Procs
    /\ crashCount \in 0..MaxCrashes

Init ==
    /\ repoVer = 1
    /\ indexVer = 0
    /\ manifestVer = 0
    /\ lockHolder = "None"
    /\ pc = [p \in Procs |-> "Idle"]
    /\ snapVer = [p \in Procs |-> 0]
    /\ lastSeenState = [p \in Procs |-> "None"]
    /\ crashed = {}
    /\ crashCount = 0

\* Pure helper modeling src/freshness.rs::check
CheckState ==
    IF indexVer = 0 \/ manifestVer = 0 THEN "Unknown"
    ELSE IF manifestVer = repoVer THEN "Fresh"
    ELSE "Stale"

\* External repo edit (src/inventory.rs stat snapshot changes)
RepoEdit ==
    /\ repoVer < MaxRepoVer
    /\ repoVer' = repoVer + 1
    /\ UNCHANGED <<indexVer, manifestVer, lockHolder, pc, snapVer, lastSeenState, crashed, crashCount>>

\* src/freshness.rs::check + start of resolve_with_wait(allow_rebuild=true)
CheckFreshness(p) ==
    /\ pc[p] = "Idle"
    /\ LET st == CheckState IN
       IF st = "Fresh" THEN
           /\ lastSeenState' = [lastSeenState EXCEPT ![p] = "Fresh"]
           /\ UNCHANGED <<repoVer, indexVer, manifestVer, lockHolder, pc, snapVer, crashed, crashCount>>
       ELSE
           /\ lastSeenState' = [lastSeenState EXCEPT ![p] = st]
           /\ pc' = [pc EXCEPT ![p] = "NeedRebuild"]
           /\ UNCHANGED <<repoVer, indexVer, manifestVer, lockHolder, snapVer, crashed, crashCount>>

\* src/freshness.rs::acquire_rebuild_lock (OpenOptions::create_new(true))
AcquireLock(p) ==
    /\ pc[p] = "NeedRebuild"
    /\ IF SkipLock THEN
           \* Deliberate bug variant: bypasses lock check entirely.
           /\ pc' = [pc EXCEPT ![p] = "HoldingLock"]
           /\ UNCHANGED <<repoVer, indexVer, manifestVer, lockHolder, snapVer, lastSeenState, crashed, crashCount>>
       ELSE
           /\ lockHolder = "None"
           /\ lockHolder' = p
           /\ pc' = [pc EXCEPT ![p] = "HoldingLock"]
           /\ UNCHANGED <<repoVer, indexVer, manifestVer, snapVer, lastSeenState, crashed, crashCount>>

\* src/freshness.rs::resolve_with_wait (LockOutcome::Contended branch: re-check, NEVER call rebuild())
ContendedRecheck(p) ==
    /\ pc[p] = "NeedRebuild"
    /\ ~SkipLock
    /\ lockHolder # "None"
    /\ lockHolder # p
    /\ lockHolder \notin crashed
    /\ LET st == CheckState IN
       /\ lastSeenState' = [lastSeenState EXCEPT ![p] = IF st = "Fresh" THEN "Fresh" ELSE "Contended"]
       /\ pc' = [pc EXCEPT ![p] = "Idle"]
       /\ UNCHANGED <<repoVer, indexVer, manifestVer, lockHolder, snapVer, crashed, crashCount>>

\* src/freshness.rs::acquire_rebuild_lock (STALE_LOCK_AGE recovery after peer crash)
RecoverCrashedLock(p) ==
    /\ pc[p] = "NeedRebuild"
    /\ ~SkipLock
    /\ lockHolder \in crashed
    /\ lockHolder' = p
    /\ pc' = [pc EXCEPT ![p] = "HoldingLock"]
    /\ UNCHANGED <<repoVer, indexVer, manifestVer, snapVer, lastSeenState, crashed, crashCount>>

\* src/freshness.rs::acquire_rebuild_lock (STALE_LOCK_AGE > 60s while a slow live peer still holds lock)
StealActiveLock(p) ==
    /\ AllowStaleStealWhileActive
    /\ pc[p] = "NeedRebuild"
    /\ ~SkipLock
    /\ lockHolder \in Procs
    /\ lockHolder # p
    /\ lockHolder \notin crashed
    /\ lockHolder' = p
    /\ pc' = [pc EXCEPT ![p] = "HoldingLock"]
    /\ UNCHANGED <<repoVer, indexVer, manifestVer, snapVer, lastSeenState, crashed, crashCount>>

\* src/freshness.rs::resolve_with_wait (post-lock double-check + start rebuild)
DoubleCheckAfterLock(p) ==
    /\ pc[p] = "HoldingLock"
    /\ IF CheckState = "Fresh" THEN
           /\ lastSeenState' = [lastSeenState EXCEPT ![p] = "Fresh"]
           /\ pc' = [pc EXCEPT ![p] = "ReleaseLock"]
           /\ UNCHANGED <<repoVer, indexVer, manifestVer, lockHolder, snapVer, crashed, crashCount>>
       ELSE
           /\ snapVer' = [snapVer EXCEPT ![p] = repoVer]
           /\ pc' = [pc EXCEPT ![p] = IF SwapPublishOrder THEN "WriteManifest" ELSE "WriteIndexes"]
           /\ UNCHANGED <<repoVer, indexVer, manifestVer, lockHolder, lastSeenState, crashed, crashCount>>

\* src/lib.rs::write_indexes (cache::write_atomic for imports.md, routes.md, symbols.json)
WriteIndexes(p) ==
    /\ pc[p] = "WriteIndexes"
    /\ indexVer' = snapVer[p]
    /\ pc' = [pc EXCEPT ![p] = IF SwapPublishOrder THEN "ReleaseLock" ELSE "WriteManifest"]
    /\ UNCHANGED <<repoVer, manifestVer, lockHolder, snapVer, lastSeenState, crashed, crashCount>>

\* src/cache.rs::Store::save (cache::write_atomic for store.json then manifest.json)
WriteManifest(p) ==
    /\ pc[p] = "WriteManifest"
    /\ manifestVer' = snapVer[p]
    /\ pc' = [pc EXCEPT ![p] = IF SwapPublishOrder THEN "WriteIndexes" ELSE "ReleaseLock"]
    /\ UNCHANGED <<repoVer, indexVer, lockHolder, snapVer, lastSeenState, crashed, crashCount>>

\* src/freshness.rs::RebuildLock::drop (removes .rebuild.lock) + final check()
ReleaseLock(p) ==
    /\ pc[p] = "ReleaseLock"
    /\ lockHolder' = IF lockHolder = p THEN "None" ELSE lockHolder
    /\ lastSeenState' = [lastSeenState EXCEPT ![p] = CheckState]
    /\ pc' = [pc EXCEPT ![p] = "Idle"]
    /\ snapVer' = [snapVer EXCEPT ![p] = 0]
    /\ UNCHANGED <<repoVer, indexVer, manifestVer, crashed, crashCount>>

\* Process crash mid-rebuild (leaves .rebuild.lock on disk until stale recovery; keeps >=1 survivor)
CrashMidRebuild(p) ==
    /\ crashCount < MaxCrashes
    /\ Cardinality(crashed) + 1 < Cardinality(Procs)
    /\ pc[p] \in {"HoldingLock", "WriteIndexes", "WriteManifest"}
    /\ pc' = [pc EXCEPT ![p] = "Crashed"]
    /\ crashed' = crashed \cup {p}
    /\ crashCount' = crashCount + 1
    /\ UNCHANGED <<repoVer, indexVer, manifestVer, lockHolder, snapVer, lastSeenState>>

Next ==
    \/ RepoEdit
    \/ \E p \in Procs :
        \/ CheckFreshness(p)
        \/ AcquireLock(p)
        \/ ContendedRecheck(p)
        \/ RecoverCrashedLock(p)
        \/ StealActiveLock(p)
        \/ DoubleCheckAfterLock(p)
        \/ WriteIndexes(p)
        \/ WriteManifest(p)
        \/ ReleaseLock(p)
        \/ CrashMidRebuild(p)

\* Weak fairness on surviving processes making progress (and recovering crashed locks)
Fairness ==
    \A p \in Procs :
        /\ WF_vars(CheckFreshness(p))
        /\ WF_vars(AcquireLock(p))
        /\ WF_vars(RecoverCrashedLock(p))
        /\ WF_vars(DoubleCheckAfterLock(p))
        /\ WF_vars(WriteIndexes(p))
        /\ WF_vars(WriteManifest(p))
        /\ WF_vars(ReleaseLock(p))

Spec == Init /\ [][Next]_vars /\ Fairness

----------------------------------------------------------------------------
\* Safety Invariants

\* 1. Publish order: manifest.json never claims a version ahead of imports.md/routes.md
PublishOrderSafe ==
    manifestVer > 0 => indexVer >= manifestVer

\* 2. Reader safety: no caller ever observes Fresh for a half-written/absent index
NoFreshOnHalfWritten ==
    \A p \in Procs :
        lastSeenState[p] = "Fresh" => (manifestVer > 0 /\ indexVer >= manifestVer)

\* 3. Lock discipline: resolve() never executes rebuild writes without holding .rebuild.lock
RebuildRequiresLock ==
    \A p \in Procs :
        pc[p] \in {"WriteIndexes", "WriteManifest"} => lockHolder = p

\* 4. Mutual exclusion: at most one live writer in rebuild write phase
SingleWriter ==
    Cardinality({p \in Procs : pc[p] \in {"WriteIndexes", "WriteManifest"}}) <= 1

----------------------------------------------------------------------------
\* Liveness Property

\* 5. Eventual consistency once repo edits cease (even across mid-rebuild crashes)
EventualFresh ==
    <>[] (manifestVer = repoVer /\ indexVer = repoVer)

\* 6. Lock is always released by live writers; an orphaned lock from a crashed writer
\*    only persists if the repo is already Fresh (check() is read-only) and is recovered
\*    on the next Stale rebuild without ever blocking convergence.
LockReleasedOrOrphanedWhileFresh ==
    <>[] (lockHolder = "None" \/ (lockHolder \in crashed /\ manifestVer = repoVer))

============================================================================
