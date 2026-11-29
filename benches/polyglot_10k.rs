use codearch::contract;
use codearch::freshness::{Freshness, State};
use codearch::git::CoChange;
use codearch::graph;
use codearch::inventory::{ExcludeStats, Inventory};
use codearch::parse::{self, FileParse, Parsers};
use codearch::profile::{PathMappings, PathScope};
use codearch::query::{self, CallersTarget};
use codearch::render;
use codearch::resolve;
use codearch::types::{FileClass, FileRecord, Language};
use criterion::{black_box, criterion_group, criterion_main, Criterion};
use rayon::prelude::*;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

const TOTAL_FILES: usize = 10_000;
const TS_FILES: usize = 6_000;
const PY_FILES: usize = 4_000;

struct SyntheticRepo {
    inv: Inventory,
    sources: Vec<String>,
    mappings: PathMappings,
}

fn build_synthetic_10k() -> SyntheticRepo {
    let mut files = Vec::with_capacity(TOTAL_FILES);
    let mut sources = Vec::with_capacity(TOTAL_FILES);

    // 6,000 TS/TSX files across 100 directories (60 files per dir, exercising >DIR_CLIQUE_MAX too)
    // plus smaller 20-file dirs for directory clique weights.
    for i in 0..TS_FILES {
        let dir_idx = i / 20;
        let in_dir = i % 20;
        let rel = format!("src/mod{dir_idx:03}/f{in_dir:02}.ts");
        let prev = if in_dir > 0 {
            format!("import {{ sym_{} }} from './f{:02}';\n", i - 1, in_dir - 1)
        } else if dir_idx > 0 {
            format!("import {{ sym_{} }} from '@/mod{:03}/f00';\n", (dir_idx - 1) * 20, dir_idx - 1)
        } else {
            String::new()
        };
        let route_call = if i % 50 == 0 {
            format!("export function callApi{i}() {{ return fetch('/api/v1/res{}/items'); }}\n", i / 50)
        } else {
            String::new()
        };
        let src = format!("{prev}export function sym_{i}(x: number) {{ return x + {i}; }}\n{route_call}");
        files.push(FileRecord {
            id: i,
            rel: rel.clone(),
            abs: PathBuf::from(&rel),
            language: Language::Ts,
            bytes: src.len() as u64,
            loc: src.lines().count(),
            class: FileClass::Source,
        });
        sources.push(src);
    }

    // 4,000 Python files across 200 packages (20 files per package, including __init__.py and routes).
    for j in 0..PY_FILES {
        let id = TS_FILES + j;
        let pkg = j / 20;
        let in_pkg = j % 20;
        let rel = if in_pkg == 0 {
            format!("backend/pkg{pkg:03}/__init__.py")
        } else {
            format!("backend/pkg{pkg:03}/m{in_pkg:02}.py")
        };
        let src = if in_pkg == 0 {
            format!("from . import m01\ndef pkg_init_{pkg}():\n    return m01\n")
        } else if in_pkg == 1 && pkg < 120 {
            format!(
                "from .m02 import helper_{}\n@app.get('/api/v1/res{pkg}/items')\ndef view_res_{pkg}():\n    return helper_{}()\n",
                id + 1,
                id + 1
            )
        } else if in_pkg > 1 {
            format!("from .m{:02} import helper_{}\ndef helper_{id}():\n    return {id}\n", in_pkg - 1, id - 1)
        } else {
            format!("def helper_{id}():\n    return {id}\n")
        };
        files.push(FileRecord {
            id,
            rel: rel.clone(),
            abs: PathBuf::from(&rel),
            language: Language::Python,
            bytes: src.len() as u64,
            loc: src.lines().count(),
            class: FileClass::Source,
        });
        sources.push(src);
    }

    let inv = Inventory {
        root: PathBuf::from("."),
        files,
        skipped: Vec::new(),
        manifests: Vec::new(),
        excluded: ExcludeStats::default(),
    };
    let mappings = PathMappings {
        base_url: Some(".".into()),
        paths: vec![("@/*".into(), vec!["src/*".into()])],
        scopes: vec![PathScope {
            dir: String::new(),
            paths: vec![("@/*".into(), vec!["src/*".into()])],
            base_url: Some(".".into()),
        }],
        ..Default::default()
    };

    SyntheticRepo { inv, sources, mappings }
}

fn parse_all_in_memory(repo: &SyntheticRepo) -> Vec<FileParse> {
    repo.inv
        .files
        .par_iter()
        .zip(repo.sources.par_iter())
        .map_init(Parsers::new, |parsers, (f, src)| {
            parse::parse_one(parsers, f.id, f.language, src)
        })
        .collect()
}

fn bench_polyglot_10k(c: &mut Criterion) {
    let repo = build_synthetic_10k();
    let parsed_once = parse_all_in_memory(&repo);
    let res_once = resolve::resolve_all(&repo.inv, &parsed_once, &repo.mappings, &[]);
    let mut parsed_stitched = parsed_once.clone();
    resolve::stitch_route_includes(&repo.inv, &mut parsed_stitched, &[]);
    let route_links = contract::route_join_with_imports(&repo.inv, &parsed_stitched, &res_once.edges);

    // Build warm query indexes (exact format produced by `codearch::run`).
    let paths: Vec<&str> = repo.inv.files.iter().map(|f| f.rel.as_str()).collect();
    let mut import_in = vec![Vec::new(); repo.inv.len()];
    for &(from, to) in &res_once.edges {
        if from < repo.inv.len() && to < repo.inv.len() && from != to {
            import_in[to].push(from);
        }
    }
    for row in &mut import_in {
        row.sort_unstable();
        row.dedup();
    }
    let imports_idx = render::import_index("synthetic-10k", &paths, &import_in, res_once.resolution_rate, res_once.unresolved.len());
    let routes_md = contract::routes_markdown(&repo.inv, &route_links);
    let reverse = query::parse_imports(&imports_idx.markdown);
    let forward = query::forward_index(&reverse);
    let routes_map = query::parse_routes(&routes_md);
    let analyzed: BTreeSet<String> = repo.inv.files.iter().map(|f| f.rel.clone()).collect();
    let fresh = Freshness {
        state: State::Fresh,
        index_age_minutes: Some(0),
        changed_count: 0,
        changed: Vec::new(),
        refreshed: false,
        refresh_error: None,
    };

    let mut cold = c.benchmark_group("cold_10k");
    cold.sample_size(20);
    cold.measurement_time(Duration::from_secs(6));

    cold.bench_function("parse_resolve_graph", |b| {
        b.iter(|| {
            let mut parsed = parse_all_in_memory(&repo);
            let res = resolve::resolve_all(&repo.inv, &parsed, &repo.mappings, &[]);
            resolve::stitch_route_includes(&repo.inv, &mut parsed, &[]);
            let g = graph::build(&repo.inv, &res, &CoChange::default(), &[]);
            black_box((res.edges.len(), g.edge_count()))
        });
    });

    cold.bench_function("resolve_and_graph", |b| {
        b.iter(|| {
            let res = resolve::resolve_all(&repo.inv, &parsed_once, &repo.mappings, &[]);
            let g = graph::build(&repo.inv, &res, &CoChange::default(), &[]);
            black_box((res.edges.len(), g.edge_count()))
        });
    });

    cold.finish();

    let mut warm = c.benchmark_group("warm_query_10k");
    warm.sample_size(100);
    warm.measurement_time(Duration::from_secs(3));

    warm.bench_function("importers_transitive", |b| {
        b.iter(|| {
            let out = query::answer_importers(
                &reverse,
                &analyzed,
                "src/mod000/f00.ts",
                Some(3),
                fresh.clone(),
            );
            black_box(out.json.len())
        });
    });

    warm.bench_function("deps_forward_cached", |b| {
        b.iter(|| {
            let out = query::answer_deps(
                &reverse,
                Some(&forward),
                &analyzed,
                "src/mod050/f10.ts",
                fresh.clone(),
            );
            black_box(out.json.len())
        });
    });

    warm.bench_function("callers_by_path", |b| {
        b.iter(|| {
            let out = query::answer_callers(
                &routes_map,
                Some(&reverse),
                CallersTarget::Path("/api/v1/res10/items"),
                fresh.clone(),
            );
            black_box(out.json.len())
        });
    });

    warm.finish();
}

criterion_group!(benches, bench_polyglot_10k);
criterion_main!(benches);
