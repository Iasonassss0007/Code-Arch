#!/usr/bin/env python3
"""Run TLC on `formal/freshness/Freshness.tla` with a pinned `tla2tools.jar`.

Downloads `tla2tools.jar` v1.8.0 to an isolated cache dir on first run (verifying SHA-256),
runs the real design spec (must PASS), and with `--verify-bugs` confirms the deliberately
broken variants (`SwapPublishOrder`, `SkipLock`, and `StaleStealWhileActive`) FAIL with
expected invariant violations.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import urllib.request

TLA_VERSION = "1.8.0"
TLA_URL = f"https://github.com/tlaplus/tlaplus/releases/download/v{TLA_VERSION}/tla2tools.jar"
# Pinned SHA-256 of official tla2tools.jar v1.8.0 release artifact.
TLA_SHA256 = "b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7"

FORMAL_DIR = pathlib.Path(__file__).resolve().parent


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def ensure_tla2tools(jar_override: pathlib.Path | None) -> pathlib.Path:
    if jar_override is not None:
        if not jar_override.is_file():
            raise FileNotFoundError(f"Specified jar not found: {jar_override}")
        return jar_override
    cache_base = pathlib.Path(os.environ.get("TLA_CACHE_DIR", tempfile.gettempdir()))
    jar = cache_base / f"tla2tools-{TLA_VERSION}.jar"
    if jar.is_file():
        if TLA_SHA256 and sha256_file(jar) == TLA_SHA256:
            return jar
        jar.unlink()
    jar.parent.mkdir(parents=True, exist_ok=True)
    tmp = jar.with_suffix(".tmp")
    print(f"Downloading tla2tools.jar v{TLA_VERSION} from {TLA_URL} ...", file=sys.stderr)
    urllib.request.urlretrieve(TLA_URL, tmp)
    got = sha256_file(tmp)
    if TLA_SHA256 and got != TLA_SHA256:
        tmp.unlink(missing_ok=True)
        raise RuntimeError(f"tla2tools.jar SHA-256 mismatch: expected {TLA_SHA256}, got {got}")
    tmp.replace(jar)
    return jar


def run_tlc(jar: pathlib.Path, cfg: str) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory(prefix="codearch-tlc-") as tmp:
        work_dir = pathlib.Path(tmp)
        spec_copy = work_dir / "Freshness.tla"
        cfg_copy = work_dir / cfg
        shutil.copy2(FORMAL_DIR / "Freshness.tla", spec_copy)
        shutil.copy2(FORMAL_DIR / cfg, cfg_copy)
        cmd = [
            "java",
            "-XX:+UseParallelGC",
            "-cp",
            str(jar),
            "tlc2.TLC",
            "-cleanup",
            "-workers",
            "auto",
            "-metadir",
            str(work_dir / "meta"),
            "-config",
            str(cfg_copy),
            str(spec_copy),
        ]
        return subprocess.run(cmd, cwd=work_dir, capture_output=True, text=True, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="Run TLC model checker for codearch freshness lifecycle")
    parser.add_argument("--jar", type=pathlib.Path, default=None)
    parser.add_argument("--verify-bugs", action="store_true", help="Also run broken variants and assert they fail")
    args = parser.parse_args()

    jar = ensure_tla2tools(args.jar)

    print("=== Running TLC: Freshness.cfg (real design) ===")
    res = run_tlc(jar, "Freshness.cfg")
    print(res.stdout)
    if res.returncode != 0:
        print(res.stderr, file=sys.stderr)
        return res.returncode

    if args.verify_bugs:
        variants = [
            ("FreshnessBugSwapPublish.cfg", "PublishOrderSafe"),
            ("FreshnessBugSkipLock.cfg", "RebuildRequiresLock"),
            ("FreshnessStaleStealFinding.cfg", "RebuildRequiresLock"),
        ]
        for cfg, expected_inv in variants:
            print(f"=== Running TLC broken/finding variant: {cfg} (expecting {expected_inv} violation) ===")
            bres = run_tlc(jar, cfg)
            combined = bres.stdout + "\n" + bres.stderr
            if bres.returncode == 0 or expected_inv not in combined:
                print(f"ERROR: {cfg} did NOT fail with expected invariant {expected_inv}!", file=sys.stderr)
                print(combined, file=sys.stderr)
                return 1
            for line in bres.stdout.splitlines():
                if any(k in line for k in ("Error:", "Invariant", "State ", "states generated", "Finished")):
                    print("  " + line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
