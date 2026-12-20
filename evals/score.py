#!/usr/bin/env python3
"""Layer A deterministic evaluation harness and CI regression gate for `codearch`.

Runs the compiled `codearch` binary directly on version-pinned tasks in `evals/tasks.json`,
scores precision / recall / F1 / exact match against ground truth, and exits non-zero if
F1 or exact match drops below `evals/baseline.json`.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
EVALS_DIR = REPO_ROOT / "evals"


def find_binary(profile: str) -> pathlib.Path:
    name = "codearch.exe" if os.name == "nt" else "codearch"
    exe = REPO_ROOT / "target" / profile / name
    if not exe.is_file():
        cmd = ["cargo", "build", "--bin", "codearch", "--locked"]
        if profile == "release":
            cmd.insert(2, "--release")
        subprocess.run(cmd, cwd=REPO_ROOT, check=True)
    return exe


def score_set(pred: set[str], truth: set[str]) -> dict[str, Any]:
    if not pred and not truth:
        return {"precision": 1.0, "recall": 1.0, "f1": 1.0, "exact": True}
    tp = len(pred & truth)
    p = tp / len(pred) if pred else 0.0
    r = tp / len(truth) if truth else 0.0
    f1 = (2 * p * r / (p + r)) if (p + r) > 0 else 0.0
    return {"precision": p, "recall": r, "f1": f1, "exact": pred == truth}


def extract_answer(kind: str, payload: dict[str, Any]) -> set[str]:
    if kind == "route_callers":
        out: set[str] = set()
        for m in payload.get("matches", []):
            out.update(m.get("callers", []))
        return out
    if kind == "route_views":
        return {m["view"] for m in payload.get("matches", []) if "view" in m}
    if kind == "importers":
        return {item["path"] for item in payload.get("importers", [])}
    if kind == "affected_source":
        return {item["path"] for item in payload.get("affected_source", [])}
    if kind == "affected_tests":
        return {item["path"] for item in payload.get("affected_tests", [])}
    if kind == "cycles":
        return {" -> ".join(c) for c in payload.get("cycles", [])}
    raise ValueError(f"Unknown extractor: {kind}")


def resolve_repo_path(repo_key: str, manifest: dict[str, Any]) -> pathlib.Path:
    if repo_key in manifest["fixtures"]:
        return REPO_ROOT / manifest["fixtures"][repo_key]["path"]
    if repo_key in manifest["external"]:
        spec = manifest["external"][repo_key]
        local = REPO_ROOT / spec["local_path"]
        if not local.is_dir():
            raise FileNotFoundError(
                f"External repo '{repo_key}' not cloned at {local}. "
                f"Clone {spec['url']} and checkout {spec['commit']}."
            )
        head = subprocess.run(
            ["git", "-C", str(local), "rev-parse", "HEAD"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
        if head != spec["commit"]:
            raise RuntimeError(
                f"Repo '{repo_key}' is at {head}, expected pinned commit {spec['commit']}"
            )
        return local
    raise KeyError(f"Unknown repo key: {repo_key}")


def run_suite(exe: pathlib.Path, suite: str) -> dict[str, Any]:
    manifest = json.loads((EVALS_DIR / "repos.json").read_text(encoding="utf-8"))
    all_tasks = json.loads((EVALS_DIR / "tasks.json").read_text(encoding="utf-8"))
    tasks = [t for t in all_tasks if suite == "all" or t["suite"] == suite]
    if not tasks:
        raise RuntimeError(f"No tasks selected for suite={suite}")

    scratch = pathlib.Path(tempfile.mkdtemp(prefix="codearch-eval-a-"))
    indexed: dict[str, pathlib.Path] = {}
    results: list[dict[str, Any]] = []
    try:
        for task in tasks:
            repo_key = task["repo"]
            repo_dir = resolve_repo_path(repo_key, manifest)
            if repo_key not in indexed:
                idx_dir = scratch / repo_key
                subprocess.run(
                    [str(exe), str(repo_dir), "--codearch-dir", str(idx_dir), "--json"],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                indexed[repo_key] = idx_dir
            idx_dir = indexed[repo_key]
            cmd = [str(exe), *task["command"], "--repo", str(repo_dir), "--codearch-dir", str(idx_dir)]
            proc = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8")
            if proc.returncode != 0:
                pred: set[str] = set()
                err = f"exit={proc.returncode}: {proc.stderr.strip()}"
            else:
                payload = json.loads(proc.stdout)
                pred = extract_answer(task["extract"], payload)
                err = None
            truth = set(task["expected"])
            metrics = score_set(pred, truth)
            results.append(
                {
                    "id": task["id"],
                    "suite": task["suite"],
                    "task_type": task["task_type"],
                    "repo": repo_key,
                    **metrics,
                    "predicted": sorted(pred),
                    "expected": sorted(truth),
                    "error": err,
                }
            )
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    n = len(results)
    summary = {
        "suite": suite,
        "tasks": n,
        "precision": round(sum(r["precision"] for r in results) / n, 4),
        "recall": round(sum(r["recall"] for r in results) / n, 4),
        "f1": round(sum(r["f1"] for r in results) / n, 4),
        "exact": round(sum(1.0 for r in results if r["exact"]) / n, 4),
        "by_type": {},
        "results": results,
    }
    for ttype in sorted({r["task_type"] for r in results}):
        sub = [r for r in results if r["task_type"] == ttype]
        summary["by_type"][ttype] = {
            "tasks": len(sub),
            "f1": round(sum(r["f1"] for r in sub) / len(sub), 4),
            "exact": round(sum(1.0 for r in sub if r["exact"]) / len(sub), 4),
        }
    return summary


def main() -> int:
    parser = argparse.ArgumentParser(description="Layer A deterministic eval scorer for codearch")
    parser.add_argument("--suite", default="ci", choices=["ci", "real", "all"])
    parser.add_argument("--profile", default="release", choices=["release", "debug"])
    parser.add_argument("--json", action="store_true", help="Print full JSON scorecard")
    args = parser.parse_args()

    exe = find_binary(args.profile)
    baseline = json.loads((EVALS_DIR / "baseline.json").read_text(encoding="utf-8"))
    report = run_suite(exe, args.suite)

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(
            f"Layer A eval ({args.suite}): tasks={report['tasks']} "
            f"P={report['precision']:.4f} R={report['recall']:.4f} "
            f"F1={report['f1']:.4f} Exact={report['exact']:.4f}"
        )
        for r in report["results"]:
            status = "PASS" if r["exact"] else "FAIL"
            print(f"  [{status}] {r['id']} ({r['task_type']}) F1={r['f1']:.3f}")
            if not r["exact"]:
                print(f"       expected : {r['expected']}")
                print(f"       predicted: {r['predicted']}")

    # Gate check against recorded baseline
    suites_to_check = ["ci", "real"] if args.suite == "all" else [args.suite]
    failed = False
    for s in suites_to_check:
        if s not in baseline:
            continue
        sub = [r for r in report["results"] if r["suite"] == s]
        f1 = sum(r["f1"] for r in sub) / len(sub)
        exact = sum(1.0 for r in sub if r["exact"]) / len(sub)
        min_f1 = baseline[s]["min_f1"]
        min_exact = baseline[s]["min_exact"]
        if f1 < min_f1 or exact < min_exact:
            print(
                f"GATE FAILED for suite '{s}': F1={f1:.4f} (min {min_f1}), Exact={exact:.4f} (min {min_exact})",
                file=sys.stderr,
            )
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
