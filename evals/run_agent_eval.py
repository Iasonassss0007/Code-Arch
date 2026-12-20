#!/usr/bin/env python3
"""Layer B agent evaluation harness (on-demand, not CI).

Runs fresh isolated replicates (>=3 per condition: `codearch` vs `grep`) on tasks in
`evals/tasks.json`, applies blinded deterministic grading on final answer sets only
(stripping condition/tool/branch metadata), checks the pre-registered pass rule,
records tool-call and token transcripts, and writes `scorecard.json` + `scorecard.md`.

Plug in any coding-agent CLI via `--agent-cmd`, which receives JSON on stdin:
  {"condition": "codearch"|"grep", "repo": "<abs_path>", "prompt": "...", "replicate": 1}
and outputs JSON on stdout:
  {"answers": ["path1", ...], "tool_calls": 3, "input_tokens": 1200, "output_tokens": 180, "transcript": [...]}
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import pathlib
import random
import statistics
import subprocess
import sys
from typing import Any

from score import EVALS_DIR, REPO_ROOT, resolve_repo_path, score_set

PRE_REGISTERED_RULE = {
    "min_replicates": 3,
    "min_median_f1_delta": 0.15,
    "require_exact_improvement": True,
}


def run_episode(agent_cmd: str, condition: str, repo_dir: pathlib.Path, prompt: str, replicate: int) -> dict[str, Any]:
    payload = json.dumps(
        {"condition": condition, "repo": str(repo_dir), "prompt": prompt, "replicate": replicate}
    )
    proc = subprocess.run(agent_cmd, input=payload, shell=True, capture_output=True, text=True, encoding="utf-8")
    if proc.returncode != 0:
        raise RuntimeError(f"Agent command failed (exit {proc.returncode}): {proc.stderr.strip()}")
    return json.loads(proc.stdout)


def blind_grade(blinded_items: list[dict[str, Any]], truths: dict[str, set[str]]) -> dict[str, dict[str, Any]]:
    """Grades ONLY final answer sets keyed by opaque blind_id (no condition/tool metadata visible)."""
    scores: dict[str, dict[str, Any]] = {}
    for item in blinded_items:
        pred = {str(x).strip() for x in item["answers"] if str(x).strip()}
        scores[item["blind_id"]] = score_set(pred, truths[item["task_id"]])
    return scores


def render_markdown(scorecard: dict[str, Any]) -> str:
    lines = [
        "# Layer B Agent Eval Scorecard",
        "",
        f"- Generated: `{scorecard['timestamp_utc']}`",
        f"- Suite: `{scorecard['suite']}` ({scorecard['tasks']} tasks x {scorecard['replicates']} replicates/condition)",
        f"- Pre-registered pass rule: median F1 delta >= {PRE_REGISTERED_RULE['min_median_f1_delta']:.2f} "
        f"and exact match improvement ({scorecard['pass_rule']['passed']})",
        "",
        "| Condition | Median F1 | Mean Exact | Mean Tool Calls | Mean Total Tokens |",
        "|---|---:|---:|---:|---:|",
    ]
    for cond in ("codearch", "grep"):
        c = scorecard["conditions"][cond]
        lines.append(
            f"| {cond} | {c['median_f1']:.3f} | {c['mean_exact']:.3f} | "
            f"{c['mean_tool_calls']:.2f} | {c['mean_tokens']:.0f} |"
        )
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Layer B blinded agent eval harness (codearch vs grep)")
    parser.add_argument("--suite", default="ci", choices=["ci", "real", "all"])
    parser.add_argument("--replicates", type=int, default=3)
    parser.add_argument("--agent-cmd", required=True, help="Shell command reading episode JSON on stdin and printing result JSON")
    parser.add_argument("--out-dir", type=pathlib.Path, default=REPO_ROOT / "verify-artifacts" / "agent-eval")
    parser.add_argument("--seed", type=int, default=24301)
    args = parser.parse_args()

    if args.replicates < PRE_REGISTERED_RULE["min_replicates"]:
        raise SystemExit(f"--replicates must be >= {PRE_REGISTERED_RULE['min_replicates']} per pre-registered rule")

    manifest = json.loads((EVALS_DIR / "repos.json").read_text(encoding="utf-8"))
    all_tasks = json.loads((EVALS_DIR / "tasks.json").read_text(encoding="utf-8"))
    tasks = [t for t in all_tasks if args.suite == "all" or t["suite"] == args.suite]
    truths = {t["id"]: set(t["expected"]) for t in tasks}

    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = args.out_dir / ts
    out_dir.mkdir(parents=True, exist_ok=True)

    episodes: list[dict[str, Any]] = []
    blinded_input: list[dict[str, Any]] = []
    rng = random.Random(args.seed)

    for rep in range(1, args.replicates + 1):
        for cond in ("codearch", "grep"):
            for task in tasks:
                repo_dir = resolve_repo_path(task["repo"], manifest)
                raw = run_episode(args.agent_cmd, cond, repo_dir, task["prompt"], rep)
                blind_id = f"b-{rng.randrange(10**9):09d}"
                episodes.append(
                    {
                        "blind_id": blind_id,
                        "condition": cond,
                        "replicate": rep,
                        "task_id": task["id"],
                        "tool_calls": int(raw.get("tool_calls", 0)),
                        "tokens": int(raw.get("input_tokens", 0)) + int(raw.get("output_tokens", 0)),
                        "transcript": raw.get("transcript", []),
                    }
                )
                blinded_input.append({"blind_id": blind_id, "task_id": task["id"], "answers": raw.get("answers", [])})

    rng.shuffle(blinded_input)
    graded = blind_grade(blinded_input, truths)

    by_cond: dict[str, dict[str, Any]] = {}
    for cond in ("codearch", "grep"):
        eps = [e for e in episodes if e["condition"] == cond]
        rep_f1s: list[float] = []
        rep_exacts: list[float] = []
        for rep in range(1, args.replicates + 1):
            sub = [e for e in eps if e["replicate"] == rep]
            rep_f1s.append(sum(graded[e["blind_id"]]["f1"] for e in sub) / len(sub))
            rep_exacts.append(sum(1.0 for e in sub if graded[e["blind_id"]]["exact"]) / len(sub))
        by_cond[cond] = {
            "replicate_f1": [round(x, 4) for x in rep_f1s],
            "median_f1": round(statistics.median(rep_f1s), 4),
            "mean_exact": round(statistics.mean(rep_exacts), 4),
            "mean_tool_calls": round(statistics.mean(e["tool_calls"] for e in eps), 2),
            "mean_tokens": round(statistics.mean(e["tokens"] for e in eps), 1),
        }

    f1_delta = round(by_cond["codearch"]["median_f1"] - by_cond["grep"]["median_f1"], 4)
    passed = (
        f1_delta >= PRE_REGISTERED_RULE["min_median_f1_delta"]
        and by_cond["codearch"]["mean_exact"] > by_cond["grep"]["mean_exact"]
    )
    scorecard = {
        "timestamp_utc": ts,
        "suite": args.suite,
        "tasks": len(tasks),
        "replicates": args.replicates,
        "pre_registered_rule": PRE_REGISTERED_RULE,
        "pass_rule": {"median_f1_delta": f1_delta, "passed": passed},
        "conditions": by_cond,
    }
    (out_dir / "scorecard.json").write_text(json.dumps(scorecard, indent=2), encoding="utf-8")
    (out_dir / "scorecard.md").write_text(render_markdown(scorecard), encoding="utf-8")
    (out_dir / "transcripts.json").write_text(json.dumps(episodes, indent=2), encoding="utf-8")
    print(render_markdown(scorecard))
    print(f"Scorecard written to: {out_dir}")
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
