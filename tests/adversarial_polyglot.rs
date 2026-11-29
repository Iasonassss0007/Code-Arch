use codearch::freshness::{self, State};
use codearch::query;
use codearch::Options;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "codearch-adv-{}-{name}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Scratch { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, content).unwrap();
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, bytes).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_index(root: &Path, map: bool) -> codearch::RunReport {
    let opts = Options {
        root: root.to_path_buf(),
        map,
        no_git: true,
        ..Options::default()
    };
    codearch::run(&opts).expect("codearch::run should succeed on adversarial fixture")
}

/// Adversarial fixture 1: Circular re-exports, self-imports, circular tsconfig extends,
/// and transitive importer BFS on cyclic graphs.
#[test]
fn adversarial_circular_reexports_and_tsconfig_cycles() {
    let fx = Scratch::new("cycles");
    // Mutual circular tsconfig.json extends cycle.
    fx.write(
        "tsconfig.json",
        r#"{"extends":"./tsconfig.b.json","compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
    );
    fx.write("tsconfig.b.json", r#"{"extends":"./tsconfig.json"}"#);

    // 3-way circular barrel re-exports + self-import.
    fx.write(
        "src/a.ts",
        "export * from './b';\nimport './a';\nexport const A = 1;\n",
    );
    fx.write(
        "src/b.ts",
        "export { C } from '@/c';\nexport const B = 2;\n",
    );
    fx.write(
        "src/c.ts",
        "export { A } from './a';\nexport const C = 3;\n",
    );
    // Python mutual relative import cycle.
    fx.write("pkg/__init__.py", "from . import alpha, beta\n");
    fx.write("pkg/alpha.py", "from .beta import b_fn\ndef a_fn(): return b_fn()\n");
    fx.write("pkg/beta.py", "from .alpha import a_fn\ndef b_fn(): return a_fn()\n");

    let report = run_index(&fx.path, true);
    assert!((0.0..=1.0).contains(&report.resolution_rate));
    assert!((0.0..=1.0).contains(&report.confidence));
    assert_eq!(report.unresolved, 0, "valid cyclic imports should all resolve");

    let md = std::fs::read_to_string(fx.path.join(".codearch/imports.md")).unwrap();
    let idx = query::parse_imports(&md);

    // Transitive importers of `src/a.ts` must terminate, exclude `src/a.ts` itself,
    // and report exact shortest hop counts: c.ts at depth 1, b.ts at depth 2.
    let imps = query::importers(&idx, "src/a.ts", None);
    assert_eq!(
        imps,
        vec![("src/c.ts".to_string(), 1), ("src/b.ts".to_string(), 2)]
    );

    // Self-import must never appear in imports.md.
    assert!(
        !idx.get("src/a.ts")
            .is_some_and(|v| v.contains(&"src/a.ts".to_string())),
        "self-import leaked into imports.md"
    );
}

/// Adversarial fixture 2: Malformed imports, empty specifiers, query-only specifiers,
/// root-escaping relative paths, broken syntax, and non-UTF8 sibling files.
#[test]
fn adversarial_malformed_imports_and_non_utf8() {
    let fx = Scratch::new("malformed");
    fx.write(
        "tsconfig.json",
        r#"{"compilerOptions":{"baseUrl":"."}}"#,
    );
    fx.write("index.ts", "export const rootIndex = true;\n");
    fx.write(
        "src/broken.ts",
        r#"
import "";
import "?raw";
import "../../../../../etc/passwd";
import { good } from "./good";
import { broken from "./unterminated
export const x = good;
"#,
    );
    fx.write("src/good.ts", "export const good = 42;\n");
    fx.write(
        "backend/bad.py",
        "from .....too_deep import nope\nfrom . import missing_mod\nimport os\ndef ok(): pass\n",
    );
    // Non-UTF8 file alongside valid sources.
    fx.write_bytes("src/latin1.js", &[0x2f, 0x2f, 0x20, 0xff, 0xfe, 0x0a]);

    let report = run_index(&fx.path, true);
    assert!((0.0..=1.0).contains(&report.resolution_rate));
    assert!((0.0..=1.0).contains(&report.confidence));

    // Empty and query-only specifiers must NOT resolve to root `index.ts`.
    let md = std::fs::read_to_string(fx.path.join(".codearch/imports.md")).unwrap();
    let idx = query::parse_imports(&md);
    assert!(
        !idx.get("index.ts")
            .is_some_and(|v| v.contains(&"src/broken.ts".to_string())),
        "malformed empty/query-only import must not resolve to root index.ts: {idx:?}"
    );
    // Valid import in the same file still resolves.
    assert!(
        idx.get("src/good.ts")
            .is_some_and(|v| v.contains(&"src/broken.ts".to_string())),
        "valid sibling import in src/broken.ts should still resolve: {idx:?}"
    );

    // Non-UTF8 file must not keep freshness permanently stale.
    let f = freshness::check(&fx.path, &fx.path.join(".codearch"));
    assert_eq!(f.state, State::Fresh, "changed: {:?}", f.changed);
}

/// Adversarial fixture 3: Circular Django `include()` routes + circular TS class inheritance +
/// broken/ambiguous contracts + same-file duplicate definitions.
#[test]
fn adversarial_cyclic_routes_and_broken_contracts() {
    let fx = Scratch::new("broken-contracts");
    // Mutual 2-file Django `include()` cycle with TWO includes each (exponential if unguarded!).
    fx.write(
        "alpha/urls.py",
        r#"
urlpatterns = [
    path('a1/', include('beta.urls')),
    path('a2/', include('beta.urls')),
    path('items/', ItemView.as_view()),
    path('ambig/', AmbigView.as_view()),
    path('cond/', CondView.as_view()),
]
"#,
    );
    fx.write(
        "beta/urls.py",
        r#"
urlpatterns = [
    path('b1/', include('alpha.urls')),
    path('b2/', include('alpha.urls')),
    path('orders/', OrderView.as_view()),
]
"#,
    );
    // AmbigView is defined in TWO DIFFERENT files -> truly ambiguous, must be skipped.
    // CondView is defined TWICE in the SAME file (conditional branch) -> NOT ambiguous!
    fx.write(
        "alpha/views.py",
        r#"
class ItemView:
    pass

class AmbigView:
    pass

if True:
    class CondView:
        pass
else:
    class CondView:
        pass
"#,
    );
    fx.write(
        "beta/views.py",
        r#"
class OrderView:
    pass

class AmbigView:
    pass
"#,
    );

    // Circular TS inheritance: CycleA extends CycleB, CycleB extends CycleA (no HTTP -> neither is caller).
    fx.write(
        "ui/cycle_a.ts",
        "export class CycleA extends CycleB { path = 'items'; }\n",
    );
    fx.write(
        "ui/cycle_b.ts",
        "export class CycleB extends CycleA { path = 'orders'; }\n",
    );
    // Valid HTTP caller for ItemView, CondView, and AmbigView (AmbigView must be dropped).
    fx.write(
        "ui/client.ts",
        r#"
export function loadAll() {
    fetch('/a1/orders');
    fetch('/items');
    fetch('/cond');
    fetch('/ambig');
}
"#,
    );
    // Test file must never be listed as a route caller.
    fx.write(
        "ui/client.spec.ts",
        "export function testIt() { fetch('/orders'); }\n",
    );

    let report = run_index(&fx.path, true);
    assert!((0.0..=1.0).contains(&report.resolution_rate));
    assert!((0.0..=1.0).contains(&report.confidence));

    let routes_md = std::fs::read_to_string(fx.path.join(".codearch/routes.md")).unwrap();
    let parsed_routes = query::parse_routes(&routes_md);

    // AmbigView must NOT appear (defined in two different files, neither is alpha/urls.py).
    assert!(
        !parsed_routes.contains_key("AmbigView"),
        "cross-file ambiguous view must be skipped: {parsed_routes:?}"
    );
    // CondView MUST appear (defined twice in the same file, not ambiguous across files).
    assert!(
        parsed_routes.contains_key("CondView"),
        "same-file conditional view must still link: {parsed_routes:?}"
    );
    // CycleA / CycleB / client.spec.ts must NEVER appear as callers.
    for entries in parsed_routes.values() {
        for e in entries {
            for c in &e.callers {
                assert_ne!(c, "ui/cycle_a.ts");
                assert_ne!(c, "ui/cycle_b.ts");
                assert_ne!(c, "ui/client.spec.ts");
            }
            // No cyclic repeated-prefix route segments (e.g. `a1/b1/a1/...`).
            for r in &e.routes {
                let segs: Vec<&str> = r.split('/').collect();
                assert!(
                    segs.len() <= 2,
                    "cyclic repeated-prefix route leaked into routes.md: {r}"
                );
            }
        }
    }
}

/// Adversarial fixture 4: Stale & corrupted caches (corrupt manifest, corrupt store,
/// wrong version, missing imports.md, config invalidation, read-only guarantee).
#[test]
fn adversarial_stale_and_corrupt_caches() {
    let fx = Scratch::new("caches");
    fx.write("tsconfig.json", r#"{"compilerOptions":{"baseUrl":"."}}"#);
    fx.write("src/a.ts", "export const a = 1;\n");
    fx.write("src/b.ts", "import { a } from 'src/a';\nexport const b = a;\n");

    let dir = fx.path.join(".codearch");
    run_index(&fx.path, false);
    assert_eq!(freshness::check(&fx.path, &dir).state, State::Fresh);

    // 1. Corrupt `manifest.json` only -> falls back to `store.json` and stays Fresh.
    std::fs::write(dir.join("cache/manifest.json"), "{corrupt json").unwrap();
    assert_eq!(freshness::check(&fx.path, &dir).state, State::Fresh);

    // 2. Corrupt `store.json` as well -> reports Unknown (no panic).
    std::fs::write(dir.join("cache/store.json"), "not json at all").unwrap();
    let unk = freshness::check(&fx.path, &dir);
    assert_eq!(unk.state, State::Unknown);
    assert_eq!(unk.changed_count, 0);
    assert!(unk.changed.is_empty());

    // 3. `resolve(..., true)` recovers from total cache corruption to Fresh.
    let rec = freshness::resolve(&fx.path, &dir, true);
    assert_eq!(rec.state, State::Fresh);
    assert!(rec.refreshed);

    // 4. Delete `imports.md` while leaving valid cache -> must NOT report Fresh; rebuild restores it.
    std::fs::remove_file(dir.join("imports.md")).unwrap();
    let missing_idx = freshness::check(&fx.path, &dir);
    assert_eq!(missing_idx.state, State::Unknown);
    let rebuilt = freshness::resolve(&fx.path, &dir, true);
    assert_eq!(rebuilt.state, State::Fresh);
    assert!(rebuilt.refreshed);
    assert!(dir.join("imports.md").is_file());

    // 5. Mutate `tsconfig.json` -> Stale, and `resolve(..., false)` does not rewrite index.
    let imports_before = std::fs::read(dir.join("imports.md")).unwrap();
    fx.write(
        "tsconfig.json",
        r#"{"compilerOptions":{"baseUrl":"src"}}"#,
    );
    let stale = freshness::resolve(&fx.path, &dir, false);
    assert_eq!(stale.state, State::Stale);
    assert!(!stale.refreshed);
    assert!(stale.changed.iter().any(|p| p == "tsconfig.json"));
    assert_eq!(std::fs::read(dir.join("imports.md")).unwrap(), imports_before);
}
