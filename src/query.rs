//! Query interface — serve the indexes as lookups.
//!
//! Job    Answer `importers`, `deps`, and `callers` lookups from the index
//!        files a previous `codearch` run wrote (`.codearch/imports.md`,
//!        `.codearch/routes.md`). No analysis, no writing: if the files do
//!        not hold what a lookup needs, the lookup reports a miss rather
//!        than re-analyzing.
//! In     Index file text (read by the caller) plus a normalized target.
//! Out    Parsed maps, transitive walks, and rendered answer strings.
//! Fails  Never on content: unparseable lines are skipped the way the eval's
//!        Python readers skip them (a line without the arrow is not an edge).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

/// The arrow separating an imported file from its importers. Same literal
/// the writer (`render::import_index`) emits and the eval's `parse_index`
/// splits on.
const ARROW: &str = " ← ";

/// One `routes.md` section: the backend file defining the view, the route
/// strings listed there, and the frontend callers listed under it. A view
/// name may head several sections, so lookups keep every one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    pub file: String,
    pub routes: Vec<String>,
    pub callers: Vec<String>,
}

/// Reverse import index: imported file -> its direct importers, in file
/// order. Parses only the line shape the writer emits (`path ← a, b`);
/// header and prose lines carry no arrow and are skipped, exactly like the
/// eval's `parse_index`.
pub fn parse_imports(markdown: &str) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for line in markdown.lines() {
        if let Some((target, rest)) = line.split_once(ARROW) {
            out.insert(target.to_string(), rest.split(", ").map(str::to_string).collect());
        }
    }
    out
}

/// Route index: view name -> every section naming that view, in file order.
/// Caller lines mirror the eval's `parse_routes` (`- \`path\``); anything
/// else is skipped.
pub fn parse_routes(markdown: &str) -> BTreeMap<String, Vec<RouteEntry>> {
    let mut out: BTreeMap<String, Vec<RouteEntry>> = BTreeMap::new();
    let mut view: Option<String> = None;
    for line in markdown.lines() {
        if let Some(rest) = line.strip_prefix("## `") {
            view = None;
            if let Some((name, tail)) = rest.split_once('`') {
                // `## \`View\` — \`backend/file.py\``: the defining file is
                // the second backticked span.
                let file = tail.split('`').nth(1).unwrap_or_default().to_string();
                out.entry(name.to_string()).or_default().push(RouteEntry {
                    file,
                    routes: Vec::new(),
                    callers: Vec::new(),
                });
                view = Some(name.to_string());
            }
            continue;
        }
        let Some(name) = view.as_ref() else {
            continue;
        };
        let Some(entries) = out.get_mut(name) else {
            continue;
        };
        // Sections for one view accumulate; the lines belong to the last.
        let Some(entry) = entries.last_mut() else {
            continue;
        };
        if line.starts_with("Routes:") {
            entry.routes = backticked(line);
        } else if line.starts_with("- `") && line.ends_with('`') && line.len() > 4 {
            entry.callers.push(line[3..line.len() - 1].to_string());
        }
    }
    out
}

/// Every backticked span on a line, in order (`Routes: \`a\`, \`b\``).
fn backticked(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        if let Some(end) = rest.find('`') {
            out.push(rest[..end].to_string());
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    out
}

/// Transitive importers with hop counts, ported from the eval's
/// `build_tasks_nav.importers`: breadth-first over the reverse index, each
/// file recorded once at the smallest hop count, the target itself never
/// listed. `max_depth` caps the walk (the eval's walk is unbounded, i.e.
/// `None`). Sorted by (depth, path) for stable output.
pub fn importers(
    index: &BTreeMap<String, Vec<String>>,
    target: &str,
    max_depth: Option<usize>,
) -> Vec<(String, usize)> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = index
        .get(target)
        .map(|v| v.iter().map(|n| (n.clone(), 1)).collect())
        .unwrap_or_default();
    while let Some((node, depth)) = queue.pop_front() {
        if node == target || seen.contains_key(&node) {
            continue;
        }
        if max_depth.is_some_and(|m| depth > m) {
            continue;
        }
        seen.insert(node.clone(), depth);
        if let Some(parents) = index.get(&node) {
            for parent in parents {
                if parent != target && !seen.contains_key(parent) {
                    queue.push_back((parent.clone(), depth + 1));
                }
            }
        }
    }
    let mut out: Vec<(String, usize)> = seen.into_iter().collect();
    out.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    out
}

/// Up to 5 indexed view names containing the query (case-insensitive), in
/// index order. Offered when a `callers` lookup misses.
pub fn suggest_views(index: &BTreeMap<String, Vec<RouteEntry>>, query: &str) -> Vec<String> {
    let q = query.to_lowercase();
    index
        .keys()
        .filter(|v| v.to_lowercase().contains(&q))
        .take(5)
        .cloned()
        .collect()
}

/// `<FILE>` arrives in whatever form an agent has (`src/a.ts`, `./src/a.ts`,
/// `src\a.ts`, an absolute path inside the repo). Normalize to the index's
/// form: repo-relative with `/` separators. A path escaping the repo is an
/// error, not an empty result. Purely lexical except for absolute paths,
/// which are resolved against the canonical repo root.
pub fn normalize_target(repo: &Path, raw: &str) -> Result<String, String> {
    let slashed = raw.replace('\\', "/");
    let rel = slashed.strip_prefix("./").unwrap_or(&slashed);
    let p = Path::new(rel);
    if p.is_absolute() {
        let canon_repo = repo
            .canonicalize()
            .map_err(|e| format!("cannot resolve repository '{}': {e}", repo.display()))?;
        let canon_p = canonicalize_or_ancestor(p)
            .ok_or_else(|| format!("cannot resolve path '{raw}': not found or inaccessible"))?;
        return canon_p
            .strip_prefix(&canon_repo)
            .map_err(|_| format!("path '{raw}' is outside the repository"))
            .map(|r| {
                r.components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/")
            });
    }
    lexical_rel(rel).ok_or_else(|| format!("path '{raw}' is outside the repository"))
}

/// Canonicalize `path` when it exists; if it was deleted/renamed, canonicalize
/// the deepest existing ancestor and lexically append the remaining segments.
fn canonicalize_or_ancestor(path: &Path) -> Option<std::path::PathBuf> {
    if let Ok(c) = path.canonicalize() {
        return Some(c);
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(mut base) = parent.canonicalize() {
            for seg in tail.into_iter().rev() {
                if seg == "." {
                    continue;
                }
                if seg == ".." {
                    if !base.pop() {
                        return None;
                    }
                } else {
                    base.push(seg);
                }
            }
            return Some(base);
        }
        cur = parent;
    }
    None
}

/// Lexically clean a repo-relative path: drop `.`, resolve `..`, reject an
/// escape above the root.
fn lexical_rel(rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for c in rel.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(c),
        }
    }
    Some(parts.join("/"))
}

/// Read an index file. A missing file is the "run `codearch` first" error,
/// not an empty index.
pub fn index_text(dir: &Path, file: &str, repo: &str) -> Result<String, String> {
    std::fs::read_to_string(dir.join(file)).map_err(|_| {
        format!(
            "no .codearch/{file} under {}; run codearch {repo} first",
            dir.display()
        )
    })
}

/// Minutes since the index file was written, for the staleness line. `None`
/// when the clock cannot be read; the caller then omits the line.
pub fn index_age_minutes(dir: &Path, file: &str) -> Option<u64> {
    let mtime = std::fs::metadata(dir.join(file)).ok()?.modified().ok()?;
    std::time::SystemTime::now()
        .duration_since(mtime)
        .ok()
        .map(|d| d.as_secs() / 60)
}

/// Plain-text `importers` answer: one `depth  path` line per hit, in
/// (depth, path) order. Empty when there is nothing to say.
pub fn importers_text(hits: &[(String, usize)]) -> String {
    let mut s = String::new();
    for (path, depth) in hits {
        s.push_str(&format!("{depth}  {path}\n"));
    }
    s
}

/// JSON `importers` answer, matching the eval tool's observation shape.
pub fn importers_json(target: &str, hits: &[(String, usize)]) -> String {
    importers_value(target, hits).to_string()
}

pub fn importers_json_with(
    target: &str,
    hits: &[(String, usize)],
    freshness: &serde_json::Value,
) -> String {
    let mut value = importers_value(target, hits);
    value["freshness"] = freshness.clone();
    value.to_string()
}

fn importers_value(target: &str, hits: &[(String, usize)]) -> serde_json::Value {
    serde_json::json!({
        "target": target,
        "importers": hits.iter().map(|(p, d)| serde_json::json!({"path": p, "depth": d})).collect::<Vec<_>>(),
    })
}

/// Analyzed paths recorded in `cache/manifest.json` (empty when absent).
/// Used to distinguish analyzed zero-edge files (e.g. standalone entry points)
/// from paths that are genuinely absent from the index.
pub fn analyzed_paths(dir: &Path) -> BTreeSet<String> {
    crate::cache::Manifest::load(dir)
        .map(|m| m.analyzed.into_iter().collect())
        .unwrap_or_default()
}

/// Build the forward adjacency map (`importer -> sorted imported files`) once
/// from a reverse import index, for O(1) `deps` lookups in long-lived servers.
pub fn forward_index(index: &BTreeMap<String, Vec<String>>) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (target, importers) in index {
        for importer in importers {
            out.entry(importer.clone()).or_default().push(target.clone());
        }
    }
    for deps in out.values_mut() {
        deps.sort();
        deps.dedup();
    }
    out
}

pub fn importers_miss(index: &BTreeMap<String, Vec<String>>, target: &str, stale: bool) -> String {
    importers_miss_with(index, &BTreeSet::new(), target, stale)
}

pub fn importers_miss_with(
    index: &BTreeMap<String, Vec<String>>,
    analyzed: &BTreeSet<String>,
    target: &str,
    stale: bool,
) -> String {
    if !path_in_index(index, target) {
        if analyzed.contains(target) {
            let suffix = if stale { ", or the index is stale" } else { "" };
            return format!("no importers for '{target}': nothing imports it{suffix}");
        }
        return not_in_index_with(index, analyzed, target);
    }
    let reasons = if stale {
        "nothing imports it, it was not analyzed, or the index is stale"
    } else {
        "nothing imports it, or it was not analyzed"
    };
    format!("no importers for '{target}': {reasons}")
}

/// What `target` imports: every left-hand path whose importer list contains
/// it. Sorted. A file with no outgoing edges and a file absent from the
/// index both yield an empty list; the miss text tells them apart.
pub fn deps(index: &BTreeMap<String, Vec<String>>, target: &str) -> Vec<String> {
    let mut out: Vec<String> = index
        .iter()
        .filter(|(_, importers)| importers.iter().any(|p| p == target))
        .map(|(path, _)| path.clone())
        .collect();
    out.sort();
    out
}

pub fn deps_text(paths: &[String]) -> String {
    let mut s = String::new();
    for path in paths {
        s.push_str(path);
        s.push('\n');
    }
    s
}

pub fn deps_json_with(file: &str, paths: &[String], freshness: &serde_json::Value) -> String {
    serde_json::json!({
        "file": file,
        "deps": paths,
        "freshness": freshness,
    })
    .to_string()
}

pub fn deps_miss(index: &BTreeMap<String, Vec<String>>, target: &str) -> String {
    deps_miss_with(index, &BTreeSet::new(), target)
}

pub fn deps_miss_with(
    index: &BTreeMap<String, Vec<String>>,
    analyzed: &BTreeSet<String>,
    target: &str,
) -> String {
    if path_in_index(index, target) || analyzed.contains(target) {
        format!("no dependencies for '{target}'")
    } else {
        not_in_index_with(index, analyzed, target)
    }
}

fn path_in_index(index: &BTreeMap<String, Vec<String>>, target: &str) -> bool {
    index.contains_key(target) || index.values().any(|importers| importers.iter().any(|p| p == target))
}

fn not_in_index_with(
    index: &BTreeMap<String, Vec<String>>,
    analyzed: &BTreeSet<String>,
    target: &str,
) -> String {
    let mut msg = format!("'{target}' is not in the index");
    let suggestions = suggest_paths_with(index, analyzed, target);
    if !suggestions.is_empty() {
        msg.push_str(&format!("; similar indexed paths: {}", suggestions.join(", ")));
    }
    msg
}

/// Up to 5 indexed paths matching `query` (case-insensitive substring first,
/// falling back to filename stem match for wrong extensions/prefixes).
pub fn suggest_paths(index: &BTreeMap<String, Vec<String>>, query: &str) -> Vec<String> {
    suggest_paths_with(index, &BTreeSet::new(), query)
}

fn suggest_paths_with(
    index: &BTreeMap<String, Vec<String>>,
    analyzed: &BTreeSet<String>,
    query: &str,
) -> Vec<String> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut paths: BTreeSet<&str> = BTreeSet::new();
    for (imported, importers) in index {
        paths.insert(imported.as_str());
        for importer in importers {
            paths.insert(importer.as_str());
        }
    }
    for p in analyzed {
        paths.insert(p.as_str());
    }
    let mut out: Vec<String> = paths
        .iter()
        .filter(|p| p.to_lowercase().contains(&q))
        .take(5)
        .map(|s| (*s).to_string())
        .collect();
    if out.len() < 5 {
        let q_stem = file_stem_lower(&q);
        if q_stem.len() >= 2 {
            for p in &paths {
                if out.len() >= 5 {
                    break;
                }
                if file_stem_lower(&p.to_lowercase()) == q_stem && !out.iter().any(|x| x == *p) {
                    out.push((*p).to_string());
                }
            }
        }
    }
    out
}

fn file_stem_lower(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(base)
}

pub fn normalize_route_path(path: &str) -> String {
    path.trim().trim_matches('/').to_string()
}

pub fn callers_for_path(
    index: &BTreeMap<String, Vec<RouteEntry>>,
    path: &str,
) -> Vec<(String, RouteEntry)> {
    let want = normalize_route_path(path);
    let mut by_route: BTreeMap<&str, Vec<(String, RouteEntry)>> = BTreeMap::new();
    for (view, entries) in index {
        for entry in entries {
            let mut seen = BTreeSet::new();
            for route in &entry.routes {
                if !seen.insert(route.as_str()) {
                    continue;
                }
                by_route
                    .entry(route.as_str())
                    .or_default()
                    .push((view.clone(), entry.clone()));
            }
        }
    }
    if let Some(exact) = by_route.remove(want.as_str()) {
        return exact;
    }
    // Fall back to static route segments (handles `/api/users/42`,
    // `/users/:id/notes`, or a leading mount prefix like `api/tags`).
    let segs = crate::parse::route_segments(&want);
    if segs.is_empty() {
        return Vec::new();
    }
    let joined = segs.join("/");
    if let Some(hit) = by_route.remove(joined.as_str()) {
        return hit;
    }
    if segs.len() > 1 {
        let without_mount = segs[1..].join("/");
        if let Some(hit) = by_route.remove(without_mount.as_str()) {
            return hit;
        }
    }
    Vec::new()
}

/// Up to 5 indexed route paths sharing a substring or segment with `path`.
pub fn suggest_routes(index: &BTreeMap<String, Vec<RouteEntry>>, path: &str) -> Vec<String> {
    let want = normalize_route_path(path).to_lowercase();
    if want.is_empty() {
        return Vec::new();
    }
    let segs: Vec<String> = crate::parse::route_segments(&want)
        .into_iter()
        .map(|s| s.to_lowercase())
        .collect();
    let mut routes: BTreeSet<&str> = BTreeSet::new();
    for entries in index.values() {
        for entry in entries {
            for r in &entry.routes {
                routes.insert(r.as_str());
            }
        }
    }
    let mut out: Vec<String> = routes
        .iter()
        .filter(|r| {
            let low = r.to_lowercase();
            low.contains(&want) || (!segs.is_empty() && segs.iter().any(|s| low.contains(s.as_str())))
        })
        .take(5)
        .map(|s| (*s).to_string())
        .collect();
    out.sort();
    out
}

pub fn callers_path_miss(
    index: &BTreeMap<String, Vec<RouteEntry>>,
    path: &str,
    stale: bool,
) -> String {
    let normalized = normalize_route_path(path);
    let mut reason = format!("no route in the index matches path '{normalized}'");
    let suggestions = suggest_routes(index, path);
    if !suggestions.is_empty() {
        reason.push_str(&format!("; similar indexed routes: {}", suggestions.join(", ")));
    }
    if stale {
        reason.push_str("; the index is stale, so the route may be new");
    }
    reason
}

pub fn callers_miss(index: &BTreeMap<String, Vec<RouteEntry>>, view: &str, stale: bool) -> String {
    let mut reason = format!("no route in the index names this view '{view}'");
    let suggestions = suggest_views(index, view);
    if !suggestions.is_empty() {
        reason.push_str(&format!("; similar indexed views: {}", suggestions.join(", ")));
    }
    if stale {
        reason.push_str("; the index is stale, so the view may be new");
    }
    reason
}

/// Direct importers of each caller: the second half of "what does an API
/// change touch", served with the callers so an agent needs no follow-up
/// lookup per caller. Callers nothing imports are left out.
pub fn caller_importers(
    imports: &BTreeMap<String, Vec<String>>,
    callers: &[String],
) -> BTreeMap<String, Vec<String>> {
    callers
        .iter()
        .filter_map(|c| {
            let direct: Vec<String> = importers(imports, c, Some(1)).into_iter().map(|(p, _)| p).collect();
            (!direct.is_empty()).then(|| (c.clone(), direct))
        })
        .collect()
}

/// Plain-text `callers` answer: one block per matching section, the defining
/// file and its routes first, then each caller indented, followed by the
/// files importing it when an import index is at hand.
fn append_callers_block(
    out: &mut String,
    lead: &str,
    entry: &RouteEntry,
    imports: Option<&BTreeMap<String, Vec<String>>>,
) {
    out.push_str(&format!("{lead}  (routes: {})\n", entry.routes.join(", ")));
    let by = imports
        .map(|i| caller_importers(i, &entry.callers))
        .unwrap_or_default();
    for c in &entry.callers {
        out.push_str(&format!("  {c}\n"));
        if let Some(list) = by.get(c) {
            out.push_str(&format!("    imported by: {}\n", list.join(", ")));
        }
    }
}

pub fn callers_text(matches: &[RouteEntry], imports: Option<&BTreeMap<String, Vec<String>>>) -> String {
    let mut s = String::new();
    for m in matches {
        append_callers_block(&mut s, &m.file, m, imports);
    }
    s
}

pub fn callers_path_text(
    matches: &[(String, RouteEntry)],
    imports: Option<&BTreeMap<String, Vec<String>>>,
) -> String {
    let mut s = String::new();
    for (view, entry) in matches {
        let lead = format!("{view}  {}", entry.file);
        append_callers_block(&mut s, &lead, entry, imports);
    }
    s
}

/// JSON `callers` answer: the view plus every matching section. With an
/// import index, a section also maps each caller to its direct importers
/// (`importers`, omitted when empty).
pub fn callers_json(
    view: &str,
    matches: &[RouteEntry],
    imports: Option<&BTreeMap<String, Vec<String>>>,
) -> String {
    callers_value(view, matches, imports).to_string()
}

pub fn callers_json_with(
    view: &str,
    matches: &[RouteEntry],
    imports: Option<&BTreeMap<String, Vec<String>>>,
    freshness: &serde_json::Value,
) -> String {
    let mut value = callers_value(view, matches, imports);
    value["freshness"] = freshness.clone();
    value.to_string()
}

fn section_value(
    entry: &RouteEntry,
    imports: Option<&BTreeMap<String, Vec<String>>>,
) -> serde_json::Value {
    let mut o = serde_json::json!({
        "file": entry.file,
        "routes": entry.routes,
        "callers": entry.callers,
    });
    let by = imports
        .map(|i| caller_importers(i, &entry.callers))
        .unwrap_or_default();
    if !by.is_empty() {
        o["importers"] = serde_json::json!(by);
    }
    o
}

fn callers_value(
    view: &str,
    matches: &[RouteEntry],
    imports: Option<&BTreeMap<String, Vec<String>>>,
) -> serde_json::Value {
    serde_json::json!({
        "view": view,
        "matches": matches.iter().map(|m| section_value(m, imports)).collect::<Vec<_>>(),
    })
}

pub fn callers_path_json_with(
    path: &str,
    matches: &[(String, RouteEntry)],
    imports: Option<&BTreeMap<String, Vec<String>>>,
    freshness: &serde_json::Value,
) -> String {
    let mut value = serde_json::json!({
        "path": path,
        "matches": matches.iter().map(|(view, entry)| {
            let mut o = section_value(entry, imports);
            o["view"] = serde_json::json!(view);
            o
        }).collect::<Vec<_>>(),
    });
    value["freshness"] = freshness.clone();
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_carry_freshness_only_through_the_with_variants() {
        let hits = vec![("src/b.ts".to_string(), 1usize)];
        let fresh = serde_json::json!({"state": "stale", "changed_count": 1, "changed": ["src/a.ts"]});
        let plain: serde_json::Value = serde_json::from_str(&importers_json("src/a.ts", &hits)).unwrap();
        assert!(plain.get("freshness").is_none());
        let with: serde_json::Value =
            serde_json::from_str(&importers_json_with("src/a.ts", &hits, &fresh)).unwrap();
        assert_eq!(with["freshness"], fresh);
        assert_eq!(with["importers"], plain["importers"]);
        let callers: serde_json::Value =
            serde_json::from_str(&callers_json_with("V", &[], None, &fresh)).unwrap();
        assert_eq!(callers["freshness"], fresh);
        assert_eq!(callers["view"], "V");
    }

    #[test]
    fn miss_messages_name_staleness_only_when_stale() {
        let mut index = BTreeMap::new();
        index.insert("src/b.ts".to_string(), vec!["src/a.ts".to_string()]);
        index.insert("src/leaf.ts".to_string(), Vec::new());
        assert_eq!(
            importers_miss(&index, "src/a.ts", false),
            "no importers for 'src/a.ts': nothing imports it, or it was not analyzed"
        );
        assert_eq!(
            importers_miss(&index, "src/leaf.ts", false),
            "no importers for 'src/leaf.ts': nothing imports it, or it was not analyzed"
        );
        assert!(importers_miss(&index, "src/a.ts", true).ends_with("or the index is stale"));
        let absent = importers_miss(&index, "src/missing.ts", false);
        assert_eq!(absent, "'src/missing.ts' is not in the index");
        assert!(!absent.contains("stale"));
        let hinted = importers_miss(&index, "SRC/B", false);
        assert!(hinted.starts_with("'SRC/B' is not in the index"));
        assert!(hinted.contains("similar indexed paths: src/b.ts"));
        let mut views = BTreeMap::new();
        views.insert("TagViewSet".to_string(), Vec::new());
        let fresh = callers_miss(&views, "tag", false);
        assert!(fresh.contains("similar indexed views: TagViewSet"));
        assert!(!fresh.contains("stale"));
        assert!(callers_miss(&views, "tag", true).ends_with("so the view may be new"));
    }

    #[test]
    fn deps_inverts_the_import_index() {
        let text = "src/a.ts ← src/b.ts, src/c.ts\nsrc/b.ts ← src/c.ts\n";
        let idx = parse_imports(text);
        assert_eq!(deps(&idx, "src/c.ts"), vec!["src/a.ts".to_string(), "src/b.ts".to_string()]);
        assert!(deps(&idx, "src/a.ts").is_empty());
        assert_eq!(deps_miss(&idx, "src/a.ts"), "no dependencies for 'src/a.ts'");
        assert_eq!(deps_miss(&idx, "nope.ts"), "'nope.ts' is not in the index");
        let fresh = serde_json::json!({"state": "fresh"});
        let value: serde_json::Value =
            serde_json::from_str(&deps_json_with("src/c.ts", &deps(&idx, "src/c.ts"), &fresh)).unwrap();
        assert_eq!(value["file"], "src/c.ts");
        assert_eq!(value["deps"], serde_json::json!(["src/a.ts", "src/b.ts"]));
        assert_eq!(value["freshness"], fresh);
        assert_eq!(deps_text(&deps(&idx, "src/c.ts")), "src/a.ts\nsrc/b.ts\n");
    }

    #[test]
    fn imports_parse_skips_headers_and_splits_importers() {
        let text = "# Reverse Import Index — t\n\nGenerated by Code Arch.\n\n3 imports into 2 files · x.\n\nsrc/a.ts ← src/b.ts, src/c.ts\nsrc/b.ts ← src/c.ts\n";
        let idx = parse_imports(text);
        assert_eq!(
            idx.get("src/a.ts").unwrap(),
            &vec!["src/b.ts".to_string(), "src/c.ts".to_string()]
        );
        assert_eq!(idx.len(), 2);
    }

    #[test]
    fn imports_round_trip_through_the_writer() {
        let paths = ["src/a.ts", "src/b.ts", "src/c.ts"];
        let edges = [vec![1usize], vec![2], vec![]];
        let idx = crate::render::import_index("t", &paths, &edges, 1.0, 0);
        let back = parse_imports(&idx.markdown);
        assert_eq!(back.get("src/a.ts").unwrap(), &vec!["src/b.ts".to_string()]);
        assert_eq!(back.get("src/b.ts").unwrap(), &vec!["src/c.ts".to_string()]);
        assert_eq!(back.len(), 2);
    }

    fn test_inventory() -> crate::inventory::Inventory {
        use crate::types::{FileClass, FileRecord, Language};
        let files = ["src/views.py", "ui/a.ts", "ui/b.ts"];
        crate::inventory::Inventory {
            root: std::path::PathBuf::from("."),
            files: files
                .iter()
                .enumerate()
                .map(|(id, rel)| FileRecord {
                    id,
                    rel: (*rel).into(),
                    abs: std::path::PathBuf::from(rel),
                    language: if rel.ends_with(".py") {
                        Language::Python
                    } else {
                        Language::Ts
                    },
                    bytes: 10,
                    loc: 2,
                    class: FileClass::Source,
                })
                .collect(),
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        }
    }

    #[test]
    fn routes_round_trip_through_the_writer() {
        let inv = test_inventory();
        let links = vec![
            crate::contract::RouteLink {
                view: "TagViewSet".to_string(),
                view_file: 0,
                routes: vec!["tags".to_string()],
                callers: vec![1, 2],
            },
            crate::contract::RouteLink {
                view: "DocView".to_string(),
                view_file: 0,
                routes: vec!["documents".to_string(), "documents/notes".to_string()],
                callers: vec![1],
            },
        ];
        let md = crate::contract::routes_markdown(&inv, &links);
        let parsed = parse_routes(&md);
        assert_eq!(
            parsed.get("TagViewSet").unwrap(),
            &vec![RouteEntry {
                file: "src/views.py".to_string(),
                routes: vec!["tags".to_string()],
                callers: vec!["ui/a.ts".to_string(), "ui/b.ts".to_string()],
            }]
        );
        assert_eq!(
            parsed.get("DocView").unwrap()[0].routes,
            vec!["documents".to_string(), "documents/notes".to_string()]
        );
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn callers_carry_their_direct_importers_when_the_index_is_there() {
        let imports = parse_imports("ui/a.ts ← ui/x.ts, ui/y.ts\nui/x.ts ← ui/deep.ts\n");
        let m = vec![RouteEntry {
            file: "v.py".to_string(),
            routes: vec!["tags".to_string()],
            callers: vec!["ui/a.ts".to_string(), "ui/b.ts".to_string()],
        }];
        let json: serde_json::Value = serde_json::from_str(&callers_json("V", &m, Some(&imports))).unwrap();
        // Direct only; a caller nothing imports is left out.
        assert_eq!(json["matches"][0]["importers"], serde_json::json!({"ui/a.ts": ["ui/x.ts", "ui/y.ts"]}));
        assert_eq!(json["matches"][0]["callers"], serde_json::json!(["ui/a.ts", "ui/b.ts"]));
        let bare: serde_json::Value = serde_json::from_str(&callers_json("V", &m, None)).unwrap();
        assert!(bare["matches"][0].get("importers").is_none(), "no index, no field");
        assert_eq!(
            callers_text(&m, Some(&imports)),
            "v.py  (routes: tags)\n  ui/a.ts\n    imported by: ui/x.ts, ui/y.ts\n  ui/b.ts\n"
        );
        assert_eq!(callers_text(&m, None), "v.py  (routes: tags)\n  ui/a.ts\n  ui/b.ts\n");
    }

    #[test]
    fn callers_for_path_matches_the_normalized_route_string() {
        let md = "\
## `TagView` — `views.py`

Routes: `tags`, `tags/extra`

- `ui/api.ts`

## `Other` — `other.py`

Routes: `tags`

- `ui/other.ts`
";
        let index = parse_routes(md);
        let hits = callers_for_path(&index, " /tags/ ");
        assert_eq!(
            hits,
            vec![
                (
                    "Other".to_string(),
                    RouteEntry {
                        file: "other.py".to_string(),
                        routes: vec!["tags".to_string()],
                        callers: vec!["ui/other.ts".to_string()],
                    },
                ),
                (
                    "TagView".to_string(),
                    RouteEntry {
                        file: "views.py".to_string(),
                        routes: vec!["tags".to_string(), "tags/extra".to_string()],
                        callers: vec!["ui/api.ts".to_string()],
                    },
                ),
            ]
        );
        assert_eq!(callers_for_path(&index, "tags/extra").len(), 1);
        assert_eq!(callers_for_path(&index, "tags/extra")[0].0, "TagView");
        assert!(callers_for_path(&index, "missing").is_empty());
        assert_eq!(
            callers_path_text(&hits, None),
            "Other  other.py  (routes: tags)\n  ui/other.ts\nTagView  views.py  (routes: tags, tags/extra)\n  ui/api.ts\n"
        );
        assert_eq!(
            callers_text(index.get("TagView").unwrap(), None),
            "views.py  (routes: tags, tags/extra)\n  ui/api.ts\n"
        );
        let json: serde_json::Value = serde_json::from_str(&callers_path_json_with(
            "tags",
            &hits,
            None,
            &serde_json::json!({"state": "fresh"}),
        ))
        .unwrap();
        assert_eq!(json["path"], "tags");
        assert!(json.get("view").is_none());
        assert_eq!(json["matches"][0]["view"], "Other");
        assert_eq!(json["matches"][1]["callers"], serde_json::json!(["ui/api.ts"]));
        let by_name: serde_json::Value =
            serde_json::from_str(&callers_json("TagView", index.get("TagView").unwrap(), None)).unwrap();
        assert_eq!(by_name["view"], "TagView");
        assert!(by_name["matches"][0].get("view").is_none());
    }

    #[test]
    fn routes_parse_keeps_every_section_for_a_view() {
        let md = "# Route callers\n\n## `V` — `a.py`\n\nRoutes: `x`\n\n- `f1.ts`\n\n## `V` — `b.py`\n\nRoutes: `y`\n\n- `f2.ts`\n";
        let parsed = parse_routes(md);
        assert_eq!(parsed.get("V").unwrap().len(), 2);
        assert_eq!(parsed.get("V").unwrap()[1].file, "b.py");
        assert_eq!(parsed.get("V").unwrap()[1].callers, vec!["f2.ts"]);
    }

    #[test]
    fn walk_records_smallest_depth_excludes_target_and_orders() {
        let idx: BTreeMap<String, Vec<String>> = [
            ("a", vec!["b", "c"]),
            ("b", vec!["c", "d"]),
            ("c", vec!["a", "d"]),
            ("d", vec![]),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.into_iter().map(str::to_string).collect()))
        .collect();
        // b:1, c:1 (direct, even though also reached via b), d:2.
        assert_eq!(
            importers(&idx, "a", None),
            vec![
                ("b".to_string(), 1),
                ("c".to_string(), 1),
                ("d".to_string(), 2)
            ]
        );
        assert_eq!(
            importers(&idx, "a", Some(1)),
            vec![("b".to_string(), 1), ("c".to_string(), 1)]
        );
        assert!(importers(&idx, "missing", None).is_empty());
    }

    #[test]
    fn walk_terminates_on_cycles_without_listing_the_target() {
        let idx: BTreeMap<String, Vec<String>> = [("a", vec!["b"]), ("b", vec!["a"])]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.into_iter().map(str::to_string).collect()))
            .collect();
        assert_eq!(importers(&idx, "a", None), vec![("b".to_string(), 1)]);
    }

    #[test]
    fn normalize_handles_agent_shaped_paths() {
        let repo = Path::new(".");
        assert_eq!(normalize_target(repo, "src/a.ts").unwrap(), "src/a.ts");
        assert_eq!(normalize_target(repo, "./src/a.ts").unwrap(), "src/a.ts");
        assert_eq!(normalize_target(repo, r"src\a.ts").unwrap(), "src/a.ts");
        assert!(normalize_target(repo, "../outside.ts").is_err());
        assert!(normalize_target(repo, "src/../../outside.ts").is_err());
    }

    #[test]
    fn normalize_resolves_absolute_paths_inside_the_repo() {
        let tmp = std::env::temp_dir().join(format!("codearch-query-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(tmp.join("src/a.ts"), "x").unwrap();
        let abs = tmp.join("src/a.ts");
        let got = normalize_target(&tmp, abs.to_str().unwrap()).unwrap();
        assert_eq!(got, "src/a.ts");
        let outside = tmp.join("other.ts");
        std::fs::write(&outside, "x").unwrap();
        // Sibling of the repo root, not inside it.
        assert!(normalize_target(&tmp.join("src"), outside.to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
