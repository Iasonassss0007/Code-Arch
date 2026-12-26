//! Index freshness checks and safe advisory-locked auto-rebuilds.

use crate::{cache, inventory, query, Options};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

const MAX_LISTED: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Fresh,
    Stale,
    Unknown,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Fresh => "fresh",
            State::Stale => "stale",
            State::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Freshness {
    pub state: State,
    pub index_age_minutes: Option<u64>,
    pub changed_count: usize,
    pub changed: Vec<String>,
    pub refreshed: bool,
    pub refresh_error: Option<String>,
}

#[derive(serde::Deserialize)]
struct LightStore {
    version: u32,
    files: HashMap<String, cache::ConfigStat>,
    #[serde(default)]
    configs: HashMap<String, cache::ConfigStat>,
    #[serde(default)]
    unreadable: HashMap<String, cache::ConfigStat>,
}

type SigMap = HashMap<String, (u64, u64)>;

fn to_sig_map(iter: impl IntoIterator<Item = (String, cache::ConfigStat)>) -> SigMap {
    iter.into_iter().map(|(p, f)| (p, (f.mtime_ns, f.size))).collect()
}

fn stored_stats(dir: &Path) -> Option<(SigMap, SigMap)> {
    if let Some(m) = cache::Manifest::load(dir) {
        return Some((to_sig_map(m.files), to_sig_map(m.configs)));
    }
    let store: LightStore = serde_json::from_str(&std::fs::read_to_string(dir.join("cache").join("store.json")).ok()?).ok()?;
    if store.version != cache::FORMAT || (store.files.is_empty() && store.unreadable.is_empty()) {
        return None;
    }
    let mut sources = to_sig_map(store.files);
    for (p, f) in store.unreadable {
        sources.entry(p).or_insert((f.mtime_ns, f.size));
    }
    Some((sources, to_sig_map(store.configs)))
}

fn changed_paths(stored: &SigMap, current: &SigMap) -> Vec<String> {
    current
        .iter()
        .filter(|(p, sig)| stored.get(*p) != Some(*sig))
        .map(|(p, _)| p.clone())
        .chain(stored.keys().filter(|p| !current.contains_key(*p)).cloned())
        .collect()
}

pub fn check(repo: &Path, dir: &Path) -> Freshness {
    let mut out = Freshness {
        state: State::Unknown,
        index_age_minutes: query::index_age_minutes(dir, "imports.md"),
        changed_count: 0,
        changed: Vec::new(),
        refreshed: false,
        refresh_error: None,
    };
    if !dir.join("imports.md").is_file() {
        return out;
    }
    let (Some((stored_sources, stored_configs)), Ok(current)) = (stored_stats(dir), inventory::stat_snapshot(repo)) else {
        return out;
    };
    let mut changed = changed_paths(&stored_sources, &current.sources);
    changed.extend(changed_paths(&stored_configs, &current.configs));
    changed.sort();
    changed.dedup();
    out.changed_count = changed.len();
    changed.truncate(MAX_LISTED);
    out.changed = changed;
    out.state = if out.changed_count == 0 { State::Fresh } else { State::Stale };
    out
}

pub fn rebuild(repo: &Path, dir: &Path) -> anyhow::Result<()> {
    crate::run(&Options { root: repo.to_path_buf(), codearch_dir: Some(dir.to_path_buf()), map: false, ..Options::default() }).map(|_| ())
}

const DEFAULT_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
const STALE_LOCK_AGE: std::time::Duration = std::time::Duration::from_secs(60);
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(50);

struct RebuildLock(std::path::PathBuf);
impl Drop for RebuildLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

enum LockOutcome {
    Acquired(RebuildLock),
    Contended,
    IoError(String),
}

fn acquire_rebuild_lock(
    dir: &Path,
    max_wait: std::time::Duration,
    stale_after: std::time::Duration,
) -> LockOutcome {
    let cache_dir = dir.join("cache");
    if let Err(e) = std::fs::create_dir_all(&cache_dir) {
        return LockOutcome::IoError(e.to_string());
    }
    let lock_path = cache_dir.join(".rebuild.lock");
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        match std::fs::OpenOptions::new().create_new(true).write(true).open(&lock_path) {
            Ok(mut f) => {
                use std::io::Write;
                let _ = writeln!(f, "pid={}", std::process::id());
                return LockOutcome::Acquired(RebuildLock(lock_path));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::metadata(&lock_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| std::time::SystemTime::now().duration_since(m).ok())
                    .is_some_and(|age| age > stale_after)
                {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                if std::time::Instant::now() >= deadline {
                    return LockOutcome::Contended;
                }
                std::thread::sleep(LOCK_POLL);
            }
            // On Windows, opening a lock file while a peer is unlinking it can
            // transiently return PermissionDenied (STATUS_DELETE_PENDING).
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if std::time::Instant::now() >= deadline {
                    return LockOutcome::IoError(e.to_string());
                }
                std::thread::sleep(LOCK_POLL);
            }
            Err(e) => return LockOutcome::IoError(e.to_string()),
        }
    }
}

pub fn resolve(repo: &Path, dir: &Path, allow_rebuild: bool) -> Freshness {
    resolve_with_wait(repo, dir, allow_rebuild, DEFAULT_LOCK_WAIT)
}

fn resolve_with_wait(repo: &Path, dir: &Path, allow_rebuild: bool, max_wait: std::time::Duration) -> Freshness {
    let mut found = check(repo, dir);
    if !allow_rebuild || found.state == State::Fresh {
        return found;
    }
    let _lock = match acquire_rebuild_lock(dir, max_wait, STALE_LOCK_AGE) {
        LockOutcome::Acquired(lock) => lock,
        LockOutcome::Contended => {
            found = check(repo, dir);
            if found.state != State::Fresh {
                found.refresh_error = Some("index rebuild already in progress by another process".into());
            }
            return found;
        }
        LockOutcome::IoError(e) => {
            found.refresh_error = Some(format!("cannot acquire rebuild lock: {e}"));
            return found;
        }
    };
    found = check(repo, dir);
    if found.state == State::Fresh {
        return found;
    }
    match rebuild(repo, dir) {
        Ok(()) => {
            found = check(repo, dir);
            found.refreshed = true;
        }
        Err(e) => found.refresh_error = Some(format!("{e:#}")),
    }
    found
}

impl Freshness {
    pub fn is_fresh(&self) -> bool {
        self.state == State::Fresh
    }

    pub fn is_stale(&self) -> bool {
        self.state == State::Stale
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({"state": self.state.as_str(), "changed_count": self.changed_count, "changed": self.changed});
        if let Some(age) = self.index_age_minutes { out["index_age_minutes"] = json!(age); }
        if self.refreshed { out["refreshed"] = json!(true); }
        if let Some(e) = &self.refresh_error { out["refresh_error"] = json!(e); }
        out
    }

    pub fn summary_line(&self) -> String {
        let mut line = match self.state {
            State::Fresh if self.refreshed => "index: rebuilt just now, fresh".into(),
            State::Fresh => "index: fresh".into(),
            State::Stale => {
                let noun = if self.changed_count == 1 { "file" } else { "files" };
                let ex = self.changed.first().map(|p| format!(", e.g. {p}")).unwrap_or_default();
                format!("index: stale ({} {noun} changed{ex})", self.changed_count)
            }
            State::Unknown => "index: freshness unknown".into(),
        };
        if !self.refreshed
            && let Some(age) = self.index_age_minutes
        {
            line.push_str(&format!(", written {age} min ago"));
        }
        if self.state != State::Fresh {
            line.push_str("; run codearch");
        }
        if let Some(e) = &self.refresh_error {
            line.push_str(&format!("; rebuild failed: {e}"));
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture {
        tmp: PathBuf,
        repo: PathBuf,
        dir: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let tmp = std::env::temp_dir().join(format!("codearch-fresh-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            let repo = tmp.join("repo");
            std::fs::create_dir_all(repo.join("src")).unwrap();
            std::fs::write(repo.join("src/a.ts"), "export const a = 1;\n").unwrap();
            std::fs::write(repo.join("src/b.ts"), "import { a } from \"./a\";\nexport const b = a;\n").unwrap();
            Fixture { dir: tmp.join("state"), tmp, repo }
        }
        fn write(&self, rel: &str, text: &str) {
            let p = self.repo.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        fn index(&self) {
            rebuild(&self.repo, &self.dir).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    #[test]
    fn lifecycle_add_edit_delete_cap_and_rebuild() {
        let fx = Fixture::new("lifecycle");
        assert_eq!(resolve(&fx.repo, &fx.dir, false).state, State::Unknown);
        assert!(!fx.dir.exists());
        let first = resolve(&fx.repo, &fx.dir, true);
        assert!(first.state == State::Fresh && first.refreshed && fx.dir.join("imports.md").is_file());
        fx.write("src/a.ts", "export const a = 12345;\n");
        let edited = check(&fx.repo, &fx.dir);
        assert_eq!((edited.state, edited.changed_count), (State::Stale, 1));
        assert_eq!(resolve(&fx.repo, &fx.dir, true).state, State::Fresh);
        std::fs::remove_file(fx.repo.join("src/b.ts")).unwrap();
        assert_eq!(check(&fx.repo, &fx.dir).changed, vec!["src/b.ts"]);
        for i in 0..7 {
            fx.write(&format!("src/n{i}.ts"), "export {};\n");
        }
        let capped = check(&fx.repo, &fx.dir);
        assert_eq!((capped.changed_count, capped.changed.len()), (8, MAX_LISTED));
    }

    #[test]
    fn configs_extends_non_utf8_old_cache_and_failure() {
        let fx = Fixture::new("configs");
        fx.write("tsconfig.json", r#"{"extends":"./tsconfig.base.json"}"#);
        fx.write("tsconfig.base.json", r#"{"compilerOptions":{"paths":{"@x/*":["src/*"]}}}"#);
        fx.write("package.json", r#"{"name":"app"}"#);
        fx.write("requirements.txt", "django==4.2\n");
        std::fs::write(fx.repo.join("src/latin1.js"), [0x2f, 0x2f, 0x20, 0xff, 0xfe, 0x0a]).unwrap();
        fx.index();
        assert_eq!(check(&fx.repo, &fx.dir).state, State::Fresh);
        fx.write("requirements.txt", "django==5.0\n");
        assert_eq!(check(&fx.repo, &fx.dir).state, State::Fresh);
        fx.write("tsconfig.base.json", r#"{"compilerOptions":{"paths":{"@x/*":["other/*"]}}}"#);
        assert!(check(&fx.repo, &fx.dir).changed.contains(&"tsconfig.base.json".to_string()));
        fx.index();
        let _ = std::fs::remove_file(fx.dir.join("cache/manifest.json"));
        let store_path = fx.dir.join("cache/store.json");
        let old = std::fs::read_to_string(&store_path).unwrap().replace(&format!("\"version\":{}", cache::FORMAT), &format!("\"version\":{}", cache::FORMAT - 1));
        std::fs::write(&store_path, old).unwrap();
        assert_eq!(check(&fx.repo, &fx.dir).state, State::Unknown);

        let empty = Fixture::new("fail");
        std::fs::remove_file(empty.repo.join("src/a.ts")).unwrap();
        std::fs::remove_file(empty.repo.join("src/b.ts")).unwrap();
        let fail = resolve(&empty.repo, &empty.dir, true);
        assert!(fail.state == State::Unknown && !fail.refreshed && fail.summary_line().contains("rebuild failed"));
    }

    #[test]
    fn json_shape_and_summary_lines() {
        let stale = Freshness { state: State::Stale, index_age_minutes: Some(42), changed_count: 3, changed: vec!["src/a.ts".into()], refreshed: false, refresh_error: None };
        assert_eq!(stale.to_json(), json!({"state": "stale", "index_age_minutes": 42, "changed_count": 3, "changed": ["src/a.ts"]}));
        assert_eq!(stale.summary_line(), "index: stale (3 files changed, e.g. src/a.ts), written 42 min ago; run codearch");
        assert_eq!(Freshness { state: State::Fresh, changed_count: 0, changed: vec![], ..stale.clone() }.summary_line(), "index: fresh, written 42 min ago");
        assert_eq!(Freshness { state: State::Unknown, index_age_minutes: None, changed_count: 0, changed: vec![], ..stale }.summary_line(), "index: freshness unknown; run codearch");
    }

    #[test]
    fn contended_lock_refuses_unlocked_rebuild() {
        let fx = Fixture::new("contended");
        fx.index();
        let before = std::fs::read(fx.dir.join("imports.md")).unwrap();
        fx.write("src/c.ts", "import { a } from \"./a\";\nexport const c = a;\n");
        let lock_path = fx.dir.join("cache").join(".rebuild.lock");
        std::fs::write(&lock_path, "pid=999999\n").unwrap();

        let res = resolve_with_wait(&fx.repo, &fx.dir, true, std::time::Duration::from_millis(60));
        assert_eq!(res.state, State::Stale);
        assert!(!res.refreshed);
        assert!(
            res.refresh_error.as_deref().is_some_and(|e| e.contains("already in progress")),
            "expected contention error, got: {:?}",
            res.refresh_error
        );
        assert_eq!(std::fs::read(fx.dir.join("imports.md")).unwrap(), before);
        assert!(lock_path.exists(), "must not delete another process's active lock");
    }

    #[test]
    fn concurrent_resolves_share_rebuild_cleanly() {
        let fx = Fixture::new("concurrent");
        fx.index();
        fx.write("src/c.ts", "import { a } from \"./a\";\nexport const c = a;\n");

        let mut handles = Vec::new();
        for _ in 0..4 {
            let repo = fx.repo.clone();
            let dir = fx.dir.clone();
            handles.push(std::thread::spawn(move || resolve(&repo, &dir, true)));
        }
        let results: Vec<Freshness> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for r in &results {
            assert_eq!(r.state, State::Fresh, "unexpected state: {r:?}");
            assert!(r.refresh_error.is_none(), "unexpected error: {r:?}");
        }
        assert!(results.iter().any(|r| r.refreshed));
        let imports = std::fs::read_to_string(fx.dir.join("imports.md")).unwrap();
        assert!(imports.contains("src/c.ts"));
        assert!(!fx.dir.join("cache").join(".rebuild.lock").exists());
        let leftover_tmp = std::fs::read_dir(&fx.dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftover_tmp, "leftover .tmp file after concurrent rebuild");
    }
}
