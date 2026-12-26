#!/usr/bin/env python3
"""Real stdio JSON-RPC + CLI empirical verification driver for `codearch`.

Drives the compiled `codearch` release binary the same way an AI coding agent does:
no mocks, real stdio JSON-RPC framing, real git scratch repos, isolated external cache,
concurrent OS processes, mid-session file edits, and filesystem side-effect checks.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
EXPECTED_TOOLS: dict[str, set[str]] = {
    "importers": {"path", "symbol", "depth", "limit", "repo"},
    "deps": {"path", "limit", "repo"},
    "route_callers": {"view", "path", "limit", "repo"},
    "impact": {"paths", "base", "depth", "limit", "tests_only", "repo"},
    "cycles": {"path", "include_types", "limit", "repo"},
    "check": {"config", "include_types", "limit", "repo"},
    "broken_imports": {"path", "base", "limit", "repo"},
    "api_mismatches": {"limit", "repo"},
}


def cargo_version() -> str:
    text = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if not m:
        raise RuntimeError("Could not parse crate version from Cargo.toml")
    return m.group(1)


def binary_path(profile: str = "release") -> pathlib.Path:
    name = "codearch.exe" if os.name == "nt" else "codearch"
    return REPO_ROOT / "target" / profile / name


def ensure_binary(build: bool, profile: str = "release") -> pathlib.Path:
    exe = binary_path(profile)
    if build or not exe.is_file():
        cmd = ["cargo", "build", "--bin", "codearch", "--locked"]
        if profile == "release":
            cmd.insert(2, "--release")
        subprocess.run(cmd, cwd=REPO_ROOT, check=True)
    if not exe.is_file():
        raise RuntimeError(f"Expected compiled binary at {exe}")
    return exe


def file_uri(path: pathlib.Path) -> str:
    norm = path.resolve().as_posix()
    if not norm.startswith("/"):
        norm = "/" + norm
    return f"file://{norm}"


class McpClient:
    """Real stdio JSON-RPC client owning a single `codearch mcp` subprocess."""

    def __init__(self, exe: pathlib.Path, cache_dir: pathlib.Path, spawned_pids: list[int]):
        env = os.environ.copy()
        env["CODEARCH_CACHE_DIR"] = str(cache_dir)
        self.proc = subprocess.Popen(
            [str(exe), "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            env=env,
        )
        spawned_pids.append(self.proc.pid)
        self._next_id = 1
        self.transcript: list[dict[str, Any]] = []

    def request(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        req_id = self._next_id
        self._next_id += 1
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        assert self.proc.stdin is not None and self.proc.stdout is not None
        t0 = time.perf_counter()
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()
        raw = self.proc.stdout.readline()
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        if not raw:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"MCP server closed stdout early on {method}: stderr={err}")
        reply = json.loads(raw)
        self.transcript.append({"request": msg, "response": reply, "elapsed_ms": elapsed_ms})
        if reply.get("id") != req_id:
            raise AssertionError(f"JSON-RPC id mismatch: sent {req_id}, got {reply}")
        return reply

    def call_tool(self, name: str, arguments: dict[str, Any]) -> tuple[dict[str, Any], bool]:
        reply = self.request("tools/call", {"name": name, "arguments": arguments})
        if "error" in reply:
            raise AssertionError(f"Unexpected protocol error calling {name}: {reply}")
        result = reply["result"]
        is_error = bool(result.get("isError", False))
        text = result["content"][0]["text"]
        return json.loads(text), is_error

    def close(self) -> None:
        if self.proc.poll() is None:
            try:
                if self.proc.stdin:
                    self.proc.stdin.close()
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)


def init_git_repo(repo_dir: pathlib.Path) -> None:
    subprocess.run(["git", "init", "-q"], cwd=repo_dir, check=True)
    subprocess.run(["git", "config", "user.email", "verify@codearch.local"], cwd=repo_dir, check=True)
    subprocess.run(["git", "config", "user.name", "codearch-verify"], cwd=repo_dir, check=True)
    subprocess.run(["git", "add", "."], cwd=repo_dir, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo_dir, check=True)


def run_doctor(exe: pathlib.Path, client: McpClient, repo_dir: pathlib.Path) -> dict[str, Any]:
    want_ver = cargo_version()
    ver_out = subprocess.run([str(exe), "--version"], capture_output=True, text=True, check=True).stdout.strip()
    if want_ver not in ver_out:
        raise AssertionError(f"Version mismatch: Cargo.toml={want_ver}, binary={ver_out}")

    init = client.request(
        "initialize",
        {"protocolVersion": "2025-11-25", "rootUri": file_uri(repo_dir), "capabilities": {}},
    )
    info = init["result"]["serverInfo"]
    if info.get("name") != "codearch" or info.get("version") != want_ver:
        raise AssertionError(f"Unexpected serverInfo: {info}")

    tools_reply = client.request("tools/list", {})
    tools = tools_reply["result"]["tools"]
    names = [t["name"] for t in tools]
    if set(names) != set(EXPECTED_TOOLS) or len(names) != len(EXPECTED_TOOLS):
        raise AssertionError(f"tools/list mismatch: got {names}, want {sorted(EXPECTED_TOOLS)}")
    for tool in tools:
        props = set(tool["inputSchema"].get("properties", {}).keys())
        want_props = EXPECTED_TOOLS[tool["name"]]
        if props != want_props:
            raise AssertionError(f"Tool {tool['name']} schema props mismatch: got {props}, want {want_props}")

    return {"version": want_ver, "binary_version_output": ver_out, "tools": names}


def assert_repo_clean(repo_dir: pathlib.Path, label: str) -> None:
    if (repo_dir / ".codearch").exists():
        raise AssertionError(f"{label}: MCP created .codearch/ inside repo {repo_dir}")
    status = subprocess.run(["git", "status", "--porcelain"], cwd=repo_dir, capture_output=True, text=True, check=True)
    untracked = [l for l in status.stdout.splitlines() if l.startswith("?? ")]
    if any(".codearch" in l for l in untracked):
        raise AssertionError(f"{label}: git status dirtied by .codearch: {untracked}")


def verify_agents_merge(exe: pathlib.Path, scratch_root: pathlib.Path) -> dict[str, Any]:
    agents_dir = scratch_root / "agents_check"
    agents_dir.mkdir(parents=True, exist_ok=True)
    # Minimal analyzed repo so `codearch agents` has an index to inspect.
    (agents_dir / "src").mkdir()
    (agents_dir / "src" / "a.ts").write_text("export const a = 1;\n", encoding="utf-8")
    subprocess.run([str(exe), str(agents_dir)], check=True, capture_output=True)

    crlf_path = agents_dir / "AGENTS.md"
    crlf_path.write_bytes(b"# Team Notes\r\nKeep this line.\r\n")
    subprocess.run([str(exe), "agents", "--repo", str(agents_dir), "--write", str(crlf_path)], check=True)
    first_crlf = crlf_path.read_bytes()
    if b"\r\n" not in first_crlf or b"\n" in first_crlf.replace(b"\r\n", b""):
        raise AssertionError("AGENTS.md CRLF preservation failed: bare LF introduced")
    if b"<!-- codearch:start -->" not in first_crlf or b"<!-- codearch:end -->" not in first_crlf:
        raise AssertionError("AGENTS.md missing codearch markers")
    subprocess.run([str(exe), "agents", "--repo", str(agents_dir), "--write", str(crlf_path)], check=True)
    second_crlf = crlf_path.read_bytes()
    if second_crlf != first_crlf:
        raise AssertionError("AGENTS.md merge is not idempotent")

    lf_path = agents_dir / "CLAUDE.md"
    lf_path.write_bytes(b"# Claude Notes\nKeep me.\n")
    subprocess.run([str(exe), "agents", "--repo", str(agents_dir), "--write", str(lf_path)], check=True)
    first_lf = lf_path.read_bytes()
    if b"\r\n" in first_lf:
        raise AssertionError("CLAUDE.md LF file gained CRLF")
    subprocess.run([str(exe), "agents", "--repo", str(agents_dir), "--write", str(lf_path)], check=True)
    if lf_path.read_bytes() != first_lf:
        raise AssertionError("CLAUDE.md merge is not idempotent")

    return {"crlf_preserved": True, "lf_preserved": True, "idempotent": True}


def main() -> int:
    parser = argparse.ArgumentParser(description="Empirical end-to-end MCP & CLI verification for codearch")
    parser.add_argument("--no-build", action="store_true", help="Skip cargo build and use existing target/release binary")
    parser.add_argument("--profile", default="release", choices=["release", "debug"])
    parser.add_argument("--artifacts-dir", type=pathlib.Path, default=REPO_ROOT / "verify-artifacts")
    args = parser.parse_args()

    exe = ensure_binary(build=not args.no_build, profile=args.profile)
    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = args.artifacts_dir / ts
    out_dir.mkdir(parents=True, exist_ok=True)

    scratch = pathlib.Path(tempfile.mkdtemp(prefix="codearch-verify-emp-"))
    cache_dir = scratch / "ext-cache"
    cache_dir.mkdir(parents=True, exist_ok=True)
    spawned_pids: list[int] = []
    client: McpClient | None = None

    try:
        # 1. Scratch copy of real FastAPI template fixture (with git repo).
        fx_repo = scratch / "fastapi_repo"
        shutil.copytree(REPO_ROOT / "tests" / "fixtures" / "fastapi_template", fx_repo)
        init_git_repo(fx_repo)

        # 2. Scratch repo for cycles + `.codearch.toml` boundary check.
        cyc_repo = scratch / "cycles_repo"
        (cyc_repo / "src" / "ui").mkdir(parents=True)
        (cyc_repo / "src" / "db").mkdir(parents=True)
        (cyc_repo / "src" / "types.ts").write_text(
            "import type { Def } from './constants';\nexport interface Cfg { d: Def }\n", encoding="utf-8"
        )
        (cyc_repo / "src" / "constants.ts").write_text(
            "import type { Cfg } from './types';\nexport type Def = number;\nexport const X: Cfg = { d: 1 };\n",
            encoding="utf-8",
        )
        (cyc_repo / "src" / "db" / "pool.ts").write_text("export const pool = 1;\n", encoding="utf-8")
        (cyc_repo / "src" / "ui" / "view.ts").write_text(
            "import { pool } from '../db/pool';\nexport const view = pool;\n", encoding="utf-8"
        )
        (cyc_repo / ".codearch.toml").write_text(
            'max_cycles = 0\n\n[[deny]]\nfrom = "src/ui/**"\nto = "src/db/**"\nreason = "UI must not import DB"\n',
            encoding="utf-8",
        )
        init_git_repo(cyc_repo)

        # Launch & Doctor
        client = McpClient(exe, cache_dir, spawned_pids)
        doctor = run_doctor(exe, client, fx_repo)

        # Drive all 8 tools on real FastAPI fixture
        # (a) Cold auto-index via route_callers
        rc_read, err = client.call_tool("route_callers", {"view": "read_items"})
        assert not err, f"route_callers read_items returned error: {rc_read}"
        assert rc_read["freshness"]["state"] == "fresh" and rc_read["freshness"].get("refreshed") is True
        assert rc_read["matches"][0]["callers"] == ["frontend/src/routes/_layout/items.tsx"], rc_read

        # (b) Zero-caller route stays indexed with callers: []
        rc_zero, err = client.call_tool("route_callers", {"view": "read_item"})
        assert not err and rc_zero["matches"][0]["callers"] == [], rc_zero

        # (c) Path lookup returns GET + POST only
        rc_path, err = client.call_tool("route_callers", {"path": "/api/v1/items/"})
        assert not err
        path_views = [m["view"] for m in rc_path["matches"]]
        assert path_views == ["create_item", "read_items"], rc_path

        # (d) Barrel-aware symbol importers + unknown path error
        imp_sym, err = client.call_tool(
            "importers", {"path": "frontend/src/client/sdk.gen.ts", "symbol": "ItemsService"}
        )
        assert not err
        imp_paths = [i["path"] for i in imp_sym["importers"]]
        assert "frontend/src/routes/_layout/items.tsx" in imp_paths, imp_sym

        imp_unk, err = client.call_tool("importers", {"path": "frontend/src/does-not-exist.ts"})
        assert err and imp_unk.get("in_index") is False and "error" in imp_unk, imp_unk

        # (e) deps
        deps_res, err = client.call_tool("deps", {"path": "frontend/src/routes/_layout/items.tsx"})
        assert not err and "frontend/src/client/index.ts" in deps_res["deps"], deps_res

        # (f) impact (explicit paths)
        impact_res, err = client.call_tool("impact", {"paths": ["backend/app/api/routes/items.py"]})
        assert not err
        affected_paths = [x["path"] for x in impact_res["affected_source"]]
        assert "frontend/src/routes/_layout/items.tsx" in affected_paths, impact_res

        gaps, err = client.call_tool("api_mismatches", {})
        assert not err and [c["path"] for c in gaps["calls_without_route"]] == [
            "/api/v1/utils/test-email/", "/api/v1/utils/health-check/", "/api/v1/private/users/"
        ], gaps

        package_users, err = client.call_tool("importers", {"path": "fastapi", "depth": 1})
        assert not err and "backend/app/main.py" in [x["path"] for x in package_users["importers"]], package_users

        # (g) Mid-session edit -> stale -> auto-refresh + impact via git diff!
        new_consumer = fx_repo / "frontend" / "src" / "components" / "Items" / "ExtraReader.tsx"
        new_consumer.write_text(
            'import { ItemsService } from "@/client";\nexport const extra = () => ItemsService.readItems();\n',
            encoding="utf-8",
        )
        # Also edit a tracked file so `impact` with default git diff picks it up.
        items_py = fx_repo / "backend" / "app" / "api" / "routes" / "items.py"
        items_py.write_text(items_py.read_text(encoding="utf-8") + "\n# mid-session edit\n", encoding="utf-8")

        rc_refreshed, err = client.call_tool("route_callers", {"view": "read_items"})
        assert not err and rc_refreshed["freshness"].get("refreshed") is True, rc_refreshed
        assert "frontend/src/components/Items/ExtraReader.tsx" in rc_refreshed["matches"][0]["callers"], rc_refreshed

        impact_diff, err = client.call_tool("impact", {})
        assert not err and "backend/app/api/routes/items.py" in impact_diff["changed"], impact_diff

        # (h) cycles & check on cyc_repo (passing explicit `repo`)
        cyc_rt, err = client.call_tool("cycles", {"repo": str(cyc_repo)})
        assert not err and cyc_rt["count"] == 0, cyc_rt

        cyc_all, err = client.call_tool("cycles", {"repo": str(cyc_repo), "include_types": True})
        assert not err and cyc_all["count"] == 1, cyc_all

        chk_res, err = client.call_tool("check", {"repo": str(cyc_repo)})
        assert not err and chk_res["ok"] is False and len(chk_res["violations"]) == 1, chk_res

        subprocess.run(
            [str(exe), "check", "--update-baseline", "--repo", str(cyc_repo), "--codearch-dir", str(scratch / "baseline_index")],
            check=True,
            capture_output=True,
        )
        chk_accepted, err = client.call_tool("check", {"repo": str(cyc_repo)})
        assert not err and chk_accepted["ok"] is True and chk_accepted["violations"] == [], chk_accepted
        assert chk_accepted["baseline"]["accepted_violations"] == 1, chk_accepted
        (cyc_repo / ".codearch.baseline.json").unlink()

        broken_before, err = client.call_tool("broken_imports", {"repo": str(cyc_repo)})
        assert not err and broken_before["count"] == 0, broken_before
        (cyc_repo / "src" / "db" / "pool.ts").unlink()
        broken_after, err = client.call_tool("broken_imports", {"repo": str(cyc_repo)})
        assert not err and broken_after["broken"] == [
            {"file": "src/ui/view.ts", "line": 1, "specifier": "../db/pool"}
        ], broken_after
        impact_deleted, err = client.call_tool("impact", {"repo": str(cyc_repo)})
        assert not err and [x["path"] for x in impact_deleted["affected_source"]] == ["src/ui/view.ts"], impact_deleted

        # (i) Concurrent multi-process MCP clients hitting one stale repo + shared external cache
        conc_file = fx_repo / "frontend" / "src" / "components" / "Items" / "ConcReader.tsx"
        conc_file.write_text(
            'import { ItemsService } from "@/client";\nexport const conc = () => ItemsService.readItems();\n',
            encoding="utf-8",
        )

        def concurrent_worker() -> dict[str, Any]:
            c = McpClient(exe, cache_dir, spawned_pids)
            try:
                c.request("initialize", {"protocolVersion": "2025-11-25", "rootUri": file_uri(fx_repo), "capabilities": {}})
                payload, is_err = c.call_tool("route_callers", {"view": "read_items"})
                if is_err:
                    raise AssertionError(f"Concurrent worker error: {payload}")
                callers = payload["matches"][0]["callers"]
                if "frontend/src/components/Items/ConcReader.tsx" not in callers:
                    raise AssertionError(f"Concurrent worker missed ConcReader.tsx: {payload}")
                if payload["freshness"]["state"] != "fresh":
                    raise AssertionError(f"Concurrent worker saw non-fresh state: {payload}")
                return {"transcript": c.transcript, "callers": callers}
            finally:
                c.close()

        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            futs = [pool.submit(concurrent_worker) for _ in range(3)]
            conc_results = [f.result() for f in futs]

        # Side-effect assertions: cache outside repo & git status clean of .codearch
        assert_repo_clean(fx_repo, "fastapi_repo")
        assert_repo_clean(cyc_repo, "cycles_repo")
        cached_repos = list((cache_dir / "codearch" / "repos").iterdir())
        if len(cached_repos) < 2:
            raise AssertionError(f"Expected >=2 external cache dirs under {cache_dir}, got {cached_repos}")

        # `codearch agents` idempotency + CRLF/LF preservation
        agents_check = verify_agents_merge(exe, scratch)

        # Save evidence
        (out_dir / "transcript.json").write_text(json.dumps(client.transcript, indent=2), encoding="utf-8")
        (out_dir / "concurrent.json").write_text(json.dumps(conc_results, indent=2), encoding="utf-8")
        summary = {
            "status": "PASS",
            "timestamp_utc": ts,
            "binary": str(exe),
            "doctor": doctor,
            "tools_exercised": sorted(EXPECTED_TOOLS.keys()),
            "mid_session_refresh": True,
            "concurrent_clients": len(conc_results),
            "repo_clean": True,
            "external_cache_dirs": len(cached_repos),
            "agents_merge": agents_check,
            "transcript_turns": len(client.transcript),
        }
        (out_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
        print(json.dumps(summary, indent=2))
        print(f"Evidence saved to: {out_dir}")
        return 0
    finally:
        if client is not None:
            client.close()
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
