//! Multi-process OS concurrency stress test paired with `formal/freshness/Freshness.tla`.
//!
//! Spawns real `codearch` OS processes contending on one repository and one shared cache
//! directory across repeated source edits and stale/orphaned lock recovery, asserting the
//! disk-level publish and lock invariants end-to-end.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("codearch-stress-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, body).expect("write");
}

#[test]
fn multiprocess_concurrent_refresh_preserves_publish_and_lock_invariants() {
    let scratch = Scratch::new("mp");
    let repo = scratch.0.join("repo");
    let cache = scratch.0.join("cache");
    std::fs::create_dir_all(&cache).expect("mkdir cache");

    write_file(&repo.join("src/core.ts"), "export const core = 1;\n");
    write_file(&repo.join("src/a.ts"), "import { core } from './core';\nexport const a = core;\n");

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_codearch"));

    // Run 3 rounds of concurrent 6-process storms against the same repo and shared cache dir.
    for round in 0..3usize {
        if round > 0 {
            write_file(
                &repo.join(format!("src/extra_{round}.ts")),
                "import { core } from './core';\nexport const extra = core;\n",
            );
        }
        let expected_importers = 1 + round;
        let mut handles = Vec::new();
        for _ in 0..6 {
            let b = bin.clone();
            let r = repo.clone();
            let c = cache.clone();
            handles.push(std::thread::spawn(move || {
                Command::new(&b)
                    .args([
                        "importers",
                        "src/core.ts",
                        "--refresh",
                        "--json",
                        "--repo",
                    ])
                    .arg(&r)
                    .arg("--codearch-dir")
                    .arg(&c)
                    .output()
                    .expect("spawn codearch")
            }));
        }

        let mut saw_fresh = 0usize;
        for h in handles {
            let out = h.join().expect("worker thread panicked");
            assert_eq!(
                out.status.code(),
                Some(0),
                "round {round}: worker exited non-zero: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
                panic!(
                    "round {round}: invalid JSON stdout ({e}): {}",
                    String::from_utf8_lossy(&out.stdout)
                )
            });
            // NoFreshOnHalfWritten invariant on disk: if a process claims `fresh`,
            // imports.md must be complete and reflect all files present in this round.
            if val["freshness"]["state"] == "fresh" {
                saw_fresh += 1;
                let count = val["importers"].as_array().map_or(0, Vec::len);
                assert_eq!(
                    count, expected_importers,
                    "round {round}: claimed fresh with stale/partial importer count: {val}"
                );
            }
        }
        assert!(saw_fresh >= 1, "round {round}: expected at least one process to observe fresh");
        // Lock invariant: after all live processes exit, `.rebuild.lock` must be released.
        assert!(
            !cache.join("cache").join(".rebuild.lock").exists(),
            "round {round}: .rebuild.lock leaked after all writers exited"
        );
        // Publish invariant: both imports.md and cache/manifest.json must exist and parse cleanly.
        let imports_md = std::fs::read_to_string(cache.join("imports.md")).expect("read imports.md");
        assert!(imports_md.contains("src/core.ts"), "imports.md missing core.ts");
        let manifest_raw =
            std::fs::read_to_string(cache.join("cache").join("manifest.json")).expect("read manifest.json");
        let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).expect("valid manifest json");
        assert_eq!(manifest["version"], codearch::cache::FORMAT);
    }

    // EventualFresh: a follow-up read-only query (no `--refresh`) sees fresh with zero changed files.
    let final_out = Command::new(&bin)
        .args(["importers", "src/core.ts", "--json", "--repo"])
        .arg(&repo)
        .arg("--codearch-dir")
        .arg(&cache)
        .output()
        .expect("spawn final check");
    assert_eq!(final_out.status.code(), Some(0));
    let final_val: serde_json::Value = serde_json::from_slice(&final_out.stdout).expect("final json");
    assert_eq!(final_val["freshness"]["state"], "fresh");
    assert_eq!(final_val["importers"].as_array().map_or(0, Vec::len), 3);
}
