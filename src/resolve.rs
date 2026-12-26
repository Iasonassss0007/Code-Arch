//! Stage 3 — Resolve: turns raw specifier strings into concrete `FileId` edges
//! and stitches cross-file Django/FastAPI/Flask route prefixes.

use crate::inventory::Inventory;
use crate::parse::{DJANGO_INCLUDE_MARKER, FileParse, Route};
use crate::profile::{self, PathMappings, WorkspacePackage};
use crate::types::FileId;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

struct ResolveCtx<'a> {
    inv: &'a Inventory,
    mappings: &'a PathMappings,
    py_roots: &'a [String],
    py_local: &'a FastSet<&'a str>,
    index: &'a FileIndex<'a>,
    local_dirs: &'a FastSet<&'a str>,
    go_dir_files: &'a FastMap<&'a str, Vec<FileId>>,
    go_dir_symbols: &'a FastMap<(&'a str, &'a str), Vec<FileId>>,
    rust_crate_roots: &'a [(String, String)],
}

fn resolve_file<'a>(p: &'a FileParse, ctx: &ResolveCtx<'a>, buf: &mut String) -> FileRes {
    let (inv, mappings, py_roots, py_local, index) =
        (ctx.inv, ctx.mappings, ctx.py_roots, ctx.py_local, ctx.index);
    let from = p.file;
    let lang = inv.get(from).language;
    if lang.is_go() {
        return resolve_go_file(p, ctx);
    }
    if lang.is_rust() {
        return resolve_rust_file(p, ctx, buf);
    }
    let from_dir = inv.get(from).dir();
    let is_py = lang.is_python();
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
        let mapped = tsconfig_targets(spec, from_dir, mappings, ctx.local_dirs);
        if !mapped.is_empty() {
            if is_asset(spec) {
                fr.asset_refs += 1;
            } else if mapped.iter().any(|target| on_disk(&inv.root, target)) {
                fr.excluded_refs += 1;
            } else {
                fr.attempts += 1;
                fr.unresolved.push((from, spec.to_string()));
            }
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

fn resolve_go_file<'a>(p: &'a FileParse, ctx: &ResolveCtx<'a>) -> FileRes {
    let from = p.file;
    let from_rec = ctx.inv.get(from);
    let from_dir = from_rec.dir();
    let mut fr = FileRes { file: from, ..Default::default() };

    let mut alias_by_spec: HashMap<&str, Vec<&str>> = HashMap::new();
    for (alias, spec) in &p.go_imports {
        alias_by_spec.entry(spec.as_str()).or_default().push(alias.as_str());
    }
    let mut sels_by_alias: HashMap<&str, Vec<&str>> = HashMap::new();
    for (alias, sym) in &p.go_selectors {
        sels_by_alias.entry(alias.as_str()).or_default().push(sym.as_str());
    }

    let mut push_edge = |to: FileId| {
        if to != from && !fr.edges.contains(&(from, to)) {
            fr.edges.push((from, to));
        }
    };

    for r in &p.refs {
        let spec = r.specifier.as_str();
        let matched_dir = ctx.mappings.go_modules.iter().find_map(|(mod_path, mod_dir)| {
            if spec == mod_path {
                Some(mod_dir.clone())
            } else {
                spec.strip_prefix(mod_path.as_str())
                    .and_then(|rest| rest.strip_prefix('/'))
                    .map(|sub| if mod_dir.is_empty() { sub.to_string() } else { format!("{mod_dir}/{sub}") })
            }
        });
        let Some(pkg_dir) = matched_dir else {
            fr.externals.push(spec.to_string());
            continue;
        };
        fr.attempts += 1;
        let Some(dir_files) = ctx.go_dir_files.get(pkg_dir.as_str()) else {
            let abs_dir = if pkg_dir.is_empty() { ctx.inv.root.clone() } else { ctx.inv.root.join(&pkg_dir) };
            if abs_dir.is_dir() {
                fr.excluded_refs += 1;
            } else {
                fr.unresolved.push((from, spec.to_string()));
            }
            continue;
        };
        fr.hits += 1;
        let mut matched_any_sym = false;
        if let Some(aliases) = alias_by_spec.get(spec) {
            for &alias in aliases {
                if let Some(syms) = sels_by_alias.get(alias) {
                    for &sym in syms {
                        if let Some(defs) = ctx.go_dir_symbols.get(&(pkg_dir.as_str(), sym)) {
                            for &to in defs {
                                if to != from {
                                    push_edge(to);
                                    fr.symbol_edges.push((from, to, sym.to_string(), None));
                                    matched_any_sym = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        if !matched_any_sym {
            for &to in dir_files {
                if to != from {
                    push_edge(to);
                    fr.symbol_edges.push((from, to, "*".into(), None));
                }
            }
        }
    }

    // White-box Go tests (`*_test.go` in `package foo`, not `package foo_test`) test same-directory
    // non-test `.go` files without an explicit import statement.
    if from_rec.class == crate::types::FileClass::Test
        && p.go_package.as_deref().is_some_and(|pkg| !pkg.ends_with("_test"))
        && let Some(dir_files) = ctx.go_dir_files.get(from_dir)
    {
        for &to in dir_files {
            if to != from {
                push_edge(to);
                fr.symbol_edges.push((from, to, "*".into(), None));
            }
        }
    }

    if fr.edges.len() > 1 {
        fr.edges.sort_unstable();
    }
    fr
}

fn lookup_rust_mod(dir: &str, name: &str, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    buf.clear();
    if !dir.is_empty() {
        buf.push_str(dir);
        buf.push('/');
    }
    buf.push_str(name);
    buf.push_str(".rs");
    if let Some(id) = index.get(buf.as_str()) {
        return Some(id);
    }
    let len = buf.len() - 3;
    buf.truncate(len);
    buf.push_str("/mod.rs");
    index.get(buf.as_str())
}

fn lookup_rust_crate_root(src_dir: &str, index: &FileIndex<'_>, buf: &mut String) -> Option<FileId> {
    for leaf in ["lib.rs", "main.rs"] {
        buf.clear();
        if !src_dir.is_empty() {
            buf.push_str(src_dir);
            buf.push('/');
        }
        buf.push_str(leaf);
        if let Some(id) = index.get(buf.as_str()) {
            return Some(id);
        }
    }
    None
}

fn resolve_rust_path_in_dir(
    base_dir: &str,
    segs: &[&str],
    index: &FileIndex<'_>,
    buf: &mut String,
) -> Option<FileId> {
    // Walk longest matching module prefix (e.g. `parse::FileParse` -> `src/parse.rs`).
    for len in (1..=segs.len()).rev() {
        let mut dir = base_dir.to_string();
        for &part in &segs[..len - 1] {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(part);
        }
        if let Some(id) = lookup_rust_mod(&dir, segs[len - 1], index, buf) {
            return Some(id);
        }
    }
    // Fallback to the module/crate root itself (e.g. `use crate::Options` defined in `src/lib.rs`,
    // or `use super::Thing` defined in `parent.rs` / `parent/mod.rs`).
    if let Some((parent, leaf)) = base_dir.rsplit_once('/')
        && let Some(id) = lookup_rust_mod(parent, leaf, index, buf)
    {
        return Some(id);
    }
    if !base_dir.is_empty()
        && let Some(id) = lookup_rust_mod("", base_dir, index, buf)
    {
        return Some(id);
    }
    lookup_rust_crate_root(base_dir, index, buf)
}

fn resolve_rust_file<'a>(p: &'a FileParse, ctx: &ResolveCtx<'a>, buf: &mut String) -> FileRes {
    let from = p.file;
    let from_rec = ctx.inv.get(from);
    let from_rel = from_rec.rel.as_str();
    let from_dir = from_rec.dir();
    let from_stem = from_rec.stem();
    let mut fr = FileRes { file: from, ..Default::default() };

    let owning_src_dir: &str = ctx
        .rust_crate_roots
        .iter()
        .find(|(cdir, _)| cdir.is_empty() || from_rel.starts_with(&format!("{cdir}/")))
        .map(|(_, sdir)| sdir.as_str())
        .unwrap_or_else(|| if ctx.index.get("src/lib.rs").is_some() || ctx.index.get("src/main.rs").is_some() { "src" } else { "" });

    let current_mod_dir = if matches!(from_stem, "lib" | "main" | "mod") {
        from_dir.to_string()
    } else if from_dir.is_empty() {
        from_stem.to_string()
    } else {
        format!("{from_dir}/{from_stem}")
    };

    let track_specs = !p.bindings.is_empty();
    let mut spec_targets: FastMap<&'a str, FileId> = FastMap::default();
    let mut push_edge = |to: FileId, spec: &'a str| {
        if to != from {
            if track_specs {
                spec_targets.entry(spec).or_insert(to);
            }
            if !fr.edges.contains(&(from, to)) {
                fr.edges.push((from, to));
            }
        }
    };

    for r in &p.refs {
        let spec = r.specifier.as_str();
        if let Some(mod_name) = spec.strip_prefix("mod:") {
            fr.attempts += 1;
            let hit = lookup_rust_mod(&current_mod_dir, mod_name, ctx.index, buf)
                .or_else(|| lookup_rust_mod(from_dir, mod_name, ctx.index, buf));
            match hit {
                Some(to) => {
                    fr.hits += 1;
                    push_edge(to, spec);
                }
                None => fr.unresolved.push((from, spec.to_string())),
            }
            continue;
        }
        let segs: Vec<&str> = spec.split("::").filter(|s| !s.is_empty()).collect();
        if segs.is_empty() {
            continue;
        }
        let first = segs[0];
        let (base_dir, rest): (String, &[&str]) = if first == "crate" {
            (owning_src_dir.to_string(), &segs[1..])
        } else if first == "self" {
            (current_mod_dir.clone(), &segs[1..])
        } else if first == "super" {
            let mut dir = current_mod_dir.clone();
            let mut idx = 0;
            while idx < segs.len() && segs[idx] == "super" {
                if dir == owning_src_dir {
                    idx += 1;
                    continue;
                }
                dir = dir.rsplit_once('/').map_or_else(String::new, |(parent, _)| parent.to_string());
                idx += 1;
            }
            (dir, &segs[idx..])
        } else if let Some((_, crate_src)) = ctx.mappings.rust_crates.iter().find(|(cname, _)| cname == first) {
            (crate_src.clone(), &segs[1..])
        } else if lookup_rust_mod(&current_mod_dir, first, ctx.index, buf).is_some() {
            // Bare relative submodule import inside `mod.rs` / `lib.rs` (e.g. `mod item; pub use item::Item;`).
            (current_mod_dir.clone(), &segs[..])
        } else {
            fr.externals.push(first.to_string());
            continue;
        };

        fr.attempts += 1;
        let hit = if rest.is_empty() {
            lookup_rust_crate_root(&base_dir, ctx.index, buf)
        } else {
            resolve_rust_path_in_dir(&base_dir, rest, ctx.index, buf)
        };
        match hit {
            Some(to) => {
                fr.hits += 1;
                push_edge(to, spec);
            }
            None => fr.unresolved.push((from, spec.to_string())),
        }
    }

    if track_specs {
        for b in &p.bindings {
            if let Some(&to) = spec_targets.get(b.specifier.as_str()) {
                fr.symbol_edges.push((from, to, b.imported.clone(), b.exported.clone()));
            }
        }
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

    let mut go_dir_files: FastMap<&str, Vec<FileId>> = FastMap::default();
    let mut go_dir_symbols: FastMap<(&str, &str), Vec<FileId>> = FastMap::default();
    for p in parsed {
        let rec = inv.get(p.file);
        if rec.language.is_go() && rec.class != crate::types::FileClass::Test {
            let dir = rec.dir();
            go_dir_files.entry(dir).or_default().push(p.file);
            for s in &p.symbols {
                if s.exported {
                    go_dir_symbols.entry((dir, s.name.as_str())).or_default().push(p.file);
                }
            }
        }
    }
    for v in go_dir_files.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
    for v in go_dir_symbols.values_mut() {
        v.sort_unstable();
        v.dedup();
    }

    let mut rust_crate_roots: Vec<(String, String)> = mappings
        .rust_crates
        .iter()
        .map(|(_, src_dir)| {
            let crate_dir = src_dir
                .strip_suffix("/src")
                .or_else(|| if src_dir == "src" { Some("") } else { None })
                .unwrap_or(src_dir.as_str())
                .to_string();
            (crate_dir, src_dir.clone())
        })
        .collect();
    rust_crate_roots.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.cmp(b)));
    rust_crate_roots.dedup();

    let ctx = ResolveCtx {
        inv,
        mappings,
        py_roots: &py_roots,
        py_local: &py_local,
        index: &index,
        local_dirs: &local_dirs(inv),
        go_dir_files: &go_dir_files,
        go_dir_symbols: &go_dir_symbols,
        rust_crate_roots: &rust_crate_roots,
    };

    let per_file: Vec<FileRes> = if parsed.len() >= 256 {
        parsed
            .par_iter()
            .map_init(|| String::with_capacity(128), |buf, p| resolve_file(p, &ctx, buf))
            .collect()
    } else {
        let mut buf = String::with_capacity(128);
        parsed.iter().map(|p| resolve_file(p, &ctx, &mut buf)).collect()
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
        broken_imports: broken_imports(inv, parsed, res),
        api_gaps: Default::default(),
        packages: package_importers(inv, res),
        package_paths: package_paths(parsed, res),
    }
}

pub fn lost_python_imports(
    inv: &Inventory,
    parsed: &[FileParse],
    package_dirs: &[String],
    is_deleted: impl Fn(FileId) -> bool,
) -> Vec<crate::cache::BrokenImport> {
    let current = Inventory {
        root: inv.root.clone(),
        files: inv.files.iter().filter(|f| !is_deleted(f.id)).cloned().collect(),
        skipped: Vec::new(),
        manifests: Vec::new(),
        excluded: Default::default(),
    };
    let (before, after) = (FileIndex::build(inv), FileIndex::build(&current));
    let roots = python_roots_from(inv, package_dirs, &top_python_packages(inv));
    let buf = &mut String::new();
    let mut find = |spec: &str, dir: &str, index: &FileIndex<'_>| {
        if spec.starts_with('.') {
            return resolve_py_relative(spec, dir, index, buf);
        }
        resolve_dotted(spec, &roots, index, buf)
            .or_else(|| resolve_py_sibling(spec, dir, index, buf))
            .or_else(|| resolve_py_ancestor(spec, dir, index, buf))
    };
    let is_still_a_package = |id: FileId| {
        let folder = inv.get(id).rel.strip_suffix("__init__.py");
        folder.is_some_and(|folder| current.files.iter().any(|f| f.language.is_python() && f.rel.starts_with(folder)))
    };

    let installed = crate::profile::InstalledPython::read(&inv.root, package_dirs);
    let is_replaced_by_package = |module: &str, old: FileId| {
        let (rel, top) = (&inv.get(old).rel, module.split('.').next().unwrap_or(module));
        let folder = rel.match_indices('/').map(|(end, _)| &rel[..=end]).find(|folder| folder.trim_end_matches('/').rsplit('/').next() == Some(top));
        let is_still_local = folder.is_some_and(|folder| current.files.iter().any(|f| f.language.is_python() && f.rel.starts_with(folder)));
        !top.is_empty() && !is_still_local && installed.provides(module)
    };

    let mut lost = Vec::new();
    for p in parsed.iter().filter(|p| inv.get(p.file).language.is_python() && !is_deleted(p.file)) {
        let (file, dir) = (&inv.get(p.file).rel, inv.get(p.file).dir());
        let refs = p.refs.iter().map(|r| (r, false));
        for (import, is_member) in refs.chain(p.py_members.iter().map(|m| (m, true))) {
            let spec = import.specifier.strip_prefix(DJANGO_INCLUDE_MARKER).unwrap_or(&import.specifier);
            let Some(old) = find(spec, dir, &before).filter(|id| is_deleted(*id)) else { continue };
            if is_still_a_package(old) || find(spec, dir, &after).is_some() {
                continue;
            }
            if is_replaced_by_package(if is_member { split_python_member(spec).0 } else { spec }, old) {
                continue;
            }
            if is_member {
                let (package, name) = split_python_member(spec);
                let module = find(package, dir, &after).map(|id| std::fs::read_to_string(&inv.get(id).abs).unwrap_or_default());
                if module.is_some_and(|text| may_define(&text, name)) {
                    continue;
                }
            }
            lost.push(crate::cache::BrokenImport { file: file.clone(), line: import.line, specifier: spec.to_string() });
        }
    }
    lost
}

fn split_python_member(spec: &str) -> (&str, &str) {
    let name = spec.rsplit('.').next().unwrap_or(spec);
    let package = &spec[..spec.len() - name.len()];
    let is_relative_only = package.bytes().all(|b| b == b'.');
    (if is_relative_only { package } else { package.trim_end_matches('.') }, name)
}

fn may_define(module: &str, name: &str) -> bool {
    module.contains("import *") || module.contains("__getattr__") || module.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| word == name)
}

fn package_importers(inv: &Inventory, res: &Resolution) -> BTreeMap<String, Vec<String>> {
    let mut packages: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, names) in res.file_externals.iter().enumerate() {
        for name in names {
            packages.entry(name.clone()).or_default().push(inv.get(id).rel.clone());
        }
    }
    packages.values_mut().for_each(|files| files.sort());
    packages
}

fn package_paths(parsed: &[FileParse], res: &Resolution) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for p in parsed {
        let Some(names) = res.file_externals.get(p.file).filter(|names| !names.is_empty()) else { continue };
        let is_below_package = |spec: &str| names.iter().any(|name| *name == package_name(spec) || spec.split('.').next() == Some(name));
        let specs = p.refs.iter().chain(&p.py_members).map(|r| r.specifier.as_str());
        paths.extend(specs.filter(|spec| spec.contains(['/', '.', ':']) && is_below_package(spec)).map(str::to_string));
    }
    paths
}

fn broken_imports(inv: &Inventory, parsed: &[FileParse], res: &Resolution) -> Vec<crate::cache::BrokenImport> {
    let is_local_package = |dotted: &str| {
        let top = dotted.split('.').next().unwrap_or(dotted);
        inv.files.iter().any(|f| f.dir().split('/').any(|segment| segment == top))
    };
    let mut out: Vec<crate::cache::BrokenImport> = res
        .unresolved
        .iter()
        .filter(|(_, spec)| !spec.is_empty() && spec.strip_prefix(DJANGO_INCLUDE_MARKER).is_none_or(is_local_package))
        .flat_map(|(id, spec)| {
            let lines = parsed[*id].refs.iter().filter(move |r| r.specifier == *spec).map(|r| r.line);
            lines.map(move |line| crate::cache::BrokenImport {
                file: inv.get(*id).rel.clone(),
                line,
                specifier: match spec.strip_prefix("mod:") {
                    Some(module) => format!("mod {module}"),
                    None => spec.strip_prefix(DJANGO_INCLUDE_MARKER).unwrap_or(spec).to_string(),
                },
            })
        })
        .collect();
    out.sort();
    out.dedup();
    out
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
    let chosen = governing_scope(mappings, from_dir);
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

fn governing_scope<'a>(mappings: &'a PathMappings, from_dir: &str) -> Option<&'a profile::PathScope> {
    mappings
        .scopes
        .iter()
        .filter(|s| !s.dir.is_empty() && scope_covers(&s.dir, from_dir))
        .max_by_key(|s| s.dir.len())
}

fn local_dirs(inv: &Inventory) -> FastSet<&str> {
    let mut dirs: FastSet<&str> = FastSet::default();
    dirs.insert("");
    for file in &inv.files {
        let mut dir = file.dir();
        while dirs.insert(dir) {
            dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
    dirs
}

fn tsconfig_targets(spec: &str, from_dir: &str, mappings: &PathMappings, local_dirs: &FastSet<&str>) -> Vec<String> {
    let spec = strip_spec_query(spec);
    if spec.starts_with('.') {
        return Vec::new();
    }
    let scope = governing_scope(mappings, from_dir);
    let mut targets = Vec::new();
    for (pattern, mapped) in scope.map_or(&mappings.paths, |s| &s.paths).iter().filter(|(pattern, _)| pattern != "*") {
        let Some(tail) = match_alias_slice(pattern, spec) else { continue };
        for target in mapped {
            let fixed = target.split('*').next().unwrap_or(target);
            if local_dirs.contains(fixed.rsplit_once('/').map_or("", |(dir, _)| dir)) {
                targets.push(target.replacen('*', tail, 1));
            }
        }
    }
    if let Some((head, _)) = spec.split_once('/') {
        for base in [scope.and_then(|s| s.base_url.as_deref()), mappings.base_url.as_deref()].into_iter().flatten() {
            let prefix = if base.is_empty() || base == "." { String::new() } else { format!("{base}/") };
            if local_dirs.contains(format!("{prefix}{head}").as_str()) {
                targets.push(format!("{prefix}{spec}"));
            }
        }
    }
    targets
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
    add_file_system_routes(inv, parsed);

    if !parsed.iter().any(|p| !p.includes.is_empty() || !p.router_mounts.is_empty()) {
        return;
    }
    let index = FileIndex::build(inv);
    let roots = python_roots(inv, package_dirs);
    let by_file: HashMap<FileId, usize> = parsed.iter().enumerate().map(|(i, p)| (p.file, i)).collect();
    let mut buf = String::with_capacity(128);

    // 1. Multi-hop Django `include('pkg.urls')` stitching (cycle-safe DFS up to 8 hops).
    if parsed.iter().any(|p| !p.includes.is_empty()) {
        for include in parsed.iter_mut().flat_map(|p| &mut p.includes) {
            include.external = resolve_dotted(&include.module, &roots, &index, &mut buf).is_none();
        }
        let base_routes: Vec<Vec<Route>> = parsed.iter().map(|p| p.routes.clone()).collect();
        let ctx = IncludeCtx { inv, base_routes: &base_routes, parsed, roots: &roots, index: &index, by_file: &by_file };
        let mut stitched: Vec<Vec<Route>> = vec![Vec::new(); parsed.len()];
        for (i, out_routes) in stitched.iter_mut().enumerate() {
            if !inv.get(parsed[i].file).language.is_python() || parsed[i].includes.is_empty() {
                continue;
            }
            let mut state = IncludeState {
                visited: vec![i],
                existing: parsed[i].routes.iter().map(|r| (route_path(r).to_vec(), r.view.clone())).collect(),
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
    let mut mount_adj: Vec<Vec<(Vec<String>, usize)>> = vec![Vec::new(); parsed.len()];
    let mut unread_mounts: Vec<(usize, usize)> = Vec::new();
    for i in 0..parsed.len() {
        if !inv.get(parsed[i].file).language.is_python() || parsed[i].router_mounts.is_empty() {
            continue;
        }
        let from_dir = inv.get(parsed[i].file).dir();
        for (m, mount) in parsed[i].router_mounts.iter().enumerate() {
            let prefix = if !mount.prefix.is_empty() {
                mount.prefix.clone()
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
                if imports_python_name(&parsed[i], &mount.target) {
                    unread_mounts.push((i, m));
                }
                continue;
            };
            mount_adj[i].push((prefix, j));
        }
    }
    for (i, m) in unread_mounts {
        parsed[i].router_mounts[m].external = true;
    }
    if !import_edges.is_empty() && parsed.iter().any(|p| !inv.get(p.file).language.is_python() && !p.router_mounts.is_empty()) {
        let mut out_imports: HashMap<FileId, Vec<FileId>> = HashMap::new();
        for &(from, to) in import_edges {
            if from != to {
                out_imports.entry(from).or_default().push(to);
            }
        }
        let mut read_mounts: Vec<(usize, usize)> = Vec::new();
        for (i, p) in parsed.iter().enumerate() {
            let from = inv.get(p.file);
            if from.language.is_python() || from.class == crate::types::FileClass::Test {
                continue;
            }
            let Some(targets) = out_imports.get(&p.file) else { continue };
            for (m, mount) in p.router_mounts.iter().enumerate() {
                if let Some(j) = resolve_non_py_mounted_router(inv, parsed, from.language, targets, &out_imports, &by_file, mount) {
                    mount_adj[i].push((mount.prefix.clone(), j));
                    read_mounts.push((i, m));
                }
            }
        }
        for (i, m) in read_mounts {
            parsed[i].router_mounts[m].external = false;
        }
    }

    let mut additions: Vec<(usize, Route)> = Vec::new();
    let mut mounted_children: HashSet<usize> = HashSet::new();
    if mount_adj.iter().any(|edges| !edges.is_empty()) {
        let base_routes: Vec<Vec<Route>> = parsed.iter().map(|p| p.routes.clone()).collect();
        let ctx = MountCtx { adj: &mount_adj, base_routes: &base_routes };
        let mut state = MountState { visited: Vec::new(), out: &mut additions, mounted_children: &mut mounted_children };
        for (i, edges) in mount_adj.iter().enumerate() {
            if edges.is_empty() {
                continue;
            }
            state.visited.clear();
            state.visited.push(i);
            collect_mounted_routes(i, 0, &[], &ctx, &mut state);
        }
    }
    for (j, route) in additions {
        if !parsed[j].routes.contains(&route) {
            parsed[j].routes.push(route);
        }
    }
    for j in mounted_children {
        let fuller: Vec<Route> = parsed[j].routes.clone();
        parsed[j].routes.retain(|r| {
            !r.segments.is_empty()
                && !fuller.iter().any(|other| {
                    (other.view == r.view || (is_path_label(&other.view) && is_path_label(&r.view)))
                        && other.method == r.method
                        && route_path(other).len() > route_path(r).len()
                        && route_path(other).ends_with(route_path(r))
                })
        });
    }
}

fn route_path(route: &Route) -> &[String] {
    if route.shape.is_empty() { &route.segments } else { &route.shape }
}

fn is_path_label(view: &str) -> bool {
    view.contains(" /")
}

fn imports_python_name(p: &FileParse, name: &str) -> bool {
    p.refs.iter().any(|r| r.specifier.rsplit('.').next() == Some(name)) || p.bindings.iter().any(|b| b.exported.as_deref() == Some(name))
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

struct MountCtx<'a> {
    adj: &'a [Vec<(Vec<String>, usize)>],
    base_routes: &'a [Vec<Route>],
}

struct MountState<'a> {
    visited: Vec<usize>,
    out: &'a mut Vec<(usize, Route)>,
    mounted_children: &'a mut HashSet<usize>,
}

fn below_prefix(prefix: &[String], route: &Route) -> Route {
    let shape: Vec<String> = prefix.iter().chain(route_path(route)).cloned().collect();
    let segments = crate::parse::literal_segments(&shape);
    let view = match route.view.split_once(" /") {
        Some((verb, _)) => format!("{verb} /{}", segments.join("/")),
        None => route.view.clone(),
    };
    Route { segments, view, shape, ..route.clone() }
}

fn collect_mounted_routes(
    cur: usize,
    depth: usize,
    prefix: &[String],
    ctx: &MountCtx<'_>,
    state: &mut MountState<'_>,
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
                if route_path(route).first() == next_prefix.first() {
                    continue;
                }
                state.out.push((*child, below_prefix(&next_prefix, route)));
            }
        }
        state.visited.push(*child);
        collect_mounted_routes(*child, depth + 1, &next_prefix, ctx, state);
        state.visited.pop();
    }
}

fn resolve_non_py_mounted_router(
    inv: &Inventory,
    parsed: &[FileParse],
    from_lang: crate::types::Language,
    imported: &[FileId],
    out_imports: &HashMap<FileId, Vec<FileId>>,
    by_file: &HashMap<FileId, usize>,
    mount: &crate::parse::RouterMount,
) -> Option<usize> {
    let target = mount.target.as_str();
    let low = target.to_ascii_lowercase();
    let trimmed = low
        .strip_suffix("router")
        .or_else(|| low.strip_suffix("routes"))
        .unwrap_or(&low);
    let mut expanded: Vec<FileId> = imported.to_vec();
    for &to in imported {
        if let Some(hop2) = out_imports.get(&to) {
            for &to2 in hop2 {
                if !expanded.contains(&to2) {
                    expanded.push(to2);
                }
            }
        }
    }
    let mut candidates = Vec::new();
    for to in expanded {
        let Some(&j) = by_file.get(&to) else { continue };
        let to_lang = inv.get(to).language;
        if to_lang.is_js_ts() != from_lang.is_js_ts()
            || (!from_lang.is_js_ts() && to_lang != from_lang)
            || (parsed[j].routes.is_empty() && parsed[j].router_mounts.is_empty())
        {
            continue;
        }
        let stem = inv.get(to).stem().to_ascii_lowercase();
        let dir_leaf = inv.get(to).dir().rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        let sym_match = parsed[j].symbols.iter().any(|s| s.name == target);
        if sym_match || stem == low || dir_leaf == low || (!trimmed.is_empty() && (stem == trimmed || dir_leaf == trimmed)) {
            return Some(j);
        }
        candidates.push(j);
    }
    (candidates.len() == 1 && !mount.external).then(|| candidates[0])
}

const FILE_ROUTE_VERBS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
const NITRO_HANDLERS: &[&str] = &["defineEventHandler", "eventHandler", "defineCachedEventHandler", "cachedEventHandler", "defineLazyEventHandler"];

fn add_file_system_routes(inv: &Inventory, parsed: &mut [FileParse]) {
    for p in parsed.iter_mut() {
        let f = inv.get(p.file);
        if !f.language.is_js_ts() || f.class != crate::types::FileClass::Source {
            continue;
        }
        let Some((path, method)) = file_route_path(&f.rel, p) else { continue };
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty() && !(s.starts_with('(') && s.ends_with(')'))).collect();
        let is_param = |s: &str| s.starts_with('[') && s.ends_with(']');
        let shape: Vec<String> = parts.iter().map(|s| if is_param(s) { "*".to_string() } else { s.to_string() }).collect();
        let route = |shape: Vec<String>, open| {
            let segments = crate::parse::literal_segments(&shape);
            Route { view: segments.join("/"), segments, method: method.clone(), shape, open }
        };
        let mut routes = vec![route(shape.clone(), path.contains("[..."))];
        if parts.last().is_some_and(|last| last.starts_with("[[")) {
            routes.push(route(shape[..shape.len() - 1].to_vec(), false));
        }
        for route in routes {
            if !route.segments.is_empty() && !p.routes.contains(&route) {
                p.routes.push(route);
            }
        }
    }
}

fn below_dir<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    path.strip_prefix(dir).or_else(|| path.split_once(&format!("/{dir}")).map(|(_, tail)| tail))
}

fn file_route_path(rel: &str, p: &FileParse) -> Option<(String, Option<String>)> {
    let norm = rel.replace('\\', "/");
    let without_ext = norm.rsplit_once('.').map_or(norm.as_str(), |(base, _)| base);
    let mut verbs = p.symbols.iter().filter(|s| s.exported && FILE_ROUTE_VERBS.contains(&s.name.as_str())).map(|s| s.name.clone());
    let first_verb = verbs.next();
    let has_verb = first_verb.is_some();
    let only_verb = first_verb.filter(|_| verbs.next().is_none());
    if let Some(dir) = below_dir(without_ext, "app/").and_then(|t| t.strip_suffix("/route")).filter(|_| has_verb) {
        return Some((dir.to_string(), only_verb));
    }
    if let Some(dir) = below_dir(without_ext, "routes/").and_then(|t| t.strip_suffix("/+server")).filter(|_| has_verb) {
        return Some((dir.to_string(), only_verb));
    }
    if p.called_names.iter().any(|name| NITRO_HANDLERS.contains(&name.as_str())) {
        let path = below_dir(without_ext, "server/api/").map(|t| format!("api/{t}")).or_else(|| below_dir(without_ext, "server/routes/").map(str::to_string))?;
        let (path, method) = match path.rsplit_once('.') {
            Some((path, verb)) if crate::parse::normalize_http_method(verb).is_some() => (path, crate::parse::normalize_http_method(verb)),
            _ => (path.as_str(), None),
        };
        return Some((path.strip_suffix("/index").unwrap_or(path).to_string(), method));
    }
    let page = below_dir(without_ext, "pages/api/")?;
    let page = page.strip_suffix("/index").unwrap_or(page);
    (page != "index" && page.split('/').any(|s| !s.starts_with('['))).then(|| (format!("api/{page}"), only_verb))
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
        next_prefix.extend(inc.prefix.iter().cloned());
        for route in &ctx.base_routes[j] {
            let route = below_prefix(&next_prefix, route);
            if state.existing.insert((route.shape.clone(), route.view.clone())) {
                state.out.push(route);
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

pub fn package_name(spec: &str) -> String {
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
        assert_eq!(p2[0].routes, vec![Route { segments: vec!["api".into(), "tags".into()], view: "TagView".into(), method: None, shape: vec!["api".into(), "tags".into()], open: false }]);
    }
}
