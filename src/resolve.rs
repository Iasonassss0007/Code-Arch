//! Stage 3 — Resolve: turns raw specifier strings into concrete `FileId` edges
//! and stitches cross-file Django/FastAPI/Flask route prefixes.

use crate::inventory::Inventory;
use crate::parse::{DJANGO_INCLUDE_MARKER, FileParse, Route};
use crate::profile::{self, PathMappings, WorkspacePackage};
use crate::types::FileId;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// Fast FNV-1a hasher for internal path-key lookup tables (no cryptographic DoS needed).
#[derive(Default)]
struct FnvHasher(u64);
impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 { 0xcbf29ce484222325 } else { self.0 };
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }
}
type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FnvHasher>>;
type FastSet<T> = HashSet<T, BuildHasherDefault<FnvHasher>>;

const EXT_PRECEDENCE: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "vue", "svelte", "py"];
const NODE_BUILTINS: &[&str] = &[
    "assert", "buffer", "child_process", "cluster", "console", "crypto", "dgram", "dns", "events",
    "fs", "http", "http2", "https", "net", "os", "path", "perf_hooks", "process", "querystring",
    "readline", "stream", "string_decoder", "timers", "tls", "tty", "url", "util", "v8", "vm",
    "worker_threads", "zlib",
];
const ASSET_EXTS: &[&str] = &[
    "css", "scss", "sass", "less", "styl", "json", "json5", "svg", "png", "jpg", "jpeg", "gif",
    "webp", "avif", "ico", "woff", "woff2", "ttf", "otf", "html", "md", "mdx", "txt", "yaml",
    "yml", "graphql", "gql", "wasm",
];

pub type ResolvedSymbolEdge = (FileId, FileId, String, Option<String>);

#[derive(Debug, Default)]
pub struct Resolution {
    pub edges: Vec<(FileId, FileId)>,
    pub symbol_edges: Vec<ResolvedSymbolEdge>,
    /// Directed edges `(from, to)` that are exclusively TypeScript type-only imports/re-exports.
    pub type_only_edges: Vec<(FileId, FileId)>,
    pub externals: BTreeMap<String, usize>,
    pub file_externals: Vec<Vec<String>>,
    pub unresolved: Vec<(FileId, String)>,
    pub resolution_rate: f64,
    pub asset_refs: usize,
    pub excluded_refs: usize,
}

impl Resolution {
    pub fn top_externals(&self, n: usize) -> Vec<(&str, usize)> {
        let mut v: Vec<(&str, usize)> = self.externals.iter().map(|(k, c)| (k.as_str(), *c)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v.truncate(n);
        v
    }
}

struct FileIndex<'a> {
    by_key: FastMap<&'a str, (FileId, usize)>,
}

impl<'a> FileIndex<'a> {
    fn build(inv: &'a Inventory) -> FileIndex<'a> {
        let mut by_key: FastMap<&'a str, (FileId, usize)> =
            FastMap::with_capacity_and_hasher(inv.len() * 2 + inv.len() / 8 + 16, Default::default());
        for f in &inv.files {
            let rel = f.rel.as_str();
            let ext = rel.rsplit('.').next().unwrap_or("");
            let r = EXT_PRECEDENCE.iter().position(|e| *e == ext).unwrap_or(EXT_PRECEDENCE.len());
            // Exact path always wins (rank 0 sentinel via `usize::MAX`? Use `insert` directly with rank 0).
            by_key.insert(rel, (f.id, 0));
            let stemmed = strip_extension_slice(rel);
            let r1 = r + 1;
            insert_ranked(&mut by_key, stemmed, f.id, r1);
            if let Some(dir) = stemmed.strip_suffix("/index") {
                insert_ranked(&mut by_key, dir, f.id, r1);
            } else if stemmed == "index" {
                insert_ranked(&mut by_key, "", f.id, r1);
            }
            if let Some(dir) = stemmed.strip_suffix("/__init__") {
                insert_ranked(&mut by_key, dir, f.id, EXT_PRECEDENCE.len() + 1);
            }
        }
        FileIndex { by_key }
    }

    #[inline]
    fn get(&self, key: &str) -> Option<FileId> {
        self.by_key.get(key).map(|&(id, _)| id)
    }
}

#[inline]
fn insert_ranked<'a>(by_key: &mut FastMap<&'a str, (FileId, usize)>, key: &'a str, id: FileId, r: usize) {
    match by_key.get_mut(key) {
        Some(slot) if slot.1 <= r => {}
        Some(slot) => *slot = (id, r),
        None => {
            by_key.insert(key, (id, r));
        }
    }
}

#[inline]
fn strip_extension_slice(rel: &str) -> &str {
    match rel.rsplit_once('.') {
        Some((head, ext)) if EXT_PRECEDENCE.contains(&ext) => head,
        _ => rel,
    }
}

#[derive(Default)]
struct FileRes {
    file: FileId,
    edges: Vec<(FileId, FileId)>,
    symbol_edges: Vec<ResolvedSymbolEdge>,
    type_only_edges: Vec<(FileId, FileId)>,
    externals: Vec<String>,
    unresolved: Vec<(FileId, String)>,
    attempts: usize,
    hits: usize,
    asset_refs: usize,
    excluded_refs: usize,
}

fn resolve_file<'a>(
    p: &'a FileParse,
    inv: &Inventory,
    mappings: &PathMappings,
    py_roots: &[String],
    py_local: &FastSet<&str>,
    index: &FileIndex<'_>,
    buf: &mut String,
) -> FileRes {
    let from = p.file;
    let from_dir = inv.get(from).dir();
    let is_py = inv.get(from).language.is_python();
    let mut fr = FileRes { file: from, ..Default::default() };
    let track_specs = !p.bindings.is_empty();
    let has_type_only = !p.type_only_specs.is_empty();
    let mut spec_targets: FastMap<&'a str, FileId> = FastMap::default();
    let mut type_targets: FastSet<FileId> = FastSet::default();
    let mut value_targets: FastSet<FileId> = FastSet::default();

    let mut push_edge_local = |to: FileId, spec: Option<&'a str>| {
        if to != from {
            if let Some(s) = spec {
                if track_specs {
                    spec_targets.entry(s).or_insert(to);
                }
                if has_type_only {
                    if p.type_only_specs.binary_search_by(|k| k.as_str().cmp(s)).is_ok() {
                        type_targets.insert(to);
                    } else {
                        value_targets.insert(to);
                    }
                }
            } else if has_type_only {
                value_targets.insert(to);
            }
            if !fr.edges.contains(&(from, to)) {
                fr.edges.push((from, to));
            }
        }
    };

    for r in &p.refs {
        let spec = r.specifier.as_str();
        if is_py {
            if let Some(dotted) = spec.strip_prefix(DJANGO_INCLUDE_MARKER) {
                fr.attempts += 1;
                match resolve_dotted(dotted, py_roots, index, buf) {
                    Some(to) => { fr.hits += 1; push_edge_local(to, None); }
                    None => fr.unresolved.push((from, spec.to_string())),
                }
            } else if spec.is_empty() {
                fr.attempts += 1;
                fr.unresolved.push((from, String::new()));
            } else if spec == "__future__" {
                continue;
            } else if spec.starts_with('.') {
                fr.attempts += 1;
                match resolve_py_relative(spec, from_dir, index, buf) {
                    Some(to) => { fr.hits += 1; push_edge_local(to, Some(spec)); }
                    None => fr.unresolved.push((from, spec.to_string())),
                }
            } else if let Some(to) = resolve_dotted(spec, py_roots, index, buf)
                .or_else(|| resolve_py_sibling(spec, from_dir, index, buf))
                .or_else(|| resolve_py_ancestor(spec, from_dir, index, buf))
            {
                fr.attempts += 1;
                fr.hits += 1;
                push_edge_local(to, Some(spec));
            } else if py_local.contains(spec.split('.').next().unwrap_or(spec)) {
                fr.attempts += 1;
                fr.unresolved.push((from, spec.to_string()));
            } else {
                fr.externals.push(spec.split('.').next().unwrap_or(spec).to_string());
            }
            continue;
        }
        if !spec.starts_with('.')
            && let Some(to) = resolve_bare(spec, from_dir, mappings, index, buf)
        {
            fr.attempts += 1;
            fr.hits += 1;
            push_edge_local(to, Some(spec));
            continue;
        }
        if spec.starts_with('.') && is_asset(spec) {
            fr.asset_refs += 1;
            continue;
        }
        if !spec.starts_with('.') && mappings.local_packages.contains(&package_name(spec)) {
            fr.attempts += 1;
            fr.unresolved.push((from, spec.to_string()));
            continue;
        }
        if is_external_specifier(spec) || is_unaliased_scoped(spec, mappings) {
            fr.externals.push(package_name(spec));
            continue;
        }
        match resolve_one(spec, from_dir, mappings, index, buf) {
            Some(to) => {
                fr.attempts += 1;
                fr.hits += 1;
                push_edge_local(to, Some(spec));
            }
            None if spec.starts_with('.') && on_disk(&inv.root, &profile::rebase(from_dir, spec)) => {
                fr.excluded_refs += 1;
            }
            None => {
                fr.attempts += 1;
                fr.unresolved.push((from, spec.to_string()));
            }
        }
    }
    let mut py_member_targets: FastMap<&str, FileId> = FastMap::default();
    for m in &p.py_members {
        let spec = m.specifier.as_str();
        let to = if spec.starts_with('.') {
            resolve_py_relative(spec, from_dir, index, buf)
        } else {
            resolve_dotted(spec, py_roots, index, buf)
        };
        if let Some(to) = to {
            if track_specs && to != from {
                py_member_targets.entry(spec).or_insert(to);
            }
            push_edge_local(to, None);
        }
    }
    if track_specs {
        for b in &p.bindings {
            if is_py {
                if b.imported != "*" {
                    let sep = if b.specifier.ends_with('.') { "" } else { "." };
                    let member_spec = format!("{}{sep}{}", b.specifier, b.imported);
                    if let Some(&sub_id) = py_member_targets.get(member_spec.as_str()) {
                        fr.symbol_edges.push((from, sub_id, "*".into(), b.exported.clone()));
                    }
                }
                if let Some(&to) = spec_targets.get(b.specifier.as_str()) {
                    fr.symbol_edges.push((from, to, b.imported.clone(), b.exported.clone()));
                }
            } else if let Some(&to) = spec_targets.get(b.specifier.as_str()) {
                fr.symbol_edges.push((from, to, b.imported.clone(), b.exported.clone()));
            }
        }
    }
    if has_type_only {
        for to in type_targets {
            if !value_targets.contains(&to) {
                fr.type_only_edges.push((from, to));
            }
        }
        fr.type_only_edges.sort_unstable();
    }
    if fr.edges.len() > 1 {
        fr.edges.sort_unstable();
    }
    fr
}

pub fn resolve_all(inv: &Inventory, parsed: &[FileParse], mappings: &PathMappings, package_dirs: &[String]) -> Resolution {
    let index = FileIndex::build(inv);
    let top_py = top_python_packages(inv);
    let py_roots = python_roots_from(inv, package_dirs, &top_py);
    let py_local: FastSet<&str> = top_py
        .iter()
        .map(|d| d.rsplit('/').next().unwrap_or(d))
        .collect();

    let per_file: Vec<FileRes> = if parsed.len() >= 256 {
        parsed
            .par_iter()
            .map_init(|| String::with_capacity(128), |buf, p| {
                resolve_file(p, inv, mappings, &py_roots, &py_local, &index, buf)
            })
            .collect()
    } else {
        let mut buf = String::with_capacity(128);
        parsed
            .iter()
            .map(|p| resolve_file(p, inv, mappings, &py_roots, &py_local, &index, &mut buf))
            .collect()
    };

    let edge_cap: usize = per_file.iter().map(|f| f.edges.len()).sum();
    let sym_cap: usize = per_file.iter().map(|f| f.symbol_edges.len()).sum();
    let mut out = Resolution {
        edges: Vec::with_capacity(edge_cap),
        symbol_edges: Vec::with_capacity(sym_cap),
        file_externals: vec![Vec::new(); inv.len()],
        ..Default::default()
    };
    let mut ext_counts: FastMap<String, usize> = FastMap::default();
    let (mut attempts, mut hits) = (0usize, 0usize);
    let mut prev_file: Option<FileId> = None;
    let mut edges_sorted = true;
    for fr in per_file {
        if let Some(pf) = prev_file
            && fr.file <= pf
        {
            edges_sorted = false;
        }
        prev_file = Some(fr.file);
        out.edges.extend(fr.edges);
        out.symbol_edges.extend(fr.symbol_edges);
        out.type_only_edges.extend(fr.type_only_edges);
        if !fr.externals.is_empty() {
            let mut fe = out.file_externals.get_mut(fr.file);
            for pkg in fr.externals {
                if let Some(c) = ext_counts.get_mut(pkg.as_str()) {
                    *c += 1;
                } else {
                    ext_counts.insert(pkg.clone(), 1);
                }
                if let Some(list) = fe.as_deref_mut()
                    && !list.contains(&pkg)
                {
                    list.push(pkg);
                }
            }
        }
        out.unresolved.extend(fr.unresolved);
        attempts += fr.attempts;
        hits += fr.hits;
        out.asset_refs += fr.asset_refs;
        out.excluded_refs += fr.excluded_refs;
    }
    out.externals = ext_counts.into_iter().collect();
    out.resolution_rate = if attempts == 0 { 1.0 } else { hits as f64 / attempts as f64 };
    if !edges_sorted {
        if out.edges.len() > 2048 {
            out.edges.par_sort_unstable();
        } else {
            out.edges.sort_unstable();
        }
        out.edges.dedup();
    }
    out
}

/// Build the serializable symbol-edge sidecar from resolved symbol bindings.
pub fn build_symbol_index(inv: &Inventory, parsed: &[FileParse], res: &Resolution) -> crate::cache::SymbolIndex {
    let mut default_exports = BTreeMap::new();
    for p in parsed {
        if let Some(name) = &p.default_export
            && let Some(f) = inv.files.get(p.file)
        {
            default_exports.insert(f.rel.clone(), name.clone());
        }
    }
    let mut incoming: BTreeMap<String, Vec<crate::cache::SymbolEdge>> = BTreeMap::new();
    for (from, to, imported, exported) in &res.symbol_edges {
        if let (Some(src), Some(dst)) = (inv.files.get(*from), inv.files.get(*to)) {
            incoming.entry(dst.rel.clone()).or_default().push(crate::cache::SymbolEdge {
                from: src.rel.clone(),
                imported: imported.clone(),
                exported: exported.clone(),
            });
        }
    }
    for edges in incoming.values_mut() {
        edges.sort();
        edges.dedup();
    }
    let mut type_only_edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for &(from, to) in &res.type_only_edges {
        if let (Some(src), Some(dst)) = (inv.files.get(from), inv.files.get(to)) {
            type_only_edges.entry(src.rel.clone()).or_default().push(dst.rel.clone());
        }
    }
    for row in type_only_edges.values_mut() {
        row.sort();
        row.dedup();
    }
    crate::cache::SymbolIndex {
        version: crate::cache::FORMAT,
        default_exports,
        incoming,
        type_only_edges,
    }
}

fn strip_spec_query(spec: &str) -> &str {
    spec.split('?').next().unwrap_or(spec)
}

fn resolve_one(spec: &str, from_dir: &str, mappings: &PathMappings, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    let clean = strip_spec_query(spec);
    if clean.is_empty() {
        return None;
    }
    if clean.starts_with('.') {
        // Fast path for `./foo` (no `..`, no `//`, no `\`) avoids `profile::rebase` Vec+String allocations.
        if let Some(rest) = clean.strip_prefix("./")
            && !rest.contains("..")
            && !rest.contains('\\')
            && !rest.ends_with('/')
        {
            buf.clear();
            if !from_dir.is_empty() {
                buf.push_str(from_dir);
                buf.push('/');
            }
            buf.push_str(rest);
            return lookup_buf(index, buf);
        }
        buf.clear();
        buf.push_str(&profile::rebase(from_dir, clean));
        return lookup_buf(index, buf);
    }
    resolve_bare(clean, from_dir, mappings, index, buf)
}

fn resolve_bare(spec: &str, from_dir: &str, mappings: &PathMappings, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    let spec = strip_spec_query(spec);
    if spec.is_empty() {
        return None;
    }
    if spec.starts_with('#') {
        return resolve_hash_import(spec, from_dir, mappings, index, buf);
    }
    let chosen = mappings
        .scopes
        .iter()
        .filter(|s| !s.dir.is_empty() && scope_covers(&s.dir, from_dir))
        .max_by_key(|s| s.dir.len());
    if let Some(scope) = chosen
        && let Some(id) = paths_hit(&scope.paths, spec, index, &[], buf)
    {
        return Some(id);
    }
    let shadowed: Vec<&str> = chosen.map(|s| s.paths.iter().map(|(p, _)| p.as_str()).collect()).unwrap_or_default();
    if let Some(id) = paths_hit(&mappings.paths, spec, index, &shadowed, buf) {
        return Some(id);
    }
    let local_base = chosen.and_then(|s| s.base_url.as_deref());
    for base in local_base
        .into_iter()
        .chain(mappings.base_url.as_deref().filter(|b| Some(*b) != local_base))
        .chain(mappings.extra_base_urls.iter().map(String::as_str).filter(|b| Some(*b) != local_base))
    {
        buf.clear();
        if base != "." && !base.is_empty() {
            buf.push_str(base);
            buf.push('/');
        }
        buf.push_str(spec);
        if let Some(id) = lookup_buf(index, buf) {
            return Some(id);
        }
    }
    resolve_workspace(spec, &mappings.workspace_packages, index, buf)
}

fn scope_covers(dir: &str, from_dir: &str) -> bool {
    dir.is_empty() || from_dir == dir || from_dir.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

fn paths_hit(paths: &[(String, Vec<String>)], spec: &str, index: &FileIndex<'_>, skip: &[&str], buf: &mut String) -> Option<FileId> {
    if paths.is_empty() {
        return None;
    }
    // Fast path for the common 1-pattern case (e.g. `@/*` -> `src/*`) with zero Vec allocation.
    if paths.len() == 1 {
        let (pat, targets) = &paths[0];
        if skip.contains(&pat.as_str()) {
            return None;
        }
        let tail = match_alias_slice(pat, spec)?;
        for t in targets {
            fill_star(buf, t, tail);
            if let Some(id) = lookup_buf(index, buf) {
                return Some(id);
            }
        }
        return None;
    }
    struct AliasMatch<'a> {
        spec_key: (u8, usize, usize),
        idx: usize,
        tail: &'a str,
        targets: &'a [String],
    }
    let mut matches: Vec<AliasMatch<'_>> = paths
        .iter()
        .enumerate()
        .filter(|(_, (pat, _))| !skip.contains(&pat.as_str()))
        .filter_map(|(idx, (pat, targets))| {
            let tail = match_alias_slice(pat, spec)?;
            let spec_key = match pat.split_once('*') {
                None => (1, pat.len(), 0),
                Some((pre, suf)) => (0, pre.len(), suf.len()),
            };
            Some(AliasMatch { spec_key, idx, tail, targets: targets.as_slice() })
        })
        .collect();
    matches.sort_by(|a, b| b.spec_key.cmp(&a.spec_key).then_with(|| a.idx.cmp(&b.idx)));
    for m in matches {
        for t in m.targets {
            fill_star(buf, t, m.tail);
            if let Some(id) = lookup_buf(index, buf) {
                return Some(id);
            }
        }
    }
    None
}

#[inline]
fn fill_star(buf: &mut String, target: &str, star: &str) {
    buf.clear();
    let mut rest = target;
    while let Some((pre, after)) = rest.split_once('*') {
        buf.push_str(pre);
        buf.push_str(star);
        rest = after;
    }
    buf.push_str(rest);
}

enum MapLookup {
    Hit(FileId),
    MappedMiss,
    NoKey,
}

fn resolve_workspace(spec: &str, pkgs: &[WorkspacePackage], index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    let pkg = pkgs
        .iter()
        .filter(|p| spec.strip_prefix(p.name.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')))
        .max_by_key(|p| p.name.len())?;
    let rest = spec[pkg.name.len()..].trim_start_matches('/');
    if rest.is_empty() {
        for e in &pkg.entries {
            if let Some(id) = lookup(e, index, buf) {
                return Some(id);
            }
        }
        if let Some(id) = lookup(&pkg.dir, index, buf) {
            return Some(id);
        }
        buf.clear();
        buf.push_str(&pkg.dir);
        buf.push_str("/src/index");
        lookup_buf(index, buf)
    } else {
        match lookup_pattern_map(&pkg.subpaths, rest, index, buf) {
            MapLookup::Hit(id) => Some(id),
            MapLookup::MappedMiss => None,
            MapLookup::NoKey => {
                buf.clear();
                buf.push_str(&pkg.dir);
                buf.push('/');
                buf.push_str(rest);
                if let Some(id) = lookup_buf(index, buf) {
                    return Some(id);
                }
                buf.clear();
                buf.push_str(&pkg.dir);
                buf.push_str("/src/");
                buf.push_str(rest);
                lookup_buf(index, buf)
            }
        }
    }
}

fn resolve_hash_import(spec: &str, from_dir: &str, mappings: &PathMappings, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    if let Some(pkg) = mappings
        .workspace_packages
        .iter()
        .filter(|p| !p.dir.is_empty() && scope_covers(&p.dir, from_dir))
        .max_by_key(|p| p.dir.len())
    {
        match lookup_pattern_map(&pkg.imports, spec, index, buf) {
            MapLookup::Hit(id) => return Some(id),
            MapLookup::MappedMiss => return None,
            MapLookup::NoKey => {}
        }
    }
    match lookup_pattern_map(&mappings.root_imports, spec, index, buf) {
        MapLookup::Hit(id) => Some(id),
        _ => None,
    }
}

fn lookup_pattern_map(entries: &[(String, Vec<String>)], spec: &str, index: &FileIndex<'_>, buf: &mut String) -> MapLookup {
    let mut patterns = Vec::new();
    for (key, targets) in entries {
        let stripped = key.strip_prefix("./").unwrap_or(key);
        if stripped == "." {
            continue;
        }
        let Some(star) = match_alias_slice(stripped, spec) else { continue };
        if key.contains('*') {
            patterns.push((star, targets));
        } else {
            return finish_targets(targets, star, index, buf);
        }
    }
    let mut miss = false;
    for (star, targets) in patterns {
        match finish_targets(targets, star, index, buf) {
            MapLookup::Hit(id) => return MapLookup::Hit(id),
            MapLookup::MappedMiss => miss = true,
            MapLookup::NoKey => {}
        }
    }
    if miss { MapLookup::MappedMiss } else { MapLookup::NoKey }
}

fn finish_targets(targets: &[String], star: &str, index: &FileIndex<'_>, buf: &mut String) -> MapLookup {
    for target in targets {
        fill_star(buf, target, star);
        if let Some(id) = lookup_buf(index, buf) {
            return MapLookup::Hit(id);
        }
    }
    MapLookup::MappedMiss
}

fn is_asset(spec: &str) -> bool {
    let file = spec.rsplit('/').next().unwrap_or(spec);
    let file = file.split(['?', '#']).next().unwrap_or(file);
    file.rsplit_once('.').is_some_and(|(_, ext)| ASSET_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn is_unaliased_scoped(spec: &str, mappings: &PathMappings) -> bool {
    let Some((scope, rest)) = spec.strip_prefix('@').and_then(|r| r.split_once('/')) else {
        return false;
    };
    let name = rest.split('/').next().unwrap_or(rest);
    looks_like_package(scope)
        && looks_like_package(name)
        && !mappings.paths.iter().any(|(p, _)| match_alias_slice(p, spec).is_some())
}

fn python_roots(inv: &Inventory, package_dirs: &[String]) -> Vec<String> {
    let top_py = top_python_packages(inv);
    python_roots_from(inv, package_dirs, &top_py)
}

fn python_roots_from(inv: &Inventory, package_dirs: &[String], top_py: &[&str]) -> Vec<String> {
    let mut roots = vec![String::new()];
    if inv.files.iter().any(|f| f.rel.starts_with("src/") && f.rel.ends_with("/__init__.py")) {
        roots.push("src".into());
    }
    for pkg in package_dirs {
        let prefix = format!("{pkg}/");
        if inv.files.iter().any(|f| f.rel.starts_with(&prefix) && f.rel.ends_with(".py")) && !roots.contains(pkg) {
            roots.push(pkg.clone());
        }
    }
    for &top in top_py {
        let parent = top.rsplit_once('/').map_or("", |(p, _)| p);
        if !roots.iter().any(|r| r == parent) {
            roots.push(parent.to_string());
        }
    }
    roots
}

fn resolve_py_sibling(spec: &str, from_dir: &str, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    if spec.starts_with('.') || from_dir.is_empty() {
        return None;
    }
    buf.clear();
    buf.push_str(from_dir);
    buf.push_str("/__init__.py");
    if index.get(buf).is_some() {
        return None;
    }
    buf.clear();
    buf.push_str(from_dir);
    buf.push('/');
    push_dotted(buf, spec);
    lookup_buf(index, buf)
}

fn resolve_py_ancestor(spec: &str, from_dir: &str, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    if spec.starts_with('.') || !spec.contains('.') || from_dir.is_empty() {
        return None;
    }
    let mut dir = from_dir;
    while let Some((parent, _)) = dir.rsplit_once('/') {
        dir = parent;
        buf.clear();
        if !dir.is_empty() {
            buf.push_str(dir);
            buf.push('/');
        }
        push_dotted(buf, spec);
        if let Some(id) = lookup_buf(index, buf) {
            return Some(id);
        }
    }
    None
}

fn top_python_packages(inv: &Inventory) -> Vec<&str> {
    let inits: FastSet<&str> = inv.files.iter().filter_map(|f| f.rel.strip_suffix("/__init__.py")).collect();
    let mut tops: Vec<&str> = inits
        .iter()
        .copied()
        .filter(|d| d.rsplit_once('/').is_none_or(|(parent, _)| !inits.contains(parent)))
        .collect();
    tops.sort_unstable();
    tops
}

fn on_disk(root: &std::path::Path, path: &str) -> bool {
    std::iter::once(path)
        .chain([".js", ".jsx", ".mjs", ".cjs"].iter().filter_map(|e| path.strip_suffix(e)))
        .any(|base| {
            root.join(base).is_file()
                || EXT_PRECEDENCE.iter().any(|e| root.join(format!("{base}.{e}")).is_file() || root.join(format!("{base}/index.{e}")).is_file())
        })
}

#[inline]
fn push_dotted(buf: &mut String, dotted: &str) {
    for (i, part) in dotted.split('.').enumerate() {
        if i > 0 {
            buf.push('/');
        }
        buf.push_str(part);
    }
}

fn resolve_dotted(dotted: &str, roots: &[String], index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    if dotted.is_empty() || dotted.starts_with('.') {
        return None;
    }
    for root in roots {
        buf.clear();
        if !root.is_empty() {
            buf.push_str(root);
            buf.push('/');
        }
        push_dotted(buf, dotted);
        if let Some(id) = lookup_buf(index, buf) {
            return Some(id);
        }
    }
    None
}

fn resolve_py_relative(spec: &str, from_dir: &str, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    let dots = spec.len() - spec.trim_start_matches('.').len();
    if dots == 0 {
        return None;
    }
    let rest = &spec[dots..];
    buf.clear();
    if dots == 1 {
        buf.push_str(from_dir);
    } else {
        let mut dir = from_dir;
        for _ in 1..dots {
            if dir.is_empty() {
                return None;
            }
            dir = dir.rsplit_once('/').map_or("", |(p, _)| p);
        }
        buf.push_str(dir);
    }
    if !rest.is_empty() {
        if !buf.is_empty() {
            buf.push('/');
        }
        push_dotted(buf, rest);
    }
    (!buf.is_empty()).then(|| lookup_buf(index, buf)).flatten()
}

#[inline]
fn lookup(path: &str, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    if let Some(id) = index.get(path) {
        return Some(id);
    }
    for ext in [".js", ".jsx", ".mjs", ".cjs"] {
        if let Some(stripped) = path.strip_suffix(ext)
            && let Some(id) = index.get(stripped)
        {
            return Some(id);
        }
    }
    buf.clear();
    buf.push_str(path);
    buf.push_str("/index");
    index.get(buf)
}

#[inline]
fn lookup_buf(index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    if let Some(id) = index.get(buf) {
        return Some(id);
    }
    for ext in [".js", ".jsx", ".mjs", ".cjs"] {
        if let Some(stripped) = buf.strip_suffix(ext)
            && let Some(id) = index.get(stripped)
        {
            return Some(id);
        }
    }
    let orig_len = buf.len();
    buf.push_str("/index");
    let hit = index.get(buf);
    buf.truncate(orig_len);
    hit
}

pub fn stitch_route_includes(inv: &Inventory, parsed: &mut [FileParse], package_dirs: &[String]) {
    stitch_route_includes_with_edges(inv, parsed, package_dirs, &[]);
}

pub fn stitch_route_includes_with_edges(
    inv: &Inventory,
    parsed: &mut [FileParse],
    package_dirs: &[String],
    import_edges: &[(FileId, FileId)],
) {
    // 0. Next.js file-system routes (`app/api/**/route.{ts,js}` and `pages/api/**`).
    add_nextjs_file_routes(inv, parsed);

    if !parsed.iter().any(|p| !p.includes.is_empty() || !p.router_mounts.is_empty()) {
        return;
    }
    let index = FileIndex::build(inv);
    let roots = python_roots(inv, package_dirs);
    let by_file: HashMap<FileId, usize> = parsed.iter().enumerate().map(|(i, p)| (p.file, i)).collect();
    let mut buf = String::with_capacity(128);

    // 1. Multi-hop Django `include('pkg.urls')` stitching (cycle-safe DFS up to 8 hops).
    if parsed.iter().any(|p| !p.includes.is_empty()) {
        let base_routes: Vec<Vec<Route>> = parsed.iter().map(|p| p.routes.clone()).collect();
        let ctx = IncludeCtx { inv, base_routes: &base_routes, parsed, roots: &roots, index: &index, by_file: &by_file };
        let mut stitched: Vec<Vec<Route>> = vec![Vec::new(); parsed.len()];
        for (i, out_routes) in stitched.iter_mut().enumerate() {
            if !inv.get(parsed[i].file).language.is_python() || parsed[i].includes.is_empty() {
                continue;
            }
            let mut state = IncludeState {
                visited: vec![i],
                existing: parsed[i].routes.iter().map(|r| (r.segments.clone(), r.view.clone())).collect(),
                out: out_routes,
                buf: &mut buf,
            };
            collect_included_routes(i, 0, &[], &ctx, &mut state);
        }
        for (i, routes) in stitched.into_iter().enumerate() {
            parsed[i].routes.extend(routes);
        }
    }

    // 2. Multi-hop FastAPI `include_router` / Flask `register_blueprint` prefix mounts (Python),
    // including resolving config constant prefixes like `prefix=settings.API_V1_STR`.
    let py_consts = collect_unique_py_path_consts(parsed);
    let mut py_mount_adj: Vec<Vec<(Vec<String>, usize)>> = vec![Vec::new(); parsed.len()];
    let mut has_py_mounts = false;
    for i in 0..parsed.len() {
        if !inv.get(parsed[i].file).language.is_python() || parsed[i].router_mounts.is_empty() {
            continue;
        }
        let from_dir = inv.get(parsed[i].file).dir();
        for mount in &parsed[i].router_mounts {
            let prefix = if !mount.segments.is_empty() {
                mount.segments.clone()
            } else if let Some(cname) = &mount.prefix_const {
                let Some(resolved) = py_consts.get(cname.as_str()) else {
                    continue;
                };
                resolved.clone()
            } else {
                Vec::new()
            };
            let Some(j) = resolve_mounted_router(&parsed[i], &mount.target, from_dir, &roots, &index, &mut buf)
                .and_then(|tf| by_file.get(&tf).copied())
                .filter(|&j| inv.get(parsed[j].file).language.is_python())
            else {
                continue;
            };
            py_mount_adj[i].push((prefix, j));
            has_py_mounts = true;
        }
    }
    let mut additions: Vec<(usize, Route)> = Vec::new();
    let mut mounted_children: HashSet<usize> = HashSet::new();
    if has_py_mounts {
        let base_routes: Vec<Vec<Route>> = parsed.iter().map(|p| p.routes.clone()).collect();
        let ctx = PyMountCtx { adj: &py_mount_adj, base_routes: &base_routes };
        let mut state = PyMountState {
            visited: Vec::new(),
            out: &mut additions,
            mounted_children: &mut mounted_children,
        };
        for (i, edges) in py_mount_adj.iter().enumerate() {
            if edges.is_empty() {
                continue;
            }
            state.visited.clear();
            state.visited.push(i);
            collect_py_mounted_routes(i, 0, &[], &ctx, &mut state);
        }
    }

    // 3. Express `app.use('/prefix', router)` / Hono `app.route('/prefix', router)` mounts (JS/TS).
    if !import_edges.is_empty() && parsed.iter().any(|p| !inv.get(p.file).language.is_python() && !p.router_mounts.is_empty()) {
        let mut out_imports: HashMap<FileId, Vec<FileId>> = HashMap::new();
        for &(from, to) in import_edges {
            if from != to {
                out_imports.entry(from).or_default().push(to);
            }
        }
        for _ in 0..4 {
            let mut ts_added = false;
            let mut round_adds: Vec<(usize, Route)> = Vec::new();
            for p in parsed.iter() {
                if inv.get(p.file).language.is_python() || p.router_mounts.is_empty() {
                    continue;
                }
                let Some(targets) = out_imports.get(&p.file) else { continue };
                for mount in &p.router_mounts {
                    let Some(j) = resolve_ts_mounted_router(inv, parsed, targets, &by_file, &mount.target) else {
                        continue;
                    };
                    for route in &parsed[j].routes {
                        if route.segments.starts_with(&mount.segments) {
                            continue;
                        }
                        let mut segments = mount.segments.clone();
                        segments.extend(route.segments.iter().cloned());
                        let mut shape = mount.segments.clone();
                        shape.extend(if route.shape.is_empty() { &route.segments } else { &route.shape }.iter().cloned());
                        let view = if route.view.contains(" /") {
                            let verb = route.view.split(' ').next().unwrap_or("GET");
                            format!("{verb} /{}", segments.join("/"))
                        } else {
                            route.view.clone()
                        };
                        round_adds.push((j, Route { segments, view, method: route.method.clone(), shape }));
                    }
                }
            }
            for (j, route) in round_adds {
                if !parsed[j].routes.contains(&route) {
                    parsed[j].routes.push(route);
                    ts_added = true;
                }
            }
            if !ts_added {
                break;
            }
        }
    }

    for (j, route) in additions {
        if !parsed[j].routes.contains(&route) {
            parsed[j].routes.push(route);
        }
    }
    // Drop redundant shorter unmounted routes on Python files that received a fuller mounted prefix.
    for j in mounted_children {
        let fuller: Vec<Route> = parsed[j].routes.clone();
        parsed[j].routes.retain(|r| {
            !r.segments.is_empty()
                && !fuller.iter().any(|other| {
                    other.view == r.view
                        && other.method == r.method
                        && other.segments.len() > r.segments.len()
                        && other.segments.ends_with(&r.segments)
                })
        });
    }
}

fn collect_unique_py_path_consts(parsed: &[FileParse]) -> HashMap<&str, Vec<String>> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut vals: HashMap<&str, Vec<String>> = HashMap::new();
    for p in parsed {
        for (k, v) in &p.py_path_consts {
            *counts.entry(k.as_str()).or_default() += 1;
            vals.entry(k.as_str()).or_insert_with(|| v.clone());
        }
    }
    vals.into_iter().filter(|(k, _)| counts.get(k).copied() == Some(1)).collect()
}

struct PyMountCtx<'a> {
    adj: &'a [Vec<(Vec<String>, usize)>],
    base_routes: &'a [Vec<Route>],
}

struct PyMountState<'a> {
    visited: Vec<usize>,
    out: &'a mut Vec<(usize, Route)>,
    mounted_children: &'a mut HashSet<usize>,
}

fn collect_py_mounted_routes(
    cur: usize,
    depth: usize,
    prefix: &[String],
    ctx: &PyMountCtx<'_>,
    state: &mut PyMountState<'_>,
) {
    if depth >= 6 {
        return;
    }
    for (seg, child) in &ctx.adj[cur] {
        if state.visited.contains(child) {
            continue;
        }
        let mut next_prefix = prefix.to_vec();
        next_prefix.extend(seg.iter().cloned());
        if !next_prefix.is_empty() && !ctx.base_routes[*child].is_empty() {
            state.mounted_children.insert(*child);
            for route in &ctx.base_routes[*child] {
                if route.segments.starts_with(&next_prefix) {
                    continue;
                }
                let mut segments = next_prefix.clone();
                segments.extend(route.segments.iter().cloned());
                let mut shape = next_prefix.clone();
                shape.extend(if route.shape.is_empty() { &route.segments } else { &route.shape }.iter().cloned());
                state.out.push((*child, Route { segments, view: route.view.clone(), method: route.method.clone(), shape }));
            }
        }
        state.visited.push(*child);
        collect_py_mounted_routes(*child, depth + 1, &next_prefix, ctx, state);
        state.visited.pop();
    }
}

fn resolve_ts_mounted_router(
    inv: &Inventory,
    parsed: &[FileParse],
    imported: &[FileId],
    by_file: &HashMap<FileId, usize>,
    target: &str,
) -> Option<usize> {
    let low = target.to_ascii_lowercase();
    let trimmed = low
        .strip_suffix("router")
        .or_else(|| low.strip_suffix("routes"))
        .unwrap_or(&low);
    let mut candidates = Vec::new();
    for &to in imported {
        let Some(&j) = by_file.get(&to) else { continue };
        if inv.get(to).language.is_python() || parsed[j].routes.is_empty() {
            continue;
        }
        let stem = inv.get(to).stem().to_ascii_lowercase();
        let sym_match = parsed[j].symbols.iter().any(|s| s.name == target);
        if sym_match || stem == low || (!trimmed.is_empty() && stem == trimmed) {
            return Some(j);
        }
        candidates.push(j);
    }
    (candidates.len() == 1).then(|| candidates[0])
}

fn add_nextjs_file_routes(inv: &Inventory, parsed: &mut [FileParse]) {
    const NEXT_VERBS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    for p in parsed.iter_mut() {
        let f = inv.get(p.file);
        if f.language.is_python() || f.class != crate::types::FileClass::Source {
            continue;
        }
        let Some((segs, shape)) = nextjs_api_route_segments(&f.rel, p, NEXT_VERBS) else {
            continue;
        };
        let exported_verbs: Vec<String> = p
            .symbols
            .iter()
            .filter(|s| s.exported && NEXT_VERBS.contains(&s.name.as_str()))
            .map(|s| s.name.clone())
            .collect();
        let method = if exported_verbs.len() == 1 {
            Some(exported_verbs[0].clone())
        } else {
            None
        };
        let route = Route {
            view: segs.join("/"),
            segments: segs,
            method,
            shape,
        };
        if !p.routes.contains(&route) {
            p.routes.push(route);
        }
    }
}

fn nextjs_api_route_segments(rel: &str, p: &FileParse, verbs: &[&str]) -> Option<(Vec<String>, Vec<String>)> {
    let norm = rel.replace('\\', "/");
    // App Router: `app/api/.../route.{ts,tsx,js,jsx}` or `.../app/api/.../route.{ts,tsx,js,jsx}`
    let app_tail = norm
        .strip_prefix("app/")
        .or_else(|| norm.split_once("/app/").map(|(_, t)| t));
    if let Some(tail) = app_tail
        && let Some((dir, file)) = tail.rsplit_once('/')
        && matches!(file, "route.ts" | "route.tsx" | "route.js" | "route.jsx")
        && p.symbols.iter().any(|s| s.exported && verbs.contains(&s.name.as_str()))
    {
        let mut segs = Vec::new();
        let mut shape = Vec::new();
        for s in dir.split('/').filter(|s| !s.is_empty() && !(s.starts_with('(') && s.ends_with(')'))) {
            if s.starts_with('[') && s.ends_with(']') {
                shape.push("*".to_string());
            } else {
                segs.push(s.to_string());
                shape.push(s.to_string());
            }
        }
        if !segs.is_empty() {
            return Some((segs, shape));
        }
    }
    // Pages API: `pages/api/**/*.{ts,tsx,js,jsx}` or `.../pages/api/...`
    let pages_tail = norm
        .strip_prefix("pages/api/")
        .or_else(|| norm.split_once("/pages/api/").map(|(_, t)| t));
    if let Some(tail) = pages_tail {
        let without_ext = tail.rsplit_once('.').map_or(tail, |(b, _)| b);
        let without_index = without_ext.strip_suffix("/index").unwrap_or(without_ext);
        let mut segs = vec!["api".to_string()];
        let mut shape = vec!["api".to_string()];
        for s in without_index.split('/').filter(|s| !s.is_empty() && *s != "index") {
            if s.starts_with('[') && s.ends_with(']') {
                shape.push("*".to_string());
            } else {
                segs.push(s.to_string());
                shape.push(s.to_string());
            }
        }
        if segs.len() >= 2 {
            return Some((segs, shape));
        }
    }
    None
}

struct IncludeCtx<'a> {
    inv: &'a Inventory,
    base_routes: &'a [Vec<Route>],
    parsed: &'a [FileParse],
    roots: &'a [String],
    index: &'a FileIndex<'a>,
    by_file: &'a HashMap<FileId, usize>,
}

struct IncludeState<'a> {
    visited: Vec<usize>,
    existing: HashSet<(Vec<String>, String)>,
    out: &'a mut Vec<Route>,
    buf: &'a mut String,
}

fn collect_included_routes(
    cur: usize,
    depth: usize,
    prefix: &[String],
    ctx: &IncludeCtx<'_>,
    state: &mut IncludeState<'_>,
) {
    if depth >= 8 {
        return;
    }
    for inc in &ctx.parsed[cur].includes {
        let Some(&j) = resolve_dotted(&inc.module, ctx.roots, ctx.index, state.buf).and_then(|to| ctx.by_file.get(&to)) else {
            continue;
        };
        if state.visited.contains(&j) || !ctx.inv.get(ctx.parsed[j].file).language.is_python() {
            continue;
        }
        let mut next_prefix = prefix.to_vec();
        next_prefix.extend(inc.segments.iter().cloned());
        for route in &ctx.base_routes[j] {
            let mut segments = next_prefix.clone();
            segments.extend(route.segments.iter().cloned());
            let mut shape = next_prefix.clone();
            shape.extend(if route.shape.is_empty() { &route.segments } else { &route.shape }.iter().cloned());
            if state.existing.insert((segments.clone(), route.view.clone())) {
                state.out.push(Route { segments, view: route.view.clone(), method: route.method.clone(), shape });
            }
        }
        state.visited.push(j);
        collect_included_routes(j, depth + 1, &next_prefix, ctx, state);
        state.visited.pop();
    }
}

fn resolve_mounted_router(from: &FileParse, target: &str, from_dir: &str, roots: &[String], index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    let mut resolve_spec = |spec: &str| {
        if spec.starts_with('.') {
            resolve_py_relative(spec, from_dir, index, buf)
        } else {
            resolve_dotted(spec, roots, index, buf)
                .or_else(|| resolve_py_sibling(spec, from_dir, index, buf))
                .or_else(|| resolve_py_ancestor(spec, from_dir, index, buf))
        }
    };
    let suffix = format!(".{target}");
    for m in &from.py_members {
        if let Some(module_spec) = m.specifier.strip_suffix(&suffix) {
            if let Some(id) = resolve_spec(&m.specifier) {
                return Some(id);
            }
            if !module_spec.is_empty()
                && let Some(id) = resolve_spec(module_spec)
            {
                return Some(id);
            }
        }
    }
    for r in &from.refs {
        if r.specifier.rsplit('.').next().unwrap_or(&r.specifier) == target
            && let Some(id) = resolve_spec(&r.specifier)
        {
            return Some(id);
        }
    }
    None
}

#[inline]
fn match_alias_slice<'a>(pattern: &str, spec: &'a str) -> Option<&'a str> {
    match pattern.split_once('*') {
        Some((pre, suf)) => {
            let rest = spec.strip_prefix(pre)?;
            if suf.is_empty() { Some(rest) } else { rest.strip_suffix(suf) }
        }
        None => (pattern == spec).then_some(""),
    }
}

#[cfg(test)]
fn match_alias(pattern: &str, spec: &str) -> Option<String> {
    match_alias_slice(pattern, spec).map(str::to_string)
}

fn is_external_specifier(spec: &str) -> bool {
    !spec.starts_with('.')
        && (["node:", "bun:", "npm:", "jsr:"].iter().any(|p| spec.starts_with(p))
            || NODE_BUILTINS.contains(&spec)
            || (!spec.starts_with('@') && !spec.starts_with('~') && looks_like_package(spec)))
}

fn looks_like_package(spec: &str) -> bool {
    let head = spec.split('/').next().unwrap_or(spec);
    !head.is_empty() && head.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '_'))
}

fn package_name(spec: &str) -> String {
    let spec = ["node:", "npm:", "jsr:"].iter().find_map(|p| spec.strip_prefix(p)).unwrap_or(spec);
    let mut parts = spec.split('/');
    let first = parts.next().unwrap_or("");
    if spec.starts_with('@')
        && let Some(second) = parts.next()
    {
        format!("{first}/{second}")
    } else {
        first.to_string()
    }
}

#[cfg(test)]
fn strip_extension(rel: &str) -> String {
    match rel.rsplit_once('.') {
        Some((head, ext)) if EXT_PRECEDENCE.contains(&ext) => head.to_string(),
        _ => rel.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory(paths: &[&str]) -> Inventory {
        use crate::types::{FileClass, FileRecord, Language};
        Inventory {
            root: ".".into(),
            files: paths
                .iter()
                .enumerate()
                .map(|(id, rel)| FileRecord {
                    id,
                    rel: (*rel).into(),
                    abs: (*rel).into(),
                    language: Language::from_path(std::path::Path::new(rel)).unwrap_or(Language::Ts),
                    bytes: 100,
                    loc: 10,
                    class: FileClass::Source,
                })
                .collect(),
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        }
    }

    fn parsed(file: usize, specs: &[&str]) -> FileParse {
        FileParse {
            file,
            refs: specs.iter().map(|s| crate::types::RawRef { specifier: (*s).into(), line: 1 }).collect(),
            ..Default::default()
        }
    }

    fn parsed_py(file: usize, src: &str) -> FileParse {
        let mut p = crate::parse::Parsers::new();
        crate::parse::parse_one(&mut p, file, crate::types::Language::Python, src)
    }

    #[test]
    fn helpers_classify_and_normalize_specifiers() {
        assert_eq!(match_alias("@/*", "@/auth/login").as_deref(), Some("auth/login"));
        assert_eq!(match_alias("exact", "exact").as_deref(), Some(""));
        assert_eq!(match_alias("@/*", "next/router"), None);
        assert_eq!(package_name("react"), "react");
        assert_eq!(package_name("@scope/pkg/sub"), "@scope/pkg");
        assert_eq!(package_name("node:fs/promises"), "fs");
        assert!(is_external_specifier("react") && is_external_specifier("node:fs") && is_external_specifier("fs"));
        assert!(!is_external_specifier("./local") && !is_external_specifier("@/auth") && !is_external_specifier("~lib/db"));
        assert_eq!(strip_extension("src/a.ts"), "src/a");
        assert_eq!(strip_extension("src/a.config"), "src/a.config");
    }

    #[test]
    fn baseurl_aliases_scoped_and_workspace_resolution() {
        let base = PathMappings { base_url: Some(".".into()), ..Default::default() };
        let inv = inventory(&["app/search/page.tsx", "components/grid/index.tsx"]);
        let res = resolve_all(&inv, &[parsed(0, &["components/grid", "react", "Components/Missing"])], &base, &[]);
        assert_eq!(res.edges, vec![(0, 1)]);
        assert_eq!(res.externals.get("react"), Some(&1));
        assert_eq!(res.unresolved, vec![(0, "Components/Missing".into())]);

        let ws_inv = inventory(&["packages/pkg/src/a.ts", "packages/pkg/src/util.ts", "packages/pkg/src/other.ts", "packages/ui/src/index.ts"]);
        let m = PathMappings {
            workspace_packages: vec![
                WorkspacePackage {
                    name: "pkg".into(),
                    dir: "packages/pkg".into(),
                    subpaths: vec![("./util".into(), vec!["packages/pkg/src/util.ts".into()]), ("./remote".into(), vec!["packages/pkg/lib/remote.js".into()]), ("./*".into(), vec!["packages/pkg/src/*.ts".into()])],
                    imports: vec![("#util".into(), vec!["packages/pkg/src/util.ts".into()])],
                    ..Default::default()
                },
                WorkspacePackage { name: "@acme/ui".into(), dir: "packages/ui".into(), ..Default::default() },
            ],
            local_packages: ["pkg".into(), "@acme/ui".into()].into(),
            ..Default::default()
        };
        let r2 = resolve_all(&ws_inv, &[parsed(0, &["pkg/util", "#util", "pkg/remote", "pkg/other", "@acme/ui", "@other/pkg", "#missing"])], &m, &[]);
        assert_eq!(r2.edges, vec![(0, 1), (0, 2), (0, 3)]);
        assert_eq!(r2.unresolved, vec![(0, "pkg/remote".into()), (0, "#missing".into())]);
        assert_eq!(r2.externals.get("@other/pkg"), Some(&1));
    }

    #[test]
    fn assets_excluded_and_nearest_tsconfig_scopes() {
        let dir = std::env::temp_dir().join(format!("codearch-res-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |rel: &str, c: &str| {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, c).unwrap();
        };
        write("package.json", r#"{"name":"mono","workspaces":["apps/*"]}"#);
        write("tsconfig.json", r#"{"compilerOptions":{"paths":{"@/*":["lib/*"]}}}"#);
        write("apps/web/tsconfig.json", r#"{"compilerOptions":{"paths":{"@/*":["./src/*"]}}}"#);
        write("apps/web/src/page.ts", "import { x } from \"@/util\";\nimport \"./a.css\";\nimport \"./gen\";\n");
        write("apps/web/src/util.ts", "export const x = 1;\n");
        write("apps/web/src/gen.ts", "// @generated\nexport const g = 1;\n");
        write("lib/util.ts", "export const x = 2;\n");
        write("src/root.ts", "import { x } from \"@/util\";\n");
        let inv = crate::inventory::collect(&dir).unwrap();
        let prof = crate::profile::detect(&inv);
        let mut ps = crate::parse::Parsers::new();
        let parsed_all: Vec<_> = inv.files.iter().map(|f| crate::parse::parse_one(&mut ps, f.id, f.language, &std::fs::read_to_string(&f.abs).unwrap())).collect();
        let res = resolve_all(&inv, &parsed_all, &prof.mappings, &prof.package_dirs);
        let _ = std::fs::remove_dir_all(&dir);
        let id = |rel: &str| inv.files.iter().find(|f| f.rel == rel).unwrap().id;
        assert!(res.edges.contains(&(id("apps/web/src/page.ts"), id("apps/web/src/util.ts"))));
        assert!(res.edges.contains(&(id("src/root.ts"), id("lib/util.ts"))));
        assert_eq!((res.asset_refs, res.excluded_refs), (1, 1));
    }

    #[test]
    fn python_resolution_siblings_submodules_and_django_includes() {
        let inv = inventory(&["app/__init__.py", "app/models.py", "app/sub/__init__.py", "app/urls.py", "app/views.py", "proj/urls.py", "standalone/a.py", "standalone/b.py"]);
        let src = "from __future__ import annotations\nimport os\nfrom . import views, sub as s\nfrom app import models, helper\nfrom .views import home\nfrom typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    from .models import User\n";
        let res = resolve_all(
            &inv,
            &[parsed_py(3, src), parsed(5, &["django-include:app.urls", "django-include:missing.urls"]), parsed(6, &["b", ".missing"])],
            &PathMappings::default(),
            &[],
        );
        assert!(res.edges.contains(&(3, 0)) && res.edges.contains(&(3, 1)) && res.edges.contains(&(3, 2)) && res.edges.contains(&(3, 4)));
        assert!(res.edges.contains(&(5, 3)) && res.edges.contains(&(6, 7)));
        assert!(!res.externals.contains_key("__future__") && res.externals.get("os") == Some(&1));
        assert_eq!(res.unresolved.len(), 2);

        let inv2 = inventory(&["proj/urls.py", "app/urls.py"]);
        let mut p2 = vec![
            parsed_py(0, "urlpatterns = [path('api/', include('app.urls'))]\n"),
            parsed_py(1, "class TagView:\n    pass\nurlpatterns = [path('tags/', TagView.as_view())]\n"),
        ];
        stitch_route_includes(&inv2, &mut p2, &[]);
        assert_eq!(p2[0].routes, vec![Route { segments: vec!["api".into(), "tags".into()], view: "TagView".into(), method: None, shape: vec!["api".into(), "tags".into()] }]);
    }
}
