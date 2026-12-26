//! Query interface: parses `.codearch/imports.md` and `.codearch/routes.md`,
//! executes lookups, and formats unified text/JSON answers for CLI and MCP.

use crate::cache::SymbolIndex;
use crate::deleted::DeletedLinks;
use crate::freshness::{self, Freshness};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

const ARROW: &str = " ← ";

pub type FileSig = (u64, u64);
pub type ImportMap = BTreeMap<String, Vec<String>>;
pub type RouteMap = BTreeMap<String, Vec<RouteEntry>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    pub file: String,
    pub routes: Vec<String>,
    pub callers: Vec<String>,
}

/// Unified lookup target for `callers` / `route_callers`.
pub enum CallersTarget<'a> {
    View(&'a str),
    Path(&'a str),
}

/// Shared lookup answer consumed by both CLI (`main.rs`) and MCP (`mcp.rs`).
pub struct LookupOutcome {
    pub freshness: Freshness,
    pub text: String,
    pub json: String,
    pub miss: Option<String>,
    /// True when the requested target path does not exist in the index at all (distinct from an indexed file with 0 hits).
    pub not_in_index: bool,
}

/// Render a `LookupOutcome` as self-describing JSON for CLI `--json` and MCP,
/// embedding `"error"` + `"in_index": false` for unknown paths and `"message"` for empty hits.
pub fn outcome_json(out: &LookupOutcome) -> String {
    let Some(reason) = &out.miss else {
        return out.json.clone();
    };
    match serde_json::from_str::<serde_json::Value>(&out.json) {
        Ok(mut val) => {
            if let Some(obj) = val.as_object_mut() {
                if out.not_in_index {
                    obj.insert("error".into(), serde_json::json!(reason));
                    obj.insert("in_index".into(), serde_json::json!(false));
                } else {
                    obj.insert("message".into(), serde_json::json!(reason));
                }
            }
            val.to_string()
        }
        Err(_) => {
            let mut obj = serde_json::Map::new();
            if out.not_in_index {
                obj.insert("error".into(), serde_json::json!(reason));
                obj.insert("in_index".into(), serde_json::json!(false));
            } else {
                obj.insert("message".into(), serde_json::json!(reason));
            }
            obj.insert("freshness".into(), out.freshness.to_json());
            serde_json::Value::Object(obj).to_string()
        }
    }
}

pub fn file_sig(path: &Path) -> Option<FileSig> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((mtime, meta.len()))
}

pub fn parse_imports(markdown: &str) -> ImportMap {
    markdown
        .lines()
        .filter_map(|line| {
            let (target, rest) = line.split_once(ARROW)?;
            Some((target.to_string(), rest.split(", ").map(str::to_string).collect()))
        })
        .collect()
}

pub fn load_routes(dir: &Path) -> RouteMap {
    std::fs::read_to_string(dir.join("routes.md")).map(|text| parse_routes(&text)).unwrap_or_default()
}

pub fn parse_routes(markdown: &str) -> RouteMap {
    let mut out: RouteMap = BTreeMap::new();
    let mut view: Option<String> = None;
    for line in markdown.lines() {
        // Compact single-line format: `view @ file [r1, r2] ← c1, c2` or zero-caller `view @ file [r1, r2]`
        let (left, callers_raw) = match line.split_once(ARROW) {
            Some((l, c)) => (l, Some(c)),
            None => (line, None),
        };
        if let Some((head, routes_bracket)) = left.rsplit_once(" [")
            && let Some(routes_raw) = routes_bracket.strip_suffix(']')
            && let Some((name, file)) = head.split_once(" @ ")
        {
            let routes = routes_raw
                .split(", ")
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let callers = callers_raw
                .map(|raw| raw.split(", ").filter(|s| !s.is_empty()).map(str::to_string).collect())
                .unwrap_or_default();
            out.entry(name.to_string()).or_default().push(RouteEntry {
                file: file.to_string(),
                routes,
                callers,
            });
            view = None;
            continue;
        }
        // Legacy multi-line format: `## `view` — `file``
        if let Some(rest) = line.strip_prefix("## `") {
            view = rest.split_once('`').map(|(name, tail)| {
                let file = tail.split('`').nth(1).unwrap_or_default().to_string();
                out.entry(name.to_string()).or_default().push(RouteEntry {
                    file,
                    routes: Vec::new(),
                    callers: Vec::new(),
                });
                name.to_string()
            });
            continue;
        }
        let Some(entry) = view.as_deref().and_then(|v| out.get_mut(v)).and_then(|v| v.last_mut()) else {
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

fn backticked(mut rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('`') else { break };
        out.push(rest[..end].to_string());
        rest = &rest[end + 1..];
    }
    out
}

pub fn importers(index: &ImportMap, target: &str, max_depth: Option<usize>) -> Vec<(String, usize)> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = index
        .get(target)
        .map(|v| v.iter().map(|n| (n.clone(), 1)).collect())
        .unwrap_or_default();
    while let Some((node, depth)) = queue.pop_front() {
        if node == target || seen.contains_key(&node) || max_depth.is_some_and(|m| depth > m) {
            continue;
        }
        seen.insert(node.clone(), depth);
        if let Some(parents) = index.get(&node) {
            for p in parents {
                if p != target && !seen.contains_key(p) {
                    queue.push_back((p.clone(), depth + 1));
                }
            }
        }
    }
    let mut out: Vec<(String, usize)> = seen.into_iter().collect();
    out.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    out
}

/// Trace files that import or re-export `symbol` from `target`, following barrel
/// re-export chains (and alias renames) across TS/JS and Python without pulling
/// in unrelated importers of intermediate barrels.
pub fn symbol_importers(
    symbols: &SymbolIndex,
    target: &str,
    symbol: &str,
    max_depth: Option<usize>,
) -> Vec<(String, usize)> {
    let mut visited: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut hits: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();

    visited.insert((target.to_string(), symbol.to_string()), 0);
    queue.push_back((target.to_string(), symbol.to_string(), 0));
    if symbol != "default"
        && symbols.default_exports.get(target).is_some_and(|d| d == symbol)
    {
        visited.insert((target.to_string(), "default".to_string()), 0);
        queue.push_back((target.to_string(), "default".to_string(), 0));
    }

    while let Some((node, sym, depth)) = queue.pop_front() {
        if visited.get(&(node.clone(), sym.clone())).is_some_and(|&best| depth > best) {
            continue;
        }
        if max_depth.is_some_and(|m| depth >= m) {
            continue;
        }
        let is_py = node.ends_with(".py");
        let is_barrel = !is_py || node == "__init__.py" || node.ends_with("/__init__.py");
        let allow_wildcard = depth == 0 || is_barrel;

        let Some(edges) = symbols.incoming.get(&node) else {
            continue;
        };
        for edge in edges {
            let matched = if edge.imported == sym {
                true
            } else if edge.imported == "*" {
                if edge.exported.is_some() {
                    // ES `export *` never forwards `default`; Python `from x import *` forwards all names.
                    allow_wildcard && (is_py || sym != "default")
                } else {
                    allow_wildcard
                }
            } else {
                false
            };
            if !matched {
                continue;
            }
            let next_depth = depth + 1;
            if edge.from != target {
                match hits.get_mut(&edge.from) {
                    Some(d) if *d <= next_depth => {}
                    Some(d) => *d = next_depth,
                    None => {
                        hits.insert(edge.from.clone(), next_depth);
                    }
                }
            }
            if let Some(exp) = &edge.exported {
                let next_sym = if exp == "*" { sym.clone() } else { exp.clone() };
                let key = (edge.from.clone(), next_sym.clone());
                if visited.get(&key).is_none_or(|&d| next_depth < d) {
                    visited.insert(key, next_depth);
                    queue.push_back((edge.from.clone(), next_sym, next_depth));
                }
            }
        }
    }

    let mut out: Vec<(String, usize)> = hits.into_iter().collect();
    out.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    out
}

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

fn canonicalize_or_ancestor(path: &Path) -> Option<std::path::PathBuf> {
    if let Ok(c) = path.canonicalize() {
        return Some(c);
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let parent = cur.parent()?;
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

fn lexical_rel(rel: &str) -> Option<String> {
    let mut parts = Vec::new();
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

pub fn index_text(dir: &Path, file: &str, repo: &str) -> Result<String, String> {
    std::fs::read_to_string(dir.join(file)).map_err(|_| {
        format!("no .codearch/{file} under {}; pass --refresh or run codearch {repo} first", dir.display())
    })
}

pub fn index_age_minutes(dir: &Path, file: &str) -> Option<u64> {
    let mtime = std::fs::metadata(dir.join(file)).ok()?.modified().ok()?;
    std::time::SystemTime::now().duration_since(mtime).ok().map(|d| d.as_secs() / 60)
}

pub fn analyzed_paths(dir: &Path) -> BTreeSet<String> {
    crate::cache::Manifest::load(dir)
        .map(|m| m.analyzed.into_iter().collect())
        .unwrap_or_default()
}

pub fn forward_index(index: &ImportMap) -> ImportMap {
    let mut out: ImportMap = BTreeMap::new();
    for (target, imps) in index {
        for imp in imps {
            out.entry(imp.clone()).or_default().push(target.clone());
        }
    }
    for v in out.values_mut() {
        v.sort();
        v.dedup();
    }
    out
}

pub fn deps(index: &ImportMap, target: &str) -> Vec<String> {
    let mut out: Vec<String> = index
        .iter()
        .filter(|(_, imps)| imps.iter().any(|p| p == target))
        .map(|(path, _)| path.clone())
        .collect();
    out.sort();
    out
}

pub fn importers_text(hits: &[(String, usize)]) -> String {
    hits.iter().map(|(p, d)| format!("{d}  {p}\n")).collect()
}

pub fn deps_text(paths: &[String]) -> String {
    paths.iter().map(|p| format!("{p}\n")).collect()
}

fn with_freshness(mut val: serde_json::Value, fresh: Option<&serde_json::Value>) -> String {
    if let Some(f) = fresh {
        val["freshness"] = f.clone();
    }
    val.to_string()
}

pub fn importers_json(target: &str, hits: &[(String, usize)]) -> String {
    importers_json_opt(target, hits, None)
}

pub fn importers_json_with(target: &str, hits: &[(String, usize)], fresh: &serde_json::Value) -> String {
    importers_json_opt(target, hits, Some(fresh))
}

fn importers_json_opt(target: &str, hits: &[(String, usize)], fresh: Option<&serde_json::Value>) -> String {
    let items: Vec<_> = hits.iter().map(|(p, d)| serde_json::json!({"path": p, "depth": d})).collect();
    with_freshness(serde_json::json!({"target": target, "importers": items}), fresh)
}

pub fn deps_json_with(file: &str, paths: &[String], fresh: &serde_json::Value) -> String {
    with_freshness(serde_json::json!({"file": file, "deps": paths}), Some(fresh))
}

fn path_in_index(index: &ImportMap, target: &str) -> bool {
    index.contains_key(target) || index.values().any(|v| v.iter().any(|p| p == target))
}

fn not_in_index_with(index: &ImportMap, analyzed: &BTreeSet<String>, target: &str) -> String {
    let suggestions = suggest_paths_with(index, analyzed, target);
    if suggestions.is_empty() {
        format!("'{target}' is not in the index")
    } else {
        format!("'{target}' is not in the index; similar indexed paths: {}", suggestions.join(", "))
    }
}

pub fn importers_miss(index: &ImportMap, target: &str, stale: bool) -> String {
    importers_miss_with(index, &BTreeSet::new(), target, stale)
}

pub fn importers_miss_with(
    index: &ImportMap,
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

pub fn deps_miss(index: &ImportMap, target: &str) -> String {
    deps_miss_with(index, &BTreeSet::new(), target)
}

pub fn deps_miss_with(index: &ImportMap, analyzed: &BTreeSet<String>, target: &str) -> String {
    if path_in_index(index, target) || analyzed.contains(target) {
        format!("no dependencies for '{target}'")
    } else {
        not_in_index_with(index, analyzed, target)
    }
}

pub fn suggest_paths(index: &ImportMap, query: &str) -> Vec<String> {
    suggest_paths_with(index, &BTreeSet::new(), query)
}

fn suggest_paths_with(index: &ImportMap, analyzed: &BTreeSet<String>, query: &str) -> Vec<String> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut paths: BTreeSet<&str> = analyzed.iter().map(String::as_str).collect();
    for (k, v) in index {
        paths.insert(k.as_str());
        paths.extend(v.iter().map(String::as_str));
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
    base.rsplit_once('.').map_or(base, |(stem, _)| stem)
}

pub fn undo_msys_rewrite(path: &str) -> &str {
    let is_shell_root = |end: usize| Path::new(&path[..end]).join("usr/bin/msys-2.0.dll").is_file();
    path.match_indices('/').map(|(i, _)| i).find(|&i| i > 0 && is_shell_root(i)).map_or(path, |i| &path[i..])
}

pub fn normalize_route_path(path: &str) -> String {
    path.trim().trim_matches('/').to_string()
}

fn strip_api_prefix_segs(segs: &[String]) -> &[String] {
    let mut i = 0;
    while i < segs.len() {
        let low = segs[i].to_ascii_lowercase();
        let is_ver = low == "api"
            || (low.starts_with('v') && low.len() >= 2 && low[1..].bytes().all(|b| b.is_ascii_digit()));
        if is_ver {
            i += 1;
        } else {
            break;
        }
    }
    &segs[i..]
}

pub fn callers_for_path(index: &RouteMap, path: &str) -> Vec<(String, RouteEntry)> {
    let want = normalize_route_path(path);
    let find_matching = |needle: &str| -> Vec<(String, RouteEntry)> {
        let mut hits = Vec::new();
        for (view, entries) in index {
            for entry in entries {
                if entry.routes.iter().any(|r| r == needle) {
                    hits.push((view.clone(), entry.clone()));
                }
            }
        }
        hits
    };
    let exact = find_matching(&want);
    if !exact.is_empty() {
        return exact;
    }
    let shape = crate::parse::route_shape(&want);
    if !shape.is_empty() {
        let by_shape = find_matching(&shape.join("/"));
        if !by_shape.is_empty() {
            return by_shape;
        }
        let shape_core = strip_api_prefix_segs(&shape);
        if !shape_core.is_empty() {
            let mut hits = Vec::new();
            for (view, entries) in index {
                for entry in entries {
                    let matched = entry.routes.iter().any(|r| {
                        let r_shape = crate::parse::route_shape(r);
                        strip_api_prefix_segs(&r_shape) == shape_core
                    });
                    if matched {
                        hits.push((view.clone(), entry.clone()));
                    }
                }
            }
            if !hits.is_empty() {
                return hits;
            }
        }
    }
    let segs = crate::parse::route_segments(&want);
    if segs.is_empty() {
        return Vec::new();
    }
    let joined = find_matching(&segs.join("/"));
    if !joined.is_empty() {
        return joined;
    }
    if segs.len() > 1 {
        let drop1 = find_matching(&segs[1..].join("/"));
        if !drop1.is_empty() {
            return drop1;
        }
    }
    // Strip leading API/version prefixes (`api/v1/`, `v2/`, etc.) on both sides so
    // `callers --path /api/v1/items/` still finds routes even when a runtime prefix wasn't stitched.
    let want_core = strip_api_prefix_segs(&segs);
    if !want_core.is_empty() {
        let mut hits = Vec::new();
        for (view, entries) in index {
            for entry in entries {
                let matched = entry.routes.iter().any(|r| {
                    let r_segs = crate::parse::route_segments(r);
                    strip_api_prefix_segs(&r_segs) == want_core
                });
                if matched {
                    hits.push((view.clone(), entry.clone()));
                }
            }
        }
        if !hits.is_empty() {
            return hits;
        }
    }
    Vec::new()
}

pub fn suggest_views(index: &RouteMap, query: &str) -> Vec<String> {
    let q = query.to_lowercase();
    index.keys().filter(|v| v.to_lowercase().contains(&q)).take(5).cloned().collect()
}

pub fn suggest_routes(index: &RouteMap, path: &str) -> Vec<String> {
    let want = normalize_route_path(path).to_lowercase();
    if want.is_empty() {
        return Vec::new();
    }
    let segs: Vec<String> = crate::parse::route_segments(&want).into_iter().map(|s| s.to_lowercase()).collect();
    let routes: BTreeSet<&str> = index
        .values()
        .flatten()
        .flat_map(|e| e.routes.iter().map(String::as_str))
        .collect();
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

pub fn callers_path_miss(index: &RouteMap, path: &str, stale: bool) -> String {
    let normalized = normalize_route_path(path);
    format_route_miss(
        &format!("no route in the index matches path '{normalized}'"),
        "routes",
        &suggest_routes(index, path),
        stale,
        "route",
    )
}

pub fn callers_miss(index: &RouteMap, view: &str, stale: bool) -> String {
    format_route_miss(
        &format!("no route in the index names this view '{view}'"),
        "views",
        &suggest_views(index, view),
        stale,
        "view",
    )
}

fn format_route_miss(head: &str, plural: &str, suggestions: &[String], stale: bool, noun: &str) -> String {
    let mut s = head.to_string();
    if !suggestions.is_empty() {
        s.push_str(&format!("; similar indexed {plural}: {}", suggestions.join(", ")));
    }
    if stale {
        s.push_str(&format!("; the index is stale, so the {noun} may be new"));
    }
    s
}

pub fn caller_importers(imports: &ImportMap, callers: &[String]) -> ImportMap {
    callers
        .iter()
        .filter_map(|c| {
            let direct: Vec<String> = importers(imports, c, Some(1)).into_iter().map(|(p, _)| p).collect();
            (!direct.is_empty()).then(|| (c.clone(), direct))
        })
        .collect()
}

fn append_callers_block(out: &mut String, lead: &str, entry: &RouteEntry, imports: Option<&ImportMap>) {
    out.push_str(&format!("{lead}  (routes: {})\n", entry.routes.join(", ")));
    let by = imports.map(|i| caller_importers(i, &entry.callers)).unwrap_or_default();
    for c in &entry.callers {
        out.push_str(&format!("  {c}\n"));
        if let Some(list) = by.get(c) {
            out.push_str(&format!("    imported by: {}\n", list.join(", ")));
        }
    }
}

pub fn callers_text(matches: &[RouteEntry], imports: Option<&ImportMap>) -> String {
    let mut s = String::new();
    for m in matches {
        append_callers_block(&mut s, &m.file, m, imports);
    }
    s
}

pub fn callers_path_text(matches: &[(String, RouteEntry)], imports: Option<&ImportMap>) -> String {
    let mut s = String::new();
    for (view, entry) in matches {
        append_callers_block(&mut s, &format!("{view}  {}", entry.file), entry, imports);
    }
    s
}

fn section_value(entry: &RouteEntry, imports: Option<&ImportMap>, view: Option<&str>) -> serde_json::Value {
    let mut o = serde_json::json!({
        "file": entry.file,
        "routes": entry.routes,
        "callers": entry.callers,
    });
    if let Some(v) = view {
        o["view"] = serde_json::json!(v);
    }
    let by = imports.map(|i| caller_importers(i, &entry.callers)).unwrap_or_default();
    if !by.is_empty() {
        o["importers"] = serde_json::json!(by);
    }
    o
}

pub fn callers_json(view: &str, matches: &[RouteEntry], imports: Option<&ImportMap>) -> String {
    callers_json_opt(view, matches, imports, None)
}

pub fn callers_json_with(
    view: &str,
    matches: &[RouteEntry],
    imports: Option<&ImportMap>,
    fresh: &serde_json::Value,
) -> String {
    callers_json_opt(view, matches, imports, Some(fresh))
}

fn callers_json_opt(
    view: &str,
    matches: &[RouteEntry],
    imports: Option<&ImportMap>,
    fresh: Option<&serde_json::Value>,
) -> String {
    let items: Vec<_> = matches.iter().map(|m| section_value(m, imports, None)).collect();
    with_freshness(serde_json::json!({"view": view, "matches": items}), fresh)
}

pub fn callers_path_json_with(
    path: &str,
    matches: &[(String, RouteEntry)],
    imports: Option<&ImportMap>,
    fresh: &serde_json::Value,
) -> String {
    let items: Vec<_> = matches.iter().map(|(v, e)| section_value(e, imports, Some(v))).collect();
    with_freshness(serde_json::json!({"path": path, "matches": items}), Some(fresh))
}

/// Unified lookup evaluation shared by CLI and MCP once indexes are loaded.
pub fn answer_importers(
    index: &ImportMap,
    analyzed: &BTreeSet<String>,
    target: &str,
    depth: Option<usize>,
    fresh: Freshness,
) -> LookupOutcome {
    answer_importers_limited(index, analyzed, target, depth, None, fresh)
}

pub fn answer_importers_limited(
    index: &ImportMap,
    analyzed: &BTreeSet<String>,
    target: &str,
    depth: Option<usize>,
    limit: Option<usize>,
    fresh: Freshness,
) -> LookupOutcome {
    let mut hits = importers(index, target, depth);
    let total = hits.len();
    let truncated = limit.is_some_and(|cap| hits.len() > cap);
    if let Some(cap) = limit {
        hits.truncate(cap);
    }
    let fj = fresh.to_json();
    let json = if truncated {
        let items: Vec<_> = hits.iter().map(|(p, d)| serde_json::json!({"path": p, "depth": d})).collect();
        with_freshness(
            serde_json::json!({"target": target, "importers": items, "total": total, "truncated": true}),
            Some(&fj),
        )
    } else {
        importers_json_with(target, &hits, &fj)
    };
    let not_in_index = total == 0 && !path_in_index(index, target) && !analyzed.contains(target);
    let miss = (total == 0).then(|| importers_miss_with(index, analyzed, target, fresh.is_stale()));
    let mut text = if miss.is_some() { String::new() } else { importers_text(&hits) };
    if truncated {
        text.push_str(&format!("... and {} more ({total} total)\n", total - hits.len()));
    }
    LookupOutcome { freshness: fresh, text, json, miss, not_in_index }
}

pub fn package_as_target(symbols: &SymbolIndex, raw: &str) -> Option<(String, Vec<String>)> {
    let raw = raw.trim();
    let is_below = |path: &str, separators: &[char]| path.strip_prefix(raw).is_some_and(|rest| rest.starts_with(separators));
    for name in [raw.to_string(), raw.replace('-', "_")] {
        let subpackages = symbols.packages.iter().filter(|(path, _)| !raw.starts_with('@') && is_below(path, &['/']));
        let files: BTreeSet<&String> = symbols.packages.get(&name).into_iter().chain(subpackages.map(|(_, files)| files)).flatten().collect();
        if !files.is_empty() {
            return Some((name, files.into_iter().cloned().collect()));
        }
    }
    if !symbols.package_paths.iter().any(|path| path == raw || is_below(path, &['/', '.'])) {
        return None;
    }
    let names = [crate::resolve::package_name(raw), raw.split('.').next().unwrap_or(raw).to_string()];
    names.into_iter().find_map(|name| symbols.packages.get(&name).map(|files| (name.clone(), files.clone())))
}

pub fn symbol_needs_a_file(package: &str) -> String {
    format!("'{package}' is a package, and symbols can only be traced in files of this repository; leave out the symbol to list its importers")
}

pub fn answer_package_importers(
    index: &ImportMap,
    package: (String, Vec<String>),
    depth: Option<usize>,
    limit: Option<usize>,
    fresh: Freshness,
) -> LookupOutcome {
    let (name, files) = package;
    let mut index = index.clone();
    index.insert(name.clone(), files);
    answer_importers_limited(&index, &BTreeSet::new(), &name, depth, limit, fresh)
}

pub fn is_indexed(index: &ImportMap, analyzed: &BTreeSet<String>, target: &str) -> bool {
    analyzed.contains(target) || path_in_index(index, target)
}

pub struct SymbolImportersInput<'a> {
    pub index: &'a ImportMap,
    pub symbols: &'a SymbolIndex,
    pub analyzed: &'a BTreeSet<String>,
    pub target: &'a str,
    pub symbol: &'a str,
    pub depth: Option<usize>,
    pub limit: Option<usize>,
}

pub fn answer_symbol_importers(input: &SymbolImportersInput<'_>, fresh: Freshness) -> LookupOutcome {
    let mut hits = symbol_importers(input.symbols, input.target, input.symbol, input.depth);
    let total = hits.len();
    let truncated = input.limit.is_some_and(|cap| hits.len() > cap);
    if let Some(cap) = input.limit {
        hits.truncate(cap);
    }
    let fj = fresh.to_json();
    let items: Vec<_> = hits.iter().map(|(p, d)| serde_json::json!({"path": p, "depth": d})).collect();
    let mut payload = serde_json::json!({
        "target": input.target,
        "symbol": input.symbol,
        "importers": items,
    });
    if truncated {
        payload["total"] = serde_json::json!(total);
        payload["truncated"] = serde_json::json!(true);
    }
    let json = with_freshness(payload, Some(&fj));
    let not_in_index = total == 0 && !path_in_index(input.index, input.target) && !input.analyzed.contains(input.target);
    let miss = (total == 0).then(|| {
        if not_in_index {
            not_in_index_with(input.index, input.analyzed, input.target)
        } else {
            let tail = if fresh.is_stale() { ", or the index is stale" } else { "" };
            let mut known: BTreeSet<&str> = BTreeSet::new();
            if let Some(edges) = input.symbols.incoming.get(input.target) {
                for e in edges {
                    if e.imported != "*" {
                        known.insert(e.imported.as_str());
                    }
                }
            }
            if let Some(def) = input.symbols.default_exports.get(input.target) {
                known.insert(def.as_str());
            }
            let hint = if known.is_empty() {
                String::new()
            } else {
                let sample: Vec<&str> = known.into_iter().take(10).collect();
                format!("; imported symbols: {}", sample.join(", "))
            };
            format!("no importers of symbol '{}' from '{}'{} {hint}", input.symbol, input.target, tail)
                .replace(" ;", ";")
                .trim_end()
                .to_string()
        }
    });
    let mut text = if miss.is_some() { String::new() } else { importers_text(&hits) };
    if truncated {
        text.push_str(&format!("... and {} more ({total} total)\n", total - hits.len()));
    }
    LookupOutcome { freshness: fresh, text, json, miss, not_in_index }
}

pub fn answer_deps(
    index: &ImportMap,
    forward: Option<&ImportMap>,
    analyzed: &BTreeSet<String>,
    target: &str,
    fresh: Freshness,
) -> LookupOutcome {
    answer_deps_limited(index, forward, analyzed, target, None, fresh)
}

pub fn answer_deps_limited(
    index: &ImportMap,
    forward: Option<&ImportMap>,
    analyzed: &BTreeSet<String>,
    target: &str,
    limit: Option<usize>,
    fresh: Freshness,
) -> LookupOutcome {
    let mut hits = forward
        .map(|f| f.get(target).cloned().unwrap_or_default())
        .unwrap_or_else(|| deps(index, target));
    let total = hits.len();
    let truncated = limit.is_some_and(|cap| hits.len() > cap);
    if let Some(cap) = limit {
        hits.truncate(cap);
    }
    let fj = fresh.to_json();
    let json = if truncated {
        with_freshness(
            serde_json::json!({"file": target, "deps": hits, "total": total, "truncated": true}),
            Some(&fj),
        )
    } else {
        deps_json_with(target, &hits, &fj)
    };
    let not_in_index = total == 0 && !path_in_index(index, target) && !analyzed.contains(target);
    let miss = (total == 0).then(|| deps_miss_with(index, analyzed, target));
    let mut text = if miss.is_some() { String::new() } else { deps_text(&hits) };
    if truncated {
        text.push_str(&format!("... and {} more ({total} total)\n", total - hits.len()));
    }
    LookupOutcome { freshness: fresh, text, json, miss, not_in_index }
}

pub fn answer_callers(
    routes: &RouteMap,
    imports: Option<&ImportMap>,
    target: CallersTarget<'_>,
    fresh: Freshness,
) -> LookupOutcome {
    answer_callers_limited(routes, imports, target, None, fresh)
}

pub fn answer_callers_limited(
    routes: &RouteMap,
    imports: Option<&ImportMap>,
    target: CallersTarget<'_>,
    limit: Option<usize>,
    fresh: Freshness,
) -> LookupOutcome {
    let fj = fresh.to_json();
    match target {
        CallersTarget::Path(raw) => {
            let norm = normalize_route_path(raw);
            let mut matches = callers_for_path(routes, raw);
            let total = matches.len();
            let truncated = limit.is_some_and(|cap| matches.len() > cap);
            if let Some(cap) = limit {
                matches.truncate(cap);
            }
            let miss = (total == 0).then(|| callers_path_miss(routes, raw, fresh.is_stale()));
            let eff_imp = if miss.is_some() { None } else { imports };
            let json = if truncated {
                let mut val: serde_json::Value =
                    serde_json::from_str(&callers_path_json_with(&norm, &matches, eff_imp, &fj))
                        .unwrap_or_default();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("total".into(), serde_json::json!(total));
                    obj.insert("truncated".into(), serde_json::json!(true));
                }
                val.to_string()
            } else {
                callers_path_json_with(&norm, &matches, eff_imp, &fj)
            };
            let mut text = if miss.is_some() { String::new() } else { callers_path_text(&matches, eff_imp) };
            if truncated {
                text.push_str(&format!("... and {} more ({total} total)\n", total - matches.len()));
            }
            LookupOutcome { freshness: fresh, text, json, miss, not_in_index: false }
        }
        CallersTarget::View(view) => {
            let mut matches = routes.get(view).cloned().unwrap_or_default();
            let total = matches.len();
            let truncated = limit.is_some_and(|cap| matches.len() > cap);
            if let Some(cap) = limit {
                matches.truncate(cap);
            }
            let miss = (total == 0).then(|| callers_miss(routes, view, fresh.is_stale()));
            let eff_imp = if miss.is_some() { None } else { imports };
            let json = if truncated {
                let mut val: serde_json::Value =
                    serde_json::from_str(&callers_json_with(view, &matches, eff_imp, &fj))
                        .unwrap_or_default();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("total".into(), serde_json::json!(total));
                    obj.insert("truncated".into(), serde_json::json!(true));
                }
                val.to_string()
            } else {
                callers_json_with(view, &matches, eff_imp, &fj)
            };
            let mut text = if miss.is_some() { String::new() } else { callers_text(&matches, eff_imp) };
            if truncated {
                text.push_str(&format!("... and {} more ({total} total)\n", total - matches.len()));
            }
            LookupOutcome { freshness: fresh, text, json, miss, not_in_index: false }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactRoute {
    pub view: String,
    pub file: String,
    pub routes: Vec<String>,
    pub callers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactReport {
    pub changed: Vec<String>,
    pub affected_source: Vec<(String, usize)>,
    pub affected_tests: Vec<(String, usize)>,
    pub affected_routes: Vec<ImpactRoute>,
}

pub fn compute_impact(
    index: &ImportMap,
    routes: Option<&RouteMap>,
    changed: &[String],
    max_depth: Option<usize>,
) -> ImpactReport {
    let changed_set: BTreeSet<String> = changed.iter().filter(|s| !s.is_empty()).cloned().collect();
    let changed_list: Vec<String> = changed_set.iter().cloned().collect();

    let mut routes_by_file: BTreeMap<&str, Vec<(&str, &RouteEntry)>> = BTreeMap::new();
    if let Some(rm) = routes {
        for (view, entries) in rm {
            for entry in entries {
                routes_by_file.entry(entry.file.as_str()).or_default().push((view.as_str(), entry));
            }
        }
    }

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    for c in &changed_list {
        seen.insert(c.clone(), 0);
        queue.push_back((c.clone(), 0));
    }

    let mut triggered_routes: BTreeMap<(String, String), ImpactRoute> = BTreeMap::new();

    while let Some((node, depth)) = queue.pop_front() {
        if seen.get(&node).is_some_and(|&best| depth > best) {
            continue;
        }
        let can_step = max_depth.is_none_or(|m| depth < m);

        if let Some(entries) = routes_by_file.get(node.as_str()) {
            for &(view, entry) in entries {
                triggered_routes.entry((view.to_string(), entry.file.clone())).or_insert_with(|| ImpactRoute {
                    view: view.to_string(),
                    file: entry.file.clone(),
                    routes: entry.routes.clone(),
                    callers: entry.callers.clone(),
                });
                if can_step {
                    for caller in &entry.callers {
                        if !changed_set.contains(caller) && seen.get(caller).is_none_or(|&d| depth + 1 < d) {
                            seen.insert(caller.clone(), depth + 1);
                            queue.push_back((caller.clone(), depth + 1));
                        }
                    }
                }
            }
        }

        if can_step
            && let Some(parents) = index.get(&node)
        {
            for p in parents {
                if !changed_set.contains(p) && seen.get(p).is_none_or(|&d| depth + 1 < d) {
                    seen.insert(p.clone(), depth + 1);
                    queue.push_back((p.clone(), depth + 1));
                }
            }
        }
    }

    let mut affected_source = Vec::new();
    let mut affected_tests = Vec::new();
    for (path, depth) in seen {
        if crate::inventory::is_test_path(&path) {
            affected_tests.push((path, depth));
        } else if depth >= 1 && !changed_set.contains(&path) {
            affected_source.push((path, depth));
        }
    }
    affected_source.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    affected_tests.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    let affected_routes: Vec<ImpactRoute> = triggered_routes.into_values().collect();

    ImpactReport {
        changed: changed_list,
        affected_source,
        affected_tests,
        affected_routes,
    }
}

pub fn impact_text(report: &ImpactReport, tests_only: bool) -> String {
    if tests_only {
        return report.affected_tests.iter().map(|(p, _)| format!("{p}\n")).collect();
    }
    let mut out = String::new();
    if !report.affected_source.is_empty() {
        out.push_str("Source:\n");
        for (p, d) in &report.affected_source {
            out.push_str(&format!("  {d}  {p}\n"));
        }
    }
    if !report.affected_tests.is_empty() {
        out.push_str("Tests:\n");
        for (p, d) in &report.affected_tests {
            out.push_str(&format!("  {d}  {p}\n"));
        }
    }
    if !report.affected_routes.is_empty() {
        out.push_str("Routes:\n");
        for r in &report.affected_routes {
            out.push_str(&format!(
                "  {}  {}  (routes: {})  -> {}\n",
                r.view,
                r.file,
                r.routes.join(", "),
                r.callers.join(", ")
            ));
        }
    }
    out
}

pub fn impact_json_with(report: &ImpactReport, tests_only: bool, fresh: &serde_json::Value) -> String {
    let to_items = |rows: &[(String, usize)]| -> Vec<serde_json::Value> {
        rows.iter().map(|(p, d)| serde_json::json!({"path": p, "depth": d})).collect()
    };
    let value = if tests_only {
        serde_json::json!({
            "changed": report.changed,
            "affected_tests": to_items(&report.affected_tests),
        })
    } else {
        let mut obj = serde_json::json!({
            "changed": report.changed,
            "affected_source": to_items(&report.affected_source),
            "affected_tests": to_items(&report.affected_tests),
        });
        if !report.affected_routes.is_empty() {
            let routes: Vec<serde_json::Value> = report
                .affected_routes
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "view": r.view,
                        "file": r.file,
                        "routes": r.routes,
                        "callers": r.callers,
                    })
                })
                .collect();
            obj["affected_routes"] = serde_json::json!(routes);
        }
        obj
    };
    with_freshness(value, Some(fresh))
}

pub struct ImpactQuery<'a> {
    pub changed: &'a [String],
    pub depth: Option<usize>,
    pub limit: Option<usize>,
    pub tests_only: bool,
    pub deleted: &'a DeletedLinks,
}

pub fn answer_impact(
    index: &ImportMap,
    routes: Option<&RouteMap>,
    req: &ImpactQuery<'_>,
    fresh: Freshness,
) -> LookupOutcome {
    let deleted = req.deleted;
    let mut report = if deleted.paths.is_empty() {
        compute_impact(index, routes, req.changed, req.depth)
    } else {
        let mut index = index.clone();
        for (target, importers) in &deleted.importers {
            let known = index.entry(target.clone()).or_default();
            known.extend(importers.iter().cloned());
        }
        let mut routes = routes.cloned().unwrap_or_default();
        for (view, entries) in &deleted.routes {
            routes.entry(view.clone()).or_default().extend(entries.iter().cloned());
        }
        compute_impact(&index, Some(&routes), req.changed, req.depth)
    };
    report.affected_tests.retain(|(path, _)| !deleted.paths.contains(path));
    let total_source = report.affected_source.len();
    let total_tests = report.affected_tests.len();
    let src_truncated = !req.tests_only && req.limit.is_some_and(|cap| total_source > cap);
    let tests_truncated = req.limit.is_some_and(|cap| total_tests > cap);
    if let Some(cap) = req.limit {
        report.affected_source.truncate(cap);
        report.affected_tests.truncate(cap);
    }
    let fj = fresh.to_json();
    let json = if src_truncated || tests_truncated || !deleted.unrecovered.is_empty() {
        let mut val: serde_json::Value =
            serde_json::from_str(&impact_json_with(&report, req.tests_only, &fj)).unwrap_or_default();
        if let Some(obj) = val.as_object_mut() {
            if !deleted.unrecovered.is_empty() {
                obj.insert("not_analyzed".into(), serde_json::json!(deleted.unrecovered));
            }
            if src_truncated || tests_truncated {
                obj.insert("truncated".into(), serde_json::json!(true));
            }
            if src_truncated {
                obj.insert("total_source".into(), serde_json::json!(total_source));
            }
            if tests_truncated {
                obj.insert("total_tests".into(), serde_json::json!(total_tests));
            }
        }
        val.to_string()
    } else {
        impact_json_with(&report, req.tests_only, &fj)
    };
    let empty = if req.tests_only {
        total_tests == 0
    } else {
        total_source == 0 && total_tests == 0 && report.affected_routes.is_empty()
    };
    let miss = empty.then(|| {
        let noun = if req.tests_only { "affected tests" } else { "affected files or tests" };
        let tail = if fresh.is_stale() { ", or the index is stale" } else { "" };
        if !deleted.unrecovered.is_empty() {
            format!("cannot tell what is affected: {} not found on disk or in git", deleted.unrecovered.join(", "))
        } else if report.changed.is_empty() {
            "no changed files detected".into()
        } else {
            format!("no {noun} for {} changed file(s){tail}", report.changed.len())
        }
    });
    let text = if miss.is_some() {
        String::new()
    } else if req.tests_only {
        impact_text(&report, true)
    } else {
        let mut out = String::new();
        if !report.affected_source.is_empty() {
            out.push_str("Source:\n");
            for (p, d) in &report.affected_source {
                out.push_str(&format!("  {d}  {p}\n"));
            }
            if src_truncated {
                out.push_str(&format!("  ... and {} more ({total_source} total)\n", total_source - report.affected_source.len()));
            }
        }
        if !report.affected_tests.is_empty() {
            out.push_str("Tests:\n");
            for (p, d) in &report.affected_tests {
                out.push_str(&format!("  {d}  {p}\n"));
            }
            if tests_truncated {
                out.push_str(&format!("  ... and {} more ({total_tests} total)\n", total_tests - report.affected_tests.len()));
            }
        }
        if !report.affected_routes.is_empty() {
            out.push_str("Routes:\n");
            for r in &report.affected_routes {
                out.push_str(&format!(
                    "  {}  {}  (routes: {})  -> {}\n",
                    r.view,
                    r.file,
                    r.routes.join(", "),
                    r.callers.join(", ")
                ));
            }
        }
        out
    };
    LookupOutcome { freshness: fresh, text, json, miss, not_in_index: empty && !deleted.unrecovered.is_empty() }
}

pub struct ImportersQuery<'a> {
    pub symbol: Option<&'a str>,
    pub depth: Option<usize>,
    pub limit: Option<usize>,
}

/// CLI helper: resolves freshness, reads `imports.md` and `analyzed_paths`, then answers.
pub fn run_file_lookup(
    repo: &Path,
    dir: &Path,
    file: &str,
    refresh: bool,
    opts: &ImportersQuery<'_>,
    is_deps: bool,
) -> Result<LookupOutcome, (String, Option<String>)> {
    let target = normalize_target(repo, file).map_err(|e| (e, None))?;
    let fresh = freshness::resolve(repo, dir, refresh);
    let text = index_text(dir, "imports.md", &repo.display().to_string())
        .map_err(|e| (e, Some(fresh.summary_line())))?;
    let index = parse_imports(&text);
    let analyzed = analyzed_paths(dir);
    if is_deps {
        return Ok(answer_deps_limited(&index, None, &analyzed, &target, opts.limit, fresh));
    }
    if let Some(symbol) = opts.symbol {
        let symbols = SymbolIndex::load(dir).ok_or_else(|| {
            (
                format!(
                    "no symbol index under {}; pass --refresh or run codearch {} first",
                    dir.display(),
                    repo.display()
                ),
                Some(fresh.summary_line()),
            )
        })?;
        if !is_indexed(&index, &analyzed, &target)
            && let Some((name, _)) = package_as_target(&symbols, file)
        {
            return Err((symbol_needs_a_file(&name), Some(fresh.summary_line())));
        }
        return Ok(answer_symbol_importers(
            &SymbolImportersInput {
                index: &index,
                symbols: &symbols,
                analyzed: &analyzed,
                target: &target,
                symbol,
                depth: opts.depth,
                limit: opts.limit,
            },
            fresh,
        ));
    }
    if !is_indexed(&index, &analyzed, &target)
        && let Some(package) = SymbolIndex::load(dir).and_then(|s| package_as_target(&s, file))
    {
        return Ok(answer_package_importers(&index, package, opts.depth, opts.limit, fresh));
    }
    Ok(answer_importers_limited(&index, &analyzed, &target, opts.depth, opts.limit, fresh))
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
        let with: serde_json::Value = serde_json::from_str(&importers_json_with("src/a.ts", &hits, &fresh)).unwrap();
        assert_eq!(with["freshness"], fresh);
        assert_eq!(with["importers"], plain["importers"]);
        let callers: serde_json::Value = serde_json::from_str(&callers_json_with("V", &[], None, &fresh)).unwrap();
        assert_eq!(callers["freshness"], fresh);
        assert_eq!(callers["view"], "V");
    }

    #[test]
    fn miss_messages_name_staleness_only_when_stale() {
        let mut index = BTreeMap::new();
        index.insert("src/b.ts".into(), vec!["src/a.ts".into()]);
        index.insert("src/leaf.ts".into(), Vec::new());
        assert_eq!(importers_miss(&index, "src/a.ts", false), "no importers for 'src/a.ts': nothing imports it, or it was not analyzed");
        assert_eq!(importers_miss(&index, "src/leaf.ts", false), "no importers for 'src/leaf.ts': nothing imports it, or it was not analyzed");
        assert!(importers_miss(&index, "src/a.ts", true).ends_with("or the index is stale"));
        let absent = importers_miss(&index, "src/missing.ts", false);
        assert_eq!(absent, "'src/missing.ts' is not in the index");
        assert!(!absent.contains("stale"));
        let hinted = importers_miss(&index, "SRC/B", false);
        assert!(hinted.starts_with("'SRC/B' is not in the index") && hinted.contains("similar indexed paths: src/b.ts"));
        let mut views = BTreeMap::new();
        views.insert("TagViewSet".into(), Vec::new());
        let fresh = callers_miss(&views, "tag", false);
        assert!(fresh.contains("similar indexed views: TagViewSet") && !fresh.contains("stale"));
        assert!(callers_miss(&views, "tag", true).ends_with("so the view may be new"));
    }

    #[test]
    fn deps_inverts_the_import_index() {
        let idx = parse_imports("src/a.ts ← src/b.ts, src/c.ts\nsrc/b.ts ← src/c.ts\n");
        assert_eq!(deps(&idx, "src/c.ts"), vec!["src/a.ts", "src/b.ts"]);
        assert!(deps(&idx, "src/a.ts").is_empty());
        assert_eq!(deps_miss(&idx, "src/a.ts"), "no dependencies for 'src/a.ts'");
        assert_eq!(deps_miss(&idx, "nope.ts"), "'nope.ts' is not in the index");
        let fresh = serde_json::json!({"state": "fresh"});
        let value: serde_json::Value = serde_json::from_str(&deps_json_with("src/c.ts", &deps(&idx, "src/c.ts"), &fresh)).unwrap();
        assert_eq!(value["file"], "src/c.ts");
        assert_eq!(value["deps"], serde_json::json!(["src/a.ts", "src/b.ts"]));
        assert_eq!(value["freshness"], fresh);
        assert_eq!(deps_text(&deps(&idx, "src/c.ts")), "src/a.ts\nsrc/b.ts\n");
    }

    #[test]
    fn imports_parse_and_round_trip() {
        let idx = parse_imports("# Imports — t (3 edges, 2 files, 100% res, 0 unres)\nsrc/a.ts ← src/b.ts, src/c.ts\nsrc/b.ts ← src/c.ts\n");
        assert_eq!(idx.get("src/a.ts").unwrap(), &vec!["src/b.ts", "src/c.ts"]);
        assert_eq!(idx.len(), 2);
        let built = crate::render::import_index("t", &["src/a.ts", "src/b.ts", "src/c.ts"], &[vec![1], vec![2], vec![]], 1.0, 0);
        let back = parse_imports(&built.markdown);
        assert_eq!(back.get("src/a.ts").unwrap(), &vec!["src/b.ts"]);
        assert_eq!(back.get("src/b.ts").unwrap(), &vec!["src/c.ts"]);
        assert_eq!(back.len(), 2);
    }

    #[test]
    fn routes_round_trip_through_the_writer() {
        use crate::types::{FileClass, FileRecord, Language};
        let inv = crate::inventory::Inventory {
            root: ".".into(),
            files: ["src/views.py", "ui/a.ts", "ui/b.ts"]
                .iter()
                .enumerate()
                .map(|(id, rel)| FileRecord {
                    id,
                    rel: (*rel).into(),
                    abs: (*rel).into(),
                    language: if rel.ends_with(".py") { Language::Python } else { Language::Ts },
                    bytes: 10,
                    loc: 2,
                    class: FileClass::Source,
                })
                .collect(),
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        };
        let links = vec![
            crate::contract::RouteLink { view: "TagViewSet".into(), view_file: 0, routes: vec!["tags".into()], callers: vec![1, 2] },
            crate::contract::RouteLink { view: "DocView".into(), view_file: 0, routes: vec!["documents".into(), "documents/notes".into()], callers: vec![1] },
        ];
        let parsed = parse_routes(&crate::contract::routes_markdown(&inv, &links));
        assert_eq!(parsed["TagViewSet"], vec![RouteEntry { file: "src/views.py".into(), routes: vec!["tags".into()], callers: vec!["ui/a.ts".into(), "ui/b.ts".into()] }]);
        assert_eq!(parsed["DocView"][0].routes, vec!["documents", "documents/notes"]);
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn callers_carry_their_direct_importers_when_the_index_is_there() {
        let imports = parse_imports("ui/a.ts ← ui/x.ts, ui/y.ts\nui/x.ts ← ui/deep.ts\n");
        let m = vec![RouteEntry { file: "v.py".into(), routes: vec!["tags".into()], callers: vec!["ui/a.ts".into(), "ui/b.ts".into()] }];
        let json: serde_json::Value = serde_json::from_str(&callers_json("V", &m, Some(&imports))).unwrap();
        assert_eq!(json["matches"][0]["importers"], serde_json::json!({"ui/a.ts": ["ui/x.ts", "ui/y.ts"]}));
        assert_eq!(json["matches"][0]["callers"], serde_json::json!(["ui/a.ts", "ui/b.ts"]));
        let bare: serde_json::Value = serde_json::from_str(&callers_json("V", &m, None)).unwrap();
        assert!(bare["matches"][0].get("importers").is_none());
        assert_eq!(callers_text(&m, Some(&imports)), "v.py  (routes: tags)\n  ui/a.ts\n    imported by: ui/x.ts, ui/y.ts\n  ui/b.ts\n");
        assert_eq!(callers_text(&m, None), "v.py  (routes: tags)\n  ui/a.ts\n  ui/b.ts\n");
    }

    #[test]
    fn callers_for_path_matches_and_keeps_multiple_sections() {
        let index = parse_routes("# Routes\nTagView @ views.py [tags, tags/extra] ← ui/api.ts\nOther @ other.py [tags] ← ui/other.ts\n");
        let hits = callers_for_path(&index, " /tags/ ");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, "Other");
        assert_eq!(hits[1].0, "TagView");
        assert_eq!(callers_for_path(&index, "tags/extra")[0].0, "TagView");
        assert!(callers_for_path(&index, "missing").is_empty());
        assert_eq!(callers_path_text(&hits, None), "Other  other.py  (routes: tags)\n  ui/other.ts\nTagView  views.py  (routes: tags, tags/extra)\n  ui/api.ts\n");
        let json: serde_json::Value = serde_json::from_str(&callers_path_json_with("tags", &hits, None, &serde_json::json!({"state": "fresh"}))).unwrap();
        assert_eq!(json["path"], "tags");
        assert!(json.get("view").is_none());
        assert_eq!(json["matches"][0]["view"], "Other");
        let multi = parse_routes("# Routes\nV @ a.py [x] ← f1.ts\nV @ b.py [y] ← f2.ts\n");
        assert_eq!(multi["V"].len(), 2);
        assert_eq!(multi["V"][1].file, "b.py");
    }

    #[test]
    fn legacy_routes_markdown_still_parses() {
        let index = parse_routes("## `TagView` — `views.py`\n\nRoutes: `tags`, `tags/extra`\n\n- `ui/api.ts`\n");
        assert_eq!(index["TagView"], vec![RouteEntry { file: "views.py".into(), routes: vec!["tags".into(), "tags/extra".into()], callers: vec!["ui/api.ts".into()] }]);
    }

    #[test]
    fn walk_records_smallest_depth_and_handles_cycles() {
        let idx: ImportMap = [("a", vec!["b", "c"]), ("b", vec!["c", "d"]), ("c", vec!["a", "d"]), ("d", vec![])]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into_iter().map(str::to_string).collect()))
            .collect();
        assert_eq!(importers(&idx, "a", None), vec![("b".into(), 1), ("c".into(), 1), ("d".into(), 2)]);
        assert_eq!(importers(&idx, "a", Some(1)), vec![("b".into(), 1), ("c".into(), 1)]);
        assert!(importers(&idx, "missing", None).is_empty());
        let cyc: ImportMap = [("a", vec!["b"]), ("b", vec!["a"])]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into_iter().map(str::to_string).collect()))
            .collect();
        assert_eq!(importers(&cyc, "a", None), vec![("b".into(), 1)]);
    }

    #[test]
    fn normalize_handles_relative_and_absolute_paths() {
        let repo = Path::new(".");
        assert_eq!(normalize_target(repo, "src/a.ts").unwrap(), "src/a.ts");
        assert_eq!(normalize_target(repo, "./src/a.ts").unwrap(), "src/a.ts");
        assert_eq!(normalize_target(repo, r"src\a.ts").unwrap(), "src/a.ts");
        assert!(normalize_target(repo, "../outside.ts").is_err());
        assert!(normalize_target(repo, "src/../../outside.ts").is_err());
        let tmp = std::env::temp_dir().join(format!("codearch-query-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(tmp.join("src/a.ts"), "x").unwrap();
        assert_eq!(normalize_target(&tmp, tmp.join("src/a.ts").to_str().unwrap()).unwrap(), "src/a.ts");
        std::fs::write(tmp.join("other.ts"), "x").unwrap();
        assert!(normalize_target(&tmp.join("src"), tmp.join("other.ts").to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn impact_bridges_cross_language_routes_tests_and_depth_cap() {
        let imports = parse_imports(
            "backend/db.py ← backend/views.py\n\
             frontend/api.ts ← frontend/list.ts, frontend/api.test.ts\n\
             frontend/list.ts ← frontend/list.spec.ts\n",
        );
        let routes = parse_routes("# Routes\nUsersView @ backend/views.py [api/users] ← frontend/api.ts\n");

        let report = compute_impact(&imports, Some(&routes), &["backend/db.py".into()], None);
        assert_eq!(
            report.affected_source,
            vec![
                ("backend/views.py".into(), 1),
                ("frontend/api.ts".into(), 2),
                ("frontend/list.ts".into(), 3),
            ]
        );
        assert_eq!(
            report.affected_tests,
            vec![
                ("frontend/api.test.ts".into(), 3),
                ("frontend/list.spec.ts".into(), 4),
            ]
        );
        assert_eq!(report.affected_routes.len(), 1);
        assert_eq!(report.affected_routes[0].view, "UsersView");

        // Depth cap 2 stops at frontend/api.ts and excludes depth-3 tests.
        let capped = compute_impact(&imports, Some(&routes), &["backend/db.py".into()], Some(2));
        assert_eq!(capped.affected_source, vec![("backend/views.py".into(), 1), ("frontend/api.ts".into(), 2)]);
        assert!(capped.affected_tests.is_empty());

        // Directly edited test file appears at depth 0 in affected_tests and never in affected_source.
        let edited_test = compute_impact(&imports, Some(&routes), &["frontend/api.test.ts".into()], None);
        assert!(edited_test.affected_source.is_empty());
        assert_eq!(edited_test.affected_tests, vec![("frontend/api.test.ts".into(), 0)]);
        assert_eq!(impact_text(&report, true), "frontend/api.test.ts\nfrontend/list.spec.ts\n");

        let missing = index_text(Path::new("nonexistent-codearch-dir"), "imports.md", ".").unwrap_err();
        assert!(missing.contains("pass --refresh or run codearch . first"), "unexpected error: {missing}");
    }

    #[test]
    fn importers_and_impact_limit_truncates_deterministically() {
        let imports = parse_imports(
            "src/core.ts ← src/a.ts, src/b.ts, src/c.ts, src/a.test.ts, src/b.test.ts\n",
        );
        let analyzed: BTreeSet<String> = [
            "src/core.ts",
            "src/a.ts",
            "src/b.ts",
            "src/c.ts",
            "src/a.test.ts",
            "src/b.test.ts",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();

        let fresh = || Freshness {
            state: crate::freshness::State::Fresh,
            index_age_minutes: Some(0),
            changed_count: 0,
            changed: Vec::new(),
            refreshed: false,
            refresh_error: None,
        };

        let imp_out = answer_importers_limited(
            &imports,
            &analyzed,
            "src/core.ts",
            None,
            Some(2),
            fresh(),
        );
        assert!(imp_out.miss.is_none());
        assert!(imp_out.text.contains("... and 3 more (5 total)"));
        let imp_val: serde_json::Value = serde_json::from_str(&imp_out.json).unwrap();
        assert_eq!(imp_val["importers"].as_array().unwrap().len(), 2);
        assert_eq!(imp_val["total"], 5);
        assert_eq!(imp_val["truncated"], true);

        let full_imp = answer_importers_limited(
            &imports,
            &analyzed,
            "src/core.ts",
            None,
            Some(10),
            fresh(),
        );
        let full_val: serde_json::Value = serde_json::from_str(&full_imp.json).unwrap();
        assert!(full_val.get("truncated").is_none());
        assert!(full_val.get("total").is_none());

        let changed = vec!["src/core.ts".to_string()];
        let impact_out = answer_impact(
            &imports,
            None,
            &ImpactQuery { changed: &changed, depth: None, limit: Some(1), tests_only: false, deleted: &DeletedLinks::default() },
            fresh(),
        );
        assert!(impact_out.text.contains("... and 2 more (3 total)"));
        assert!(impact_out.text.contains("... and 1 more (2 total)"));
        let impact_val: serde_json::Value = serde_json::from_str(&impact_out.json).unwrap();
        assert_eq!(impact_val["affected_source"].as_array().unwrap().len(), 1);
        assert_eq!(impact_val["affected_tests"].as_array().unwrap().len(), 1);
        assert_eq!(impact_val["truncated"], true);
        assert_eq!(impact_val["total_source"], 3);
        assert_eq!(impact_val["total_tests"], 2);

        // --tests-only stdout must stay pure file paths even when truncated.
        let tests_only = answer_impact(
            &imports,
            None,
            &ImpactQuery { changed: &changed, depth: None, limit: Some(1), tests_only: true, deleted: &DeletedLinks::default() },
            fresh(),
        );
        assert_eq!(tests_only.text, "src/a.test.ts\n");
        let to_val: serde_json::Value = serde_json::from_str(&tests_only.json).unwrap();
        assert_eq!(to_val["truncated"], true);
        assert_eq!(to_val["total_tests"], 2);
        assert!(to_val.get("total_source").is_none());
    }

    #[test]
    fn symbol_importers_traces_barrels_aliases_defaults_and_cycles() {
        use crate::cache::{SymbolEdge, SymbolIndex};

        let mut incoming: BTreeMap<String, Vec<SymbolEdge>> = BTreeMap::new();
        // token.ts -> auth/index.ts (aliased re-export) & direct.ts (unrelated symbol) & ns.ts (import * as)
        incoming.insert(
            "src/auth/token.ts".into(),
            vec![
                SymbolEdge { from: "src/auth/index.ts".into(), imported: "signToken".into(), exported: Some("makeJwt".into()) },
                SymbolEdge { from: "src/auth/index.ts".into(), imported: "verifyToken".into(), exported: Some("verifyToken".into()) },
                SymbolEdge { from: "src/direct_other.ts".into(), imported: "verifyToken".into(), exported: None },
                SymbolEdge { from: "src/ns_consumer.ts".into(), imported: "*".into(), exported: None },
            ],
        );
        // auth/index.ts -> barrel2.ts (export *), login.ts (imports makeJwt), profile.ts (imports verifyToken)
        incoming.insert(
            "src/auth/index.ts".into(),
            vec![
                SymbolEdge { from: "src/barrel2.ts".into(), imported: "*".into(), exported: Some("*".into()) },
                SymbolEdge { from: "src/login.ts".into(), imported: "makeJwt".into(), exported: None },
                SymbolEdge { from: "src/profile.ts".into(), imported: "verifyToken".into(), exported: None },
            ],
        );
        // barrel2.ts <-> auth/index.ts cycle + deep.ts consumer of makeJwt
        incoming.insert(
            "src/barrel2.ts".into(),
            vec![
                SymbolEdge { from: "src/auth/index.ts".into(), imported: "*".into(), exported: Some("*".into()) },
                SymbolEdge { from: "src/deep.ts".into(), imported: "makeJwt".into(), exported: None },
            ],
        );
        // Default export test: Button.tsx default_export = "Button", export * skips default, DirectBtn imports default
        let mut default_exports = BTreeMap::new();
        default_exports.insert("src/Button.tsx".into(), "Button".into());
        incoming.insert(
            "src/Button.tsx".into(),
            vec![
                SymbolEdge { from: "src/ui/index.ts".into(), imported: "*".into(), exported: Some("*".into()) },
                SymbolEdge { from: "src/ui/named.ts".into(), imported: "default".into(), exported: Some("Btn".into()) },
                SymbolEdge { from: "src/DirectBtn.tsx".into(), imported: "default".into(), exported: None },
            ],
        );
        incoming.insert(
            "src/ui/named.ts".into(),
            vec![SymbolEdge { from: "src/Page.tsx".into(), imported: "Btn".into(), exported: None }],
        );

        let symbols = SymbolIndex { version: crate::cache::FORMAT, default_exports, incoming, type_only_edges: BTreeMap::new(), broken_imports: Vec::new(), api_gaps: Default::default(), packages: Default::default(), package_paths: Default::default() };

        let hits = symbol_importers(&symbols, "src/auth/token.ts", "signToken", None);
        assert_eq!(
            hits,
            vec![
                ("src/auth/index.ts".into(), 1),
                ("src/ns_consumer.ts".into(), 1),
                ("src/barrel2.ts".into(), 2),
                ("src/login.ts".into(), 2),
                ("src/deep.ts".into(), 3),
            ]
        );
        // Depth cap 1 returns only direct importers/barrels.
        assert_eq!(
            symbol_importers(&symbols, "src/auth/token.ts", "signToken", Some(1)),
            vec![("src/auth/index.ts".into(), 1), ("src/ns_consumer.ts".into(), 1)]
        );
        // Default export queried by its declaration name finds default importers & named default re-exports,
        // and does NOT erroneously flow through `export *` (`ui/index.ts` excluded for `default`, though `Button` as named would match `export *`).
        let def_hits = symbol_importers(&symbols, "src/Button.tsx", "default", None);
        assert_eq!(
            def_hits,
            vec![
                ("src/DirectBtn.tsx".into(), 1),
                ("src/ui/named.ts".into(), 1),
                ("src/Page.tsx".into(), 2),
            ]
        );
        let named_def_hits = symbol_importers(&symbols, "src/Button.tsx", "Button", None);
        assert!(named_def_hits.iter().any(|(p, d)| p == "src/DirectBtn.tsx" && *d == 1));
        assert!(named_def_hits.iter().any(|(p, d)| p == "src/Page.tsx" && *d == 2));

        // Symbol miss on an indexed file lists actually-imported symbols so agents recover in 1 turn.
        let mut named_only = symbols.clone();
        named_only.incoming.insert(
            "src/auth/only_named.ts".into(),
            vec![
                SymbolEdge { from: "src/a.ts".into(), imported: "signToken".into(), exported: None },
                SymbolEdge { from: "src/b.ts".into(), imported: "verifyToken".into(), exported: None },
            ],
        );
        let index = parse_imports("src/auth/only_named.ts ← src/a.ts, src/b.ts\n");
        let fresh = Freshness {
            state: crate::freshness::State::Fresh,
            index_age_minutes: Some(0),
            changed_count: 0,
            changed: Vec::new(),
            refreshed: false,
            refresh_error: None,
        };
        let miss = answer_symbol_importers(
            &SymbolImportersInput {
                index: &index,
                symbols: &named_only,
                analyzed: &BTreeSet::new(),
                target: "src/auth/only_named.ts",
                symbol: "signTokn",
                depth: None,
                limit: None,
            },
            fresh,
        );
        let msg = miss.miss.expect("miss expected");
        assert!(msg.contains("imported symbols: signToken, verifyToken"), "got: {msg}");
    }
}
