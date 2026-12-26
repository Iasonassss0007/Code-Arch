use crate::cache::{BrokenImport, Store, StoredFile, sha_hex};
use crate::inventory::{self, Inventory};
use crate::query::{ImportMap, RouteMap};
use crate::types::{FileId, FileRecord, Language};
use crate::{contract, git, parse, profile, query, resolve};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

#[derive(Debug, Default, Clone)]
pub struct DeletedLinks {
    pub paths: BTreeSet<String>,
    pub importers: ImportMap,
    pub routes: RouteMap,
    pub unrecovered: Vec<String>,
    pub lost_python_imports: Vec<BrokenImport>,
}

pub fn broken_imports(repo: &Path, dir: &Path, base: Option<&str>, indexed: &[BrokenImport]) -> Result<Vec<BrokenImport>, String> {
    let changed = match git::changed_files(repo, base) {
        Ok(paths) => paths,
        Err(e) if base.is_some() => return Err(e),
        Err(_) => Vec::new(),
    };
    let python: Vec<String> = changed.into_iter().filter(|p| Language::from_path(Path::new(p)).is_some_and(|l| l.is_python())).collect();
    let mut broken = links(repo, dir, base, &python).lost_python_imports;
    broken.extend_from_slice(indexed);
    broken.sort();
    broken.dedup();
    Ok(broken)
}

pub fn links(repo: &Path, dir: &Path, base: Option<&str>, changed: &[String]) -> DeletedLinks {
    let missing: Vec<String> = changed
        .iter()
        .filter(|p| Language::from_path(Path::new(p)).is_some() && !repo.join(p).exists())
        .cloned()
        .collect();
    if missing.is_empty() {
        return DeletedLinks::default();
    }
    let restored = git::previous_contents(repo, base, &missing);
    let mut out = if restored.is_empty() { DeletedLinks::default() } else { resolve_with(repo, dir, &restored).unwrap_or_default() };
    out.unrecovered = missing.iter().filter(|p| !out.paths.contains(*p)).cloned().collect();
    out.paths = missing.into_iter().collect();
    out
}

fn resolve_with(repo: &Path, dir: &Path, restored: &HashMap<String, String>) -> anyhow::Result<DeletedLinks> {
    let root = inventory::canonical_root(repo)?;
    let mut store = Store::load(dir);
    let mut inv = inventory::collect_with_store(&root, &mut store)?;
    add_restored_files(&mut inv, &mut store, restored);

    let profile = profile::detect(&inv);
    let mut parsed = parse::parse_all_cached(&inv, &mut store.files);
    let res = resolve::resolve_all(&inv, &parsed, &profile.mappings, &profile.package_dirs);
    resolve::stitch_route_includes_with_edges(&inv, &mut parsed, &profile.package_dirs, &res.edges);
    let route_links = contract::route_join_with_imports(&inv, &parsed, &res.edges);

    let is_restored = |id: FileId| restored.contains_key(&inv.get(id).rel);
    let mut importers = ImportMap::new();
    for &(from, to) in res.edges.iter().filter(|&&(from, to)| from != to && is_restored(to)) {
        importers.entry(inv.get(to).rel.clone()).or_default().push(inv.get(from).rel.clone());
    }
    let restored_routes: Vec<_> = route_links.into_iter().filter(|link| is_restored(link.view_file)).collect();
    Ok(DeletedLinks {
        paths: restored.keys().cloned().collect(),
        importers,
        routes: query::parse_routes(&contract::routes_markdown(&inv, &restored_routes)),
        unrecovered: Vec::new(),
        lost_python_imports: resolve::lost_python_imports(&inv, &parsed, &profile.package_dirs, is_restored),
    })
}

fn add_restored_files(inv: &mut Inventory, store: &mut Store, restored: &HashMap<String, String>) {
    let mut parsers = parse::Parsers::new();
    for (rel, text) in restored {
        let Some(language) = Language::from_path(Path::new(rel)) else { continue };
        let class = inventory::classify(rel, text);
        if !class.is_analyzed() {
            continue;
        }
        let (loc, bytes, hash) = (text.lines().count(), text.len() as u64, sha_hex(text.as_bytes()));
        store.files.insert(
            rel.clone(),
            StoredFile {
                mtime_ns: 0,
                size: bytes,
                hash: hash.clone(),
                loc,
                class,
                language,
                parse: parse::parse_one(&mut parsers, 0, language, text),
                parse_hash: hash,
            },
        );
        inv.files.push(FileRecord { id: 0, rel: rel.clone(), abs: inv.root.join(rel), language, bytes, loc, class });
    }
    inv.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    for (id, file) in inv.files.iter_mut().enumerate() {
        file.id = id;
    }
}
