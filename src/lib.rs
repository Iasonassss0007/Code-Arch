//! Code Arch — deterministic local code-graph analysis and map generation.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod agents;
pub mod api_gaps;
pub mod cache;
pub mod check;
pub mod cluster;
pub mod confidence;
pub mod contract;
pub mod deleted;
pub mod flows;
pub mod freshness;
pub mod git;
pub mod graph;
pub mod inventory;
pub mod label;
pub mod mcp;
pub mod parse;
mod parse_go;
mod parse_rust;
pub mod profile;
pub mod query;
pub mod rank;
pub mod render;
pub mod resolve;
pub mod setup;
pub mod split;
pub mod types;

use anyhow::{Context, Result};
use label::{DerivedLabeler, Label, Labeler};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use types::FileId;

pub const DEFAULT_BUDGET: usize = 4_000;
pub const DEFAULT_MAX_DOMAINS: usize = 12;

pub struct Options {
    pub root: PathBuf,
    pub out: Option<PathBuf>,
    pub budget: usize,
    pub max_domains: usize,
    pub seed: u64,
    pub write_index: bool,
    pub no_git: bool,
    pub codearch_dir: Option<PathBuf>,
    pub map: bool,
    pub unresolved: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            root: PathBuf::from("."),
            out: None,
            budget: DEFAULT_BUDGET,
            max_domains: DEFAULT_MAX_DOMAINS,
            seed: 0x5EED,
            write_index: true,
            no_git: false,
            codearch_dir: None,
            map: true,
            unresolved: false,
        }
    }
}

#[derive(Default)]
pub struct RunReport {
    pub files: usize,
    pub loc: usize,
    pub domains: usize,
    pub map_tokens: usize,
    pub source_tokens_estimate: usize,
    pub resolution_rate: f64,
    pub unresolved: usize,
    pub unresolved_pairs: Vec<(String, String)>,
    pub external_refs: usize,
    pub asset_refs: usize,
    pub excluded_refs: usize,
    pub map: bool,
    pub out_path: Option<PathBuf>,
    pub index_path: Option<PathBuf>,
    pub imports_path: PathBuf,
    pub import_edges: usize,
    pub imports_tokens: usize,
    pub cochange_pairs: usize,
    pub commits_read: usize,
    pub confidence: f64,
    pub low_confidence_domains: usize,
    pub split: bool,
    pub flows: usize,
    pub flows_dropped: bool,
    pub used_directory_fallback: bool,
    pub truncated: bool,
    pub over_domain_cap: bool,
    pub contracts: usize,
    pub url_contracts: usize,
    pub semantic_contracts: usize,
    pub route_views: usize,
    pub routes_path: Option<PathBuf>,
}

struct Timer {
    enabled: bool,
    last: std::cell::Cell<std::time::Instant>,
}

impl Timer {
    fn new() -> Timer {
        Timer { enabled: std::env::var_os("CODEARCH_TIME").is_some(), last: std::cell::Cell::new(std::time::Instant::now()) }
    }
    fn done(&self, stage: &str) {
        if self.enabled {
            let now = std::time::Instant::now();
            eprintln!("time {:<12} {:>8.2}s", stage, (now - self.last.get()).as_secs_f64());
            self.last.set(now);
        }
    }
}

fn label_one(s: &label::ClusterSummary, taken: &mut Vec<String>) -> Label {
    let l = DerivedLabeler.label(s, taken);
    taken.push(l.name.clone());
    l
}

fn split_fingerprint(store: &cache::Store, opts: &Options) -> String {
    let mut parts: Vec<String> = store.files.iter().map(|(rel, f)| format!("{rel}:{}", f.hash)).collect();
    parts.sort();
    parts.push(format!("git:{}", store.git.as_ref().map_or("none", |g| g.head.as_str())));
    parts.push(format!("nogit:{}", opts.no_git));
    parts.push(format!("budget:{}:{}", opts.budget, opts.max_domains));
    parts.push(format!("seed:{}", opts.seed));
    cache::sha_hex(parts.join("\n").as_bytes())
}

fn import_index_and_hubs(
    inv: &inventory::Inventory,
    profile: &profile::Profile,
    res: &resolve::Resolution,
    with_map: bool,
) -> (render::ImportsIndex, Vec<(String, usize)>) {
    let paths: Vec<&str> = inv.files.iter().map(|f| f.rel.as_str()).collect();
    let mut import_in = vec![Vec::new(); inv.len()];
    for &(from, to) in &res.edges {
        if from < inv.len() && to < inv.len() && from != to {
            import_in[to].push(from);
        }
    }
    for row in &mut import_in {
        row.sort_unstable();
        row.dedup();
    }
    let title = render::map_title(profile, inv);
    if with_map {
        let imports = render::import_index(&title, &paths, &import_in, res.resolution_rate, res.unresolved.len());
        let hubs = render::import_hubs(&paths, &import_in, render::IMPORT_HUBS);
        (imports, hubs)
    } else {
        let imports = render::import_index_fast(&title, &paths, &import_in, res.resolution_rate, res.unresolved.len());
        (imports, Vec::new())
    }
}

fn write_indexes(
    dir: &Path,
    inv: &inventory::Inventory,
    imports: &render::ImportsIndex,
    route_links: &[contract::RouteLink],
    symbols: &cache::SymbolIndex,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let imports_path = dir.join("imports.md");
    cache::write_atomic(&imports_path, &imports.markdown)?;
    let routes_file = dir.join("routes.md");
    let routes_path = if route_links.is_empty() {
        let _ = std::fs::remove_file(&routes_file);
        None
    } else {
        cache::write_atomic(&routes_file, &contract::routes_markdown(inv, route_links))?;
        Some(routes_file)
    };
    symbols.save(dir)?;
    Ok((imports_path, routes_path))
}

fn unresolved_pairs(inv: &inventory::Inventory, res: &resolve::Resolution) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = res
        .unresolved
        .iter()
        .map(|(id, spec)| (inv.files.get(*id).map_or_else(|| "?".into(), |f| f.rel.clone()), spec.clone()))
        .collect();
    pairs.sort();
    pairs
}

pub fn run(opts: &Options) -> Result<RunReport> {
    let timer = Timer::new();
    let root = inventory::canonical_root(&opts.root)?;
    let dir = opts.codearch_dir.clone().unwrap_or_else(|| root.join(".codearch"));
    let mut store = cache::Store::load(&dir);
    timer.done("cache-load");
    let inv = inventory::collect_with_store(&root, &mut store)?;
    timer.done("inventory");
    if inv.is_empty() {
        anyhow::bail!("no JavaScript, TypeScript or Python source files found under {}", root.display());
    }
    let profile = profile::detect(&inv);
    let routes = profile::route_hints(&profile, &inv);
    timer.done("profile");
    let mut parsed = parse::parse_all_cached(&inv, &mut store.files);
    timer.done("parse");
    let res = resolve::resolve_all(&inv, &parsed, &profile.mappings, &profile.package_dirs);
    timer.done("resolve");
    resolve::stitch_route_includes_with_edges(&inv, &mut parsed, &profile.package_dirs, &res.edges);

    let contracts = contract::join(&inv, &parsed);
    let semantic_contracts = contract::semantic_join(&inv, &parsed);
    let route_links = contract::route_join_with_imports(&inv, &parsed, &res.edges);
    let (imports, hubs) = import_index_and_hubs(&inv, &profile, &res, opts.map);
    let mut symbols = resolve::build_symbol_index(&inv, &parsed, &res);
    symbols.api_gaps = api_gaps::find(&inv, &parsed);

    let mut report = RunReport {
        files: inv.len(),
        loc: inv.total_loc(),
        source_tokens_estimate: (inv.files.iter().map(|f| f.bytes).sum::<u64>() / 4) as usize,
        resolution_rate: res.resolution_rate,
        unresolved: res.unresolved.len(),
        unresolved_pairs: unresolved_pairs(&inv, &res),
        external_refs: res.externals.values().sum(),
        asset_refs: res.asset_refs,
        excluded_refs: res.excluded_refs,
        import_edges: imports.imports,
        imports_tokens: imports.tokens,
        contracts: contracts.len() + semantic_contracts.len(),
        url_contracts: contracts.len(),
        semantic_contracts: semantic_contracts.len(),
        route_views: route_links.len(),
        ..Default::default()
    };

    if !opts.map {
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let (imports_path, routes_path) = write_indexes(&dir, &inv, &imports, &route_links, &symbols)?;
        if let Err(e) = store.save(&dir) {
            eprintln!("warning: cannot write cache: {e:#}");
        }
        timer.done("indexes+write");
        report.imports_path = imports_path;
        report.routes_path = routes_path;
        return Ok(report);
    }

    let cc = if opts.no_git { git::CoChange::default() } else { git::collect_cached(&inv.root, &inv, &mut store.git) };
    timer.done("git");
    let fingerprint = split_fingerprint(&store, opts);
    let memo_split = store.split_decision.as_ref().filter(|d| d.fingerprint == fingerprint).map(|d| d.split);
    let g = graph::build_with_semantic(&inv, &res, &cc, &contracts, &semantic_contracts);
    timer.done("graph");

    let used_directory_fallback = g.edge_count() == 0;
    let part = if used_directory_fallback {
        cluster::directory_partition(&inv)
    } else {
        cluster::partition_targeting(&g, opts.max_domains, opts.seed)
    };
    timer.done("cluster");
    let scores = rank::score(&g, &routes, &cc.churn);
    timer.done("rank");
    let stability = confidence::file_stability(&g, &part, opts.max_domains, opts.seed);
    timer.done("stability");
    let sum_input = label::SummarizeInput {
        inv: &inv,
        parsed: &parsed,
        res: &res,
        g: &g,
        scores: &scores,
        routes: &routes,
    };
    let summaries = label::summarize(&sum_input, &part);
    timer.done("summarize");
    let mut taken = Vec::new();
    let labels: Vec<Label> = summaries.iter().map(|s| label_one(s, &mut taken)).collect();
    timer.done("label");
    let conf: Vec<confidence::ClusterConfidence> = summaries
        .iter()
        .map(|c| confidence::for_cluster(&c.files, &res, &g, &stability, !cc.is_empty()))
        .collect();

    let rels: Vec<String> = inv.files.iter().map(|f| f.rel.clone()).collect();
    let mut routes_by_file: HashMap<FileId, Vec<&str>> = HashMap::new();
    for r in &routes {
        routes_by_file.entry(r.file).or_default().push(r.label.as_str());
    }
    let domain_flows: Vec<Vec<flows::Flow>> = summaries
        .iter()
        .zip(&conf)
        .map(|(s, c)| {
            if c.band() != confidence::Band::High {
                return Vec::new();
            }
            let members: HashSet<FileId> = s.files.iter().copied().collect();
            let mut entries: Vec<(FileId, &str)> = routes_by_file
                .iter()
                .filter(|(f, _)| members.contains(f))
                .flat_map(|(f, ls)| ls.iter().map(move |l| (*f, *l)))
                .collect();
            entries.sort_by(|&(a, _), &(b, _)| {
                scores[b].partial_cmp(&scores[a]).unwrap_or(std::cmp::Ordering::Equal).then_with(|| rels[a].cmp(&rels[b]))
            });
            entries.truncate(flows::MAX_FLOWS);
            flows::domain_flows(&s.files, &entries, &g, &scores, &rels)
        })
        .collect();
    timer.done("flows");

    let map_input = render::MapInput {
        inv: &inv,
        profile: &profile,
        res: &res,
        parsed: &parsed,
        summaries: &summaries,
        labels: &labels,
        imports: &imports,
        hubs: &hubs,
        confidence: &conf,
        flows: &domain_flows,
        cochange_pairs: cc.has_history().then_some(cc.pairs.len()),
        contracts: contracts.len(),
        semantic_contracts: semantic_contracts.len(),
        has_routes: !route_links.is_empty(),
        budget: opts.budget,
    };
    let out_path = opts.out.clone().unwrap_or_else(|| inv.root.join("CODEBASE.md"));
    let rendered = (memo_split != Some(true)).then(|| render::render_map(&map_input));
    let split = memo_split.unwrap_or_else(|| rendered.as_ref().is_some_and(|r| r.tokens > opts.budget));
    if memo_split.is_none() {
        store.split_decision = Some(cache::SplitDecision { fingerprint, split });
    }
    let (markdown, index_hierarchy, map_tokens, domain_count) = if !split {
        let r = rendered.as_ref().expect("flat path always renders");
        (r.markdown.clone(), None, r.tokens, summaries.len())
    } else {
        render_split(&sum_input, &rels, &cc, opts, &dir, &map_input, &mut taken)?
    };
    cache::write_atomic(&out_path, &markdown)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let (imports_path, routes_path) = write_indexes(&dir, &inv, &imports, &route_links, &symbols)?;
    let index_path = if opts.write_index {
        let p = dir.join("index.json");
        let json = render::index_json(&map_input, map_tokens, index_hierarchy);
        cache::write_atomic(&p, &json)?;
        Some(p)
    } else {
        None
    };
    if let Err(e) = store.save(&dir) {
        eprintln!("warning: cannot write cache: {e:#}");
    }
    timer.done("render+write");

    report.map = true;
    report.domains = domain_count;
    report.map_tokens = map_tokens;
    report.out_path = Some(out_path);
    report.index_path = index_path;
    report.imports_path = imports_path;
    report.routes_path = routes_path;
    report.confidence = confidence::global(&conf, &summaries.iter().map(|c| c.size()).collect::<Vec<_>>());
    report.low_confidence_domains = conf.iter().filter(|c| c.band() == confidence::Band::Low).count();
    report.flows = domain_flows.iter().map(|f| f.len()).sum();
    report.flows_dropped = rendered.as_ref().is_some_and(|r| r.flows_dropped);
    report.split = split;
    report.cochange_pairs = cc.pairs.len();
    report.commits_read = cc.commits_read;
    report.used_directory_fallback = used_directory_fallback;
    report.truncated = rendered.as_ref().is_some_and(|r| r.truncated);
    report.over_domain_cap = summaries.len() > opts.max_domains;
    Ok(report)
}

fn render_split(
    sum_input: &label::SummarizeInput<'_>,
    rels: &[String],
    cc: &git::CoChange,
    opts: &Options,
    dir: &Path,
    map_input: &render::MapInput<'_>,
    taken: &mut Vec<String>,
) -> Result<(String, Option<serde_json::Value>, usize, usize)> {
    let (inv, g, summaries, labels) = (sum_input.inv, sum_input.g, map_input.summaries, map_input.labels);
    let mut units = split::coarse(g, rels, opts.seed, opts.max_domains);
    let mut file_unit = vec![0usize; inv.len()];
    for (u, unit) in units.iter().enumerate() {
        for &f in &unit.files {
            file_unit[f] = u;
        }
    }
    let new_members: Vec<Vec<FileId>> = summaries.iter().map(|s| s.files.clone()).collect();
    let connected = split::fine_connected(g, &new_members);
    let parent = split::nest(&new_members, &file_unit);
    for (fine_id, &u) in parent.iter().enumerate() {
        if let Some(unit) = units.get_mut(u) {
            unit.fine.push(fine_id);
        }
    }
    let part_coarse = cluster::Partition { membership: file_unit, count: units.len() };
    let coarse_summaries = label::summarize(sum_input, &part_coarse);
    let unit_files: Vec<Vec<FileId>> = units.iter().map(|u| u.files.clone()).collect();
    let coarse_files: Vec<Vec<FileId>> = coarse_summaries.iter().map(|s| s.files.clone()).collect();
    let new_pos: Vec<usize> = split::align_by_files(&unit_files, &coarse_files)
        .into_iter()
        .map(|s| s.min(units.len().saturating_sub(1)))
        .collect();
    let mut reordered = vec![
        split::CoarseUnit { kind: split::UnitKind::Bucket, files: Vec::new(), fine: Vec::new(), dir_key: String::new() };
        units.len()
    ];
    for (u, unit) in units.into_iter().enumerate() {
        reordered[new_pos[u]] = unit;
    }
    let units = reordered;
    let parent: Vec<usize> = parent.iter().map(|&u| new_pos[u]).collect();
    let coarse_labels: Vec<Label> = units
        .iter()
        .zip(&coarse_summaries)
        .map(|(u, s)| if u.kind == split::UnitKind::Full { label_one(s, taken) } else { bucket_label(u) })
        .collect();
    let fine_labels: Vec<Option<String>> = summaries
        .iter()
        .enumerate()
        .map(|(i, s)| (s.files.len() >= 2 && connected.get(i).copied().unwrap_or(false)).then(|| labels[i].name.clone()))
        .collect();
    let extra: Vec<Vec<String>> = units
        .iter()
        .enumerate()
        .map(|(i, u)| if u.kind == split::UnitKind::Full { coarse_summaries[i].top_symbols.clone() } else { Vec::new() })
        .collect();
    let mut terms = split::routing_terms(&units, rels, &extra);
    let names: Vec<String> = units
        .iter()
        .enumerate()
        .map(|(i, u)| if u.kind == split::UnitKind::Full { coarse_labels[i].name.clone() } else { u.dir_key.clone() })
        .collect();
    let slugs = split::assign_slugs(&names);
    let budgets = split::domain_budgets(&units, &cc.churn);

    for _ in 0..5 {
        let view = render::SplitView {
            units: &units,
            summaries: &coarse_summaries,
            labels: &coarse_labels,
            terms: &terms,
            slugs: &slugs,
            budgets: &budgets,
            parent: &parent,
            fine_labels: &fine_labels,
        };
        let root = render::render_split_root(map_input, &view);
        let root_tokens = render::count_tokens(&root);
        if root_tokens <= opts.budget || terms.iter().all(|t| t.len() <= 1) {
            let domains_dir = dir.join("domains");
            std::fs::create_dir_all(&domains_dir).with_context(|| format!("cannot create {}", domains_dir.display()))?;
            for (i, slug) in slugs.iter().enumerate() {
                let mut md = String::new();
                for &cap in &[60usize, 30, 15, 8, 4] {
                    md = render::render_domain(map_input, &view, i, cap);
                    if render::count_tokens(&md) <= budgets[i] {
                        break;
                    }
                }
                cache::write_atomic(&domains_dir.join(format!("{slug}.md")), &md)
                    .with_context(|| format!("cannot write domain {slug}"))?;
            }
            return Ok((root, Some(split::hierarchy_json(&units, &names, &parent)), root_tokens, units.len()));
        }
        for t in &mut terms {
            t.truncate(t.len().div_ceil(2));
        }
    }
    anyhow::bail!("split root exceeds budget after routing truncation")
}

fn bucket_label(unit: &split::CoarseUnit) -> Label {
    let where_ = if unit.dir_key == "(root)" { "at the repository root".into() } else { format!("under `{}/`", unit.dir_key) };
    Label {
        name: unit.dir_key.clone(),
        summary: format!("{} files {}, grouped by directory with no claimed relationships.", unit.files.len(), where_),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("codearch-lib-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_rel(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        if let Some(par) = p.parent() {
            std::fs::create_dir_all(par).unwrap();
        }
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn unresolved_pairs_and_split_fingerprint() {
        use crate::types::{FileClass, FileRecord, Language};
        let inv = inventory::Inventory {
            root: ".".into(),
            files: vec![FileRecord { id: 0, rel: "src/app.ts".into(), abs: "src/app.ts".into(), language: Language::Ts, bytes: 10, loc: 1, class: FileClass::Source }],
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        };
        let res = resolve::Resolution {
            unresolved: vec![(0, "./missing".into()), (9, "./gone".into()), (0, "./a".into())],
            ..Default::default()
        };
        assert_eq!(unresolved_pairs(&inv, &res), vec![("?".into(), "./gone".into()), ("src/app.ts".into(), "./a".into()), ("src/app.ts".into(), "./missing".into())]);
        let mut store = cache::Store::empty();
        store.files.insert("a.ts".into(), cache::StoredFile { hash: "h1".into(), ..Default::default() });
        let opts = Options::default();
        let fp1 = split_fingerprint(&store, &opts);
        assert_eq!(fp1, split_fingerprint(&store, &opts));
        let mut s2 = store.clone();
        s2.files.get_mut("a.ts").unwrap().hash = "h2".into();
        assert_ne!(fp1, split_fingerprint(&s2, &opts));
        assert_ne!(fp1, split_fingerprint(&store, &Options { budget: opts.budget + 1, ..Options::default() }));
    }

    #[test]
    fn index_only_keeps_map_cache_and_deletes_stale_routes() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tier1");
        let tmp = tmp_dir("idx-only");
        let state = tmp.join("state");
        let opts = Options { root: fixture, out: Some(tmp.join("CODEBASE.md")), codearch_dir: Some(state.clone()), ..Options::default() };
        let full = run(&opts).unwrap();
        let full_idx = std::fs::read_to_string(&full.imports_path).unwrap();
        let _ = std::fs::remove_file(tmp.join("CODEBASE.md"));
        let _ = std::fs::remove_file(state.join("index.json"));
        let split_before = cache::Store::load(&state).split_decision.map(|d| d.fingerprint);
        assert!(split_before.is_some());
        let idx = run(&Options { map: false, ..opts }).unwrap();
        assert!(!idx.map && idx.out_path.is_none() && idx.index_path.is_none());
        assert_eq!(std::fs::read_to_string(&idx.imports_path).unwrap(), full_idx);
        assert_eq!(cache::Store::load(&state).split_decision.map(|d| d.fingerprint), split_before);

        let r2 = tmp.join("stale");
        write_rel(&r2, "src/a.ts", "export const a = 1;\n");
        let s2 = tmp.join("s2");
        write_rel(&s2, "routes.md", "stale\n");
        let rep = run(&Options { root: r2, codearch_dir: Some(s2.clone()), map: false, ..Options::default() }).unwrap();
        assert!(s2.join("imports.md").is_file() && !s2.join("routes.md").exists() && rep.routes_path.is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn map_flows_contracts_budget_and_split() {
        let tmp = tmp_dir("flows-split");
        let flow_root = tmp.join("flow");
        write_rel(&flow_root, "package.json", r#"{"name":"flow-shop","dependencies":{"next":"*"}}"#);
        write_rel(&flow_root, "app/shop/page.tsx", "import { cart } from \"../../lib/cart\";\nexport default function Page() { return cart; }\n");
        write_rel(&flow_root, "lib/cart.ts", "import { money } from \"./money\";\nexport const cart = money;\n");
        write_rel(&flow_root, "lib/money.ts", "export const money = 1;\n");
        let full = run(&Options { root: flow_root.clone(), out: Some(tmp.join("f.md")), codearch_dir: Some(tmp.join("fs")), no_git: true, ..Options::default() }).unwrap();
        assert!(full.flows > 0 && !full.flows_dropped);
        let tight = run(&Options { root: flow_root, out: Some(tmp.join("t.md")), codearch_dir: Some(tmp.join("fs")), write_index: false, no_git: true, budget: full.map_tokens - 1, ..Options::default() }).unwrap();
        assert!(tight.flows_dropped && tight.map_tokens < full.map_tokens);

        let xroot = tmp.join("xlang");
        write_rel(&xroot, "frontend/api.ts", "export async function getUsers() { return fetch('/api/users'); }\n");
        write_rel(&xroot, "backend/server.py", "from flask import Flask\napp = Flask(__name__)\n@app.route('/api/users')\ndef users():\n    return []\n");
        let xrep = run(&Options { root: xroot, out: Some(tmp.join("x.md")), codearch_dir: Some(tmp.join("xs")), write_index: false, no_git: true, ..Options::default() }).unwrap();
        assert_eq!(xrep.contracts, 1);
        assert!(!std::fs::read_to_string(&xrep.imports_path).unwrap().contains(" ← "));

        let sroot = tmp.join("split");
        write_rel(&sroot, "package.json", r#"{"name":"shop"}"#);
        write_rel(&sroot, "shop/cart/index.ts", "import { pay } from '../pay/index';\nexport const cart = pay;\n");
        write_rel(&sroot, "shop/pay/index.ts", "import { cart } from '../cart/index';\nexport const pay = cart;\n");
        write_rel(&sroot, "misc/a.ts", "export const a = 1;\n");
        write_rel(&sroot, "misc/b.ts", "export const b = 2;\n");
        let flat = run(&Options { root: sroot.clone(), out: Some(tmp.join("sf.md")), codearch_dir: Some(tmp.join("sfs")), write_index: false, no_git: true, ..Options::default() }).unwrap();
        assert!(!flat.split);
        let sp_opts = Options { root: sroot.clone(), out: Some(tmp.join("s.md")), codearch_dir: Some(tmp.join("ss")), no_git: true, budget: 1, ..Options::default() };
        let sp1 = run(&sp_opts).unwrap();
        let sp2 = run(&sp_opts).unwrap();
        assert!(sp1.split && sp2.split);
        assert!(std::fs::read_to_string(sp1.out_path.as_ref().unwrap()).unwrap().contains("## Routing"));
        assert!(std::fs::read_to_string(sp1.index_path.as_ref().unwrap()).unwrap().contains("\"hierarchy\""));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
