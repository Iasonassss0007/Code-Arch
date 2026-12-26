//! Incremental cache.
//!
//! Job    Remember stage results across runs so a re-run after a small
//!        change skips the slow stages instead of redoing them.
//! In     `.codearch/cache/store.json` from the previous run (if any)
//! Out    Updated store, written atomically (tmp + rename)
//! Fails  Missing, corrupt, or version-mismatched store -> empty cache.
//!        The run continues uncached; a cache can only save time, never
//!        change output, because hits reproduce stored values bit-for-bit.
//!
//! What is keyed on what, and why it is sound:
//!
//! ```text
//! files   (mtime_ns, size) match -> reuse stored hash without reading;
//!         read on miss, then (hash) hit -> reuse stored parse without
//!         parsing. mtime+size trust is the standard make-class tradeoff,
//!         documented in the M5 spec.
//! git     HEAD sha match -> reuse stored pairs/churn mapped through the
//!         current inventory (missing paths dropped). History is a pure
//!         function of HEAD, so same HEAD means same signal.
//! ```

use crate::parse::FileParse;
use crate::types::{FileClass, Language};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// Bump when the stored shapes change. A mismatch ignores the store
/// wholesale rather than migrating it: caches are expendable, maps are not.
/// v2: the M6-lite summary guard — labels stored under the name-only guard
/// must regenerate, never serve.
/// v3: `FileParse` gains `urls` — parses stored without contract evidence
/// must re-parse, never serve stale.
/// v4: `FileParse` gains route evidence (`routes`, `url_segments`, `http`,
/// `extends`) for `contract::route_join`.
/// v5: `FileParse` gains `url_segment_seqs` (per-literal segment sequences
/// for most-specific-wins in `route_join`).
/// v6: `http` no longer set by a base-URL config name alone; cached flags
/// from v5 would keep the old answer.
/// v7: the local-model label cache (`labels_llm`) is removed with the model
/// labeler.
/// v8: `FileParse` gains `py_members` (`from X import name` candidates);
/// v7 parses would serve without them and drop those edges.
/// v10: `FileParse` gains `includes` (cross-file Django `include()` prefixes).
/// A stored parse without them would serve routes without those prefixes.
/// v11: `Store` gains `configs` (mtime and size of manifests the index reads).
/// A v10 store has no config stats, so freshness must say unknown rather than
/// treat a changed tsconfig as fresh.
/// v12: `FileParse` gains FastAPI/Flask router prefix/include evidence and
/// `Store` gains `unreadable` file stats plus the fast `manifest.json` sidecar.
/// v13: `FileParse` gains JS/TS backend route declarations and router mounts
/// (Express, Hono, Fastify, NestJS) plus Next.js file-system routes.
/// v14: `FileParse` gains import/re-export symbol bindings and `default_export`,
/// and `cache/symbols.json` stores resolved symbol edges for symbol-level importers.
/// v15: `FileParse` gains `type_only_specs`, `Route` gains HTTP `method`,
/// `FileParse` gains structured frontend HTTP calls and Python constant prefixes,
/// and `cache/symbols.json` stores `type_only_edges` for runtime cycle filtering.
/// v16: `Route` and `FrontendCall` gain parameter `shape`, generated OpenAPI TS/JS
/// client files stay `FileClass::Source`, and `called_names` records `Class.method`.
/// v17: adds Go (`Language::Go`, `go_package`, `go_imports`, `go_selectors`) and
/// Rust (`Language::Rust`, `mod`/`use`/`pub use` + Axum/Actix/Rocket routes).
pub const FORMAT: u32 = 21;

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct StoredFile {
    pub mtime_ns: u64,
    pub size: u64,
    pub hash: String,
    pub loc: usize,
    pub class: FileClass,
    pub language: Language,
    pub parse: FileParse,
    /// Content hash `parse` was built from. A crash between inventory (which
    /// refreshes `hash`) and parse must not validate a stale parse: only a
    /// matching pair is a hit.
    pub parse_hash: String,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct StoredGit {
    pub head: String,
    pub pairs: Vec<(String, String, f64)>,
    pub churn: Vec<(String, usize)>,
    pub commits_read: usize,
}

/// Memoized split verdict: same fingerprint, same decision, without
/// rebuilding the flat map to measure it again. The fingerprint covers
/// everything the verdict can depend on — file set and contents, git HEAD,
/// budget, domain cap, seed, labeler — so reuse is exact, not heuristic.
/// Any change re-probes; determinism makes the re-probe agree with history.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct SplitDecision {
    pub fingerprint: String,
    pub split: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConfigStat {
    pub mtime_ns: u64,
    pub size: u64,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Store {
    pub version: u32,
    pub files: HashMap<String, StoredFile>,
    #[serde(default)]
    pub configs: HashMap<String, ConfigStat>,
    /// Source-extension files (<= MAX_SOURCE_BYTES) that could not be read as
    /// UTF-8. Tracked so freshness does not permanently report them as stale.
    #[serde(default)]
    pub unreadable: HashMap<String, ConfigStat>,
    pub git: Option<StoredGit>,
    pub split_decision: Option<SplitDecision>,
}

/// Lightweight sidecar (`cache/manifest.json`) written beside `store.json` so
/// freshness checks and zero-edge membership queries avoid deserializing the
/// full AST cache on every lookup.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub files: BTreeMap<String, ConfigStat>,
    #[serde(default)]
    pub configs: BTreeMap<String, ConfigStat>,
    #[serde(default)]
    pub analyzed: Vec<String>,
}

impl Manifest {
    pub fn load(dir: &Path) -> Option<Manifest> {
        let text = std::fs::read_to_string(dir.join("cache").join("manifest.json")).ok()?;
        let manifest: Manifest = serde_json::from_str(&text).ok()?;
        if manifest.version != FORMAT || manifest.files.is_empty() {
            return None;
        }
        Some(manifest)
    }
}

/// Resolved symbol-level import or barrel re-export edge targeting a file.
#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct SymbolEdge {
    pub from: String,
    pub imported: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct BrokenImport {
    pub file: String,
    pub line: usize,
    pub specifier: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct UnmatchedCall {
    pub file: String,
    pub line: usize,
    pub method: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepts: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApiGaps {
    pub has_routes: bool,
    pub unmatched_calls: Vec<UnmatchedCall>,
    pub unchecked_calls: Vec<UnmatchedCall>,
}

/// Compact sidecar (`cache/symbols.json`) written beside `manifest.json` so
/// symbol-level `importers(path, symbol)` queries trace barrel re-exports without
/// deserializing the full AST cache or changing `imports.md`.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SymbolIndex {
    pub version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_exports: BTreeMap<String, String>,
    #[serde(default)]
    pub incoming: BTreeMap<String, Vec<SymbolEdge>>,
    /// Forward edges (`from -> [to]`) that exist ONLY via TypeScript `import type` / `export type`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub type_only_edges: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub broken_imports: Vec<BrokenImport>,
    #[serde(default)]
    pub api_gaps: ApiGaps,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub packages: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub package_paths: BTreeSet<String>,
}

impl SymbolIndex {
    pub fn load(dir: &Path) -> Option<SymbolIndex> {
        let text = std::fs::read_to_string(dir.join("cache").join("symbols.json")).ok()?;
        let idx: SymbolIndex = serde_json::from_str(&text).ok()?;
        if idx.version != FORMAT {
            return None;
        }
        Some(idx)
    }

    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir)?;
        let text = serde_json::to_string(self)?;
        write_atomic(&cache_dir.join("symbols.json"), &text)
    }
}

impl Store {
    pub fn load(dir: &Path) -> Store {
        let path = dir.join("cache").join("store.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Store::empty();
        };
        let Ok(store) = serde_json::from_str::<Store>(&text) else {
            return Store::empty();
        };
        if store.version != FORMAT {
            return Store::empty();
        }
        store
    }

    /// An empty store that still saves as the current format. `Default`
    /// would write version 0, which the next load would reject — the cache
    /// would never engage across runs. Separate constructor, one invariant.
    pub fn empty() -> Store {
        Store {
            version: FORMAT,
            ..Default::default()
        }
    }

    pub fn to_manifest(&self) -> Manifest {
        let mut files: BTreeMap<String, ConfigStat> = self
            .files
            .iter()
            .map(|(path, f)| {
                (
                    path.clone(),
                    ConfigStat {
                        mtime_ns: f.mtime_ns,
                        size: f.size,
                    },
                )
            })
            .collect();
        for (path, stat) in &self.unreadable {
            files.entry(path.clone()).or_insert(*stat);
        }
        let configs: BTreeMap<String, ConfigStat> = self
            .configs
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let mut analyzed: Vec<String> = self
            .files
            .iter()
            .filter(|(_, f)| f.class.is_analyzed())
            .map(|(path, _)| path.clone())
            .collect();
        analyzed.sort();
        Manifest {
            version: self.version,
            files,
            configs,
            analyzed,
        }
    }

    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir)?;
        let text = serde_json::to_string(self)?;
        write_atomic(&cache_dir.join("store.json"), &text)?;
        let manifest_text = serde_json::to_string(&self.to_manifest())?;
        write_atomic(&cache_dir.join("manifest.json"), &manifest_text)?;
        // The cache must never be committed: it is machine-local derived
        // data. Created if absent, never clobbered if the user owns it.
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            let _ = std::fs::write(&ignore, "cache/\n");
        }
        Ok(())
    }
}

/// Write `text` to `path` via a unique sibling temp file and rename. Safe
/// under concurrent writers and resilient to transient Windows sharing locks.
pub fn write_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;

    let mut last_err = None;
    for attempt in 0..4 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 3 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(15 * (attempt + 1)));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last_err.expect("loop failed")).with_context(|| format!("cannot write {}", path.display()))
}

/// Hex SHA-256 of bytes. One hash function for file content and evidence
/// strings alike; hex because JSON carries it opaquely either way.
pub fn sha_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("codearch-cache-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trip_preserves_everything() {
        let dir = tmp("round-trip");
        let mut store = Store {
            version: FORMAT,
            ..Default::default()
        };
        store.files.insert(
            "a.ts".to_string(),
            StoredFile {
                mtime_ns: 7,
                size: 3,
                hash: "abc".to_string(),
                loc: 1,
                class: FileClass::Source,
                language: Language::Ts,
                parse: FileParse::default(),
                parse_hash: String::new(),
            },
        );
        store.git = Some(StoredGit {
            head: "deadbeef".to_string(),
            pairs: vec![("a.ts".to_string(), "b.ts".to_string(), 0.5)],
            churn: vec![("a.ts".to_string(), 2)],
            commits_read: 9,
        });
        store.save(&dir).unwrap();

        let back = Store::load(&dir);
        assert_eq!(back.version, FORMAT);
        assert_eq!(back.files["a.ts"].hash, "abc");
        assert_eq!(back.git.as_ref().unwrap().commits_read, 9);
        // The gitignore is created, not assumed.
        assert!(dir.join(".gitignore").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_corrupt_and_stale_stores_all_read_empty() {
        let dir = tmp("bad-stores");
        assert!(Store::load(&dir).files.is_empty());

        std::fs::create_dir_all(dir.join("cache")).unwrap();
        std::fs::write(dir.join("cache").join("store.json"), "{nope").unwrap();
        assert!(Store::load(&dir).files.is_empty());

        let stale = Store {
            version: FORMAT + 1,
            ..Default::default()
        };
        let text = serde_json::to_string(&stale).unwrap();
        std::fs::write(dir.join("cache").join("store.json"), text).unwrap();
        assert!(Store::load(&dir).files.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_gitignore_is_never_clobbered() {
        let dir = tmp("gitignore");
        std::fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
        Store::default().save(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "dist/\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha_is_stable_and_sized() {
        assert_eq!(sha_hex(b"a"), sha_hex(b"a"));
        assert_ne!(sha_hex(b"a"), sha_hex(b"b"));
        assert_eq!(sha_hex(b"a").len(), 64);
    }
}
