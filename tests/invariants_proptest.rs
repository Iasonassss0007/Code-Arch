use codearch::cluster;
use codearch::confidence::{self, Band};
use codearch::contract::{self, RouteLink};
use codearch::freshness::{self, Freshness, State};
use codearch::git::CoChange;
use codearch::graph::{
    self, W_COCHANGE, W_CONTRACT, W_CONTRACT_SEMANTIC, W_DIRECTORY, W_IMPORT,
};
use codearch::inventory::{ExcludeStats, Inventory};
use codearch::parse::{self, FileParse, Parsers, Route, RouteInclude};
use codearch::profile::PathMappings;
use codearch::query::{self, RouteEntry};
use codearch::render;
use codearch::resolve::{self, Resolution};
use codearch::split;
use codearch::types::{FileClass, FileId, FileRecord, Language, RawRef, Symbol, SymbolKind};
use proptest::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

fn make_inventory(entries: &[(String, Language, FileClass)]) -> Inventory {
    Inventory {
        root: PathBuf::from("."),
        files: entries
            .iter()
            .enumerate()
            .map(|(id, (rel, language, class))| FileRecord {
                id,
                rel: rel.clone(),
                abs: PathBuf::from(rel),
                language: *language,
                bytes: 100,
                loc: 10,
                class: *class,
            })
            .collect(),
        skipped: Vec::new(),
        manifests: Vec::new(),
        excluded: ExcludeStats::default(),
    }
}

fn arb_language() -> impl Strategy<Value = Language> {
    prop_oneof![
        Just(Language::Ts),
        Just(Language::Tsx),
        Just(Language::Js),
        Just(Language::Jsx),
        Just(Language::Python),
    ]
}

fn arb_file_class() -> impl Strategy<Value = FileClass> {
    prop_oneof![
        3 => Just(FileClass::Source),
        1 => Just(FileClass::Test),
    ]
}

fn arb_specifier() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just("?".to_string()),
        Just("?raw".to_string()),
        Just("./".to_string()),
        Just(".".to_string()),
        Just("..".to_string()),
        Just("...".to_string()),
        Just("../../../../etc/passwd".to_string()),
        Just("@/missing".to_string()),
        Just("@scope/pkg/sub".to_string()),
        Just("#internal".to_string()),
        Just("django-include:a.urls".to_string()),
        Just("django-include:".to_string()),
        Just("__future__".to_string()),
        Just("react".to_string()),
        Just("node:fs/promises".to_string()),
        "[a-zA-Z0-9_./@#~?:-]{0,24}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    /// Invariants for `resolve::resolve_all`:
    /// - Never panics on arbitrary polyglot inventories and malformed specifiers.
    /// - `resolution_rate` is finite and in `[0.0, 1.0]`.
    /// - `edges` are strictly sorted, deduplicated, in-bounds, and have no self-loops.
    /// - No empty package name `""` ever enters `externals` or `file_externals`.
    /// - Empty / query-only specifiers (`""`, `"?raw"`) never resolve to root `index.ts`.
    #[test]
    fn prop_resolve_all_invariants(
        n in 1usize..10,
        langs in prop::collection::vec(arb_language(), 1..10),
        spec_lists in prop::collection::vec(prop::collection::vec(arb_specifier(), 0..8), 1..10),
        use_base_url in any::<bool>(),
    ) {
        let count = n.min(langs.len()).min(spec_lists.len());
        let mut entries = Vec::with_capacity(count);
        for (i, &lang) in langs.iter().enumerate().take(count) {
            let rel = if i == 0 && !lang.is_python() {
                "index.ts".to_string()
            } else if lang.is_python() {
                format!("pkg/m{i}.py")
            } else {
                format!("src/f{i}.ts")
            };
            entries.push((rel, lang, FileClass::Source));
        }
        let inv = make_inventory(&entries);

        let parsed: Vec<FileParse> = (0..count)
            .map(|file| FileParse {
                file,
                refs: spec_lists[file]
                    .iter()
                    .map(|s| RawRef { specifier: s.clone(), line: 1 })
                    .collect(),
                ..Default::default()
            })
            .collect();

        let mappings = PathMappings {
            base_url: use_base_url.then(|| ".".to_string()),
            ..Default::default()
        };

        let res = resolve::resolve_all(&inv, &parsed, &mappings, &[]);

        prop_assert!(res.resolution_rate.is_finite());
        prop_assert!((0.0..=1.0).contains(&res.resolution_rate));

        // Edges sorted, deduplicated, in-bounds, no self-loops.
        for &(from, to) in &res.edges {
            prop_assert!(from < count && to < count);
            prop_assert_ne!(from, to);
        }
        for w in res.edges.windows(2) {
            prop_assert!(w[0] < w[1], "edges not strictly sorted/deduped: {:?}", res.edges);
        }

        // No empty external package names.
        prop_assert!(
            !res.externals.contains_key(""),
            "empty package name leaked into externals: {:?}",
            res.externals
        );
        for exts in &res.file_externals {
            prop_assert!(
                !exts.iter().any(|e| e.is_empty()),
                "empty package name leaked into file_externals: {:?}",
                exts
            );
        }
    }

    /// Empty or query-only TS specifier must never resolve to root `index.ts` even with `baseUrl: "."`.
    #[test]
    fn prop_empty_or_query_only_ts_spec_never_hits_root_index(
        query_part in "[a-zA-Z0-9=&_-]{0,12}",
        has_q in any::<bool>(),
    ) {
        let spec = if has_q {
            format!("?{query_part}")
        } else {
            String::new()
        };
        let inv = make_inventory(&[
            ("index.ts".into(), Language::Ts, FileClass::Source),
            ("src/app.ts".into(), Language::Ts, FileClass::Source),
        ]);
        let parsed = vec![FileParse {
            file: 1,
            refs: vec![RawRef { specifier: spec, line: 1 }],
            ..Default::default()
        }];
        let mappings = PathMappings {
            base_url: Some(".".into()),
            ..Default::default()
        };
        let res = resolve::resolve_all(&inv, &parsed, &mappings, &[]);
        prop_assert!(res.edges.is_empty(), "empty/query-only spec resolved to edge: {:?}", res.edges);
    }

    /// Invariants for `resolve::stitch_route_includes` under arbitrary cyclic Django `include()` graphs:
    /// - Never panics or blows up exponentially on 2-node or N-node cycles.
    /// - No stitched route ever repeats a prefix cycle indefinitely (every route's segment
    ///   count is bounded by the number of files in a simple path: `<= n + 1` here since each
    ///   include/route has 1 segment).
    #[test]
    fn prop_stitch_route_includes_handles_arbitrary_cycles(
        n in 2usize..7,
        inc_edges in prop::collection::vec((0usize..7, 0usize..7), 1..14),
    ) {
        let entries: Vec<(String, Language, FileClass)> = (0..n)
            .map(|i| (format!("p{i}/urls.py"), Language::Python, FileClass::Source))
            .collect();
        let inv = make_inventory(&entries);

        let mut parsed: Vec<FileParse> = (0..n)
            .map(|i| FileParse {
                file: i,
                routes: vec![Route {
                    segments: vec![format!("leaf{i}")],
                    view: format!("View{i}"),
                    method: None,
                    shape: vec![format!("leaf{i}")],
                    open: false,
                }],
                ..Default::default()
            })
            .collect();

        for (from, to) in inc_edges {
            let f = from % n;
            let t = to % n;
            parsed[f].includes.push(RouteInclude {
                prefix: vec![format!("inc{f}_{t}")],
                module: format!("p{t}.urls"),
                external: false,
            });
        }

        resolve::stitch_route_includes(&inv, &mut parsed, &[]);

        // Simple paths over `n` files can visit at most `n` files, so at most `n - 1` include hops
        // plus 1 leaf segment = `n` segments total!
        for p in &parsed {
            for r in &p.routes {
                prop_assert!(
                    r.segments.len() <= n,
                    "cyclic route expansion detected in file {}: {:?}",
                    p.file,
                    r
                );
            }
            // No duplicate routes within a file.
            let unique: HashSet<(Vec<String>, String)> = p
                .routes
                .iter()
                .map(|r| (r.segments.clone(), r.view.clone()))
                .collect();
            prop_assert_eq!(unique.len(), p.routes.len(), "duplicate routes in file {}", p.file);
        }
    }

    /// Invariants for `graph::build_with_semantic`:
    /// - Symmetry, strict ordering, uniqueness, no self-loops, finite positive weights.
    /// - `out_edges` and `in_edges` are exact transposes, sorted, deduplicated, no self-loops.
    /// - `total_weight() ≈ sum(degree(i)) / 2.0`, `edge_count() == sum(adj[i].len()) / 2`.
    /// - `cochange` and `contracts` are sorted, deduplicated, with `a < b < n`.
    /// - Negative, zero, NaN, or infinite co-change weights never poison the graph.
    #[test]
    fn prop_graph_build_invariants(
        n in 0usize..12,
        import_edges in prop::collection::vec((0usize..15, 0usize..15), 0..25),
        url_contracts in prop::collection::vec((0usize..15, 0usize..15), 0..15),
        sem_contracts in prop::collection::vec((0usize..15, 0usize..15), 0..15),
        cc_pairs in prop::collection::vec(
            (
                (0usize..15, 0usize..15),
                prop_oneof![
                    4 => 0.01f64..=1.0f64,
                    1 => Just(0.0),
                    1 => Just(-0.5),
                    1 => Just(f64::NAN),
                    1 => Just(f64::INFINITY),
                ],
            ),
            0..15,
        ),
    ) {
        let entries: Vec<(String, Language, FileClass)> = (0..n)
            .map(|i| (format!("d{}/f{i}.ts", i % 3), Language::Ts, FileClass::Source))
            .collect();
        let inv = make_inventory(&entries);

        let res = Resolution {
            edges: import_edges,
            ..Default::default()
        };

        let cc = CoChange {
            pairs: cc_pairs,
            churn: vec![1; n],
            commits_read: 1,
        };

        let g = graph::build_with_semantic(&inv, &res, &cc, &url_contracts, &sem_contracts);

        prop_assert_eq!(g.n, n);
        prop_assert_eq!(g.adj.len(), n);
        prop_assert_eq!(g.out_edges.len(), n);
        prop_assert_eq!(g.in_edges.len(), n);

        // Undirected adjacency invariants.
        let mut adj_map: HashMap<(usize, usize), f64> = HashMap::new();
        for (i, row) in g.adj.iter().enumerate() {
            for &(j, w) in row {
                prop_assert!(j < n && i != j);
                prop_assert!(w.is_finite() && w > 0.0, "bad weight {w} on ({i}, {j})");
                adj_map.insert((i, j), w);
            }
            for win in row.windows(2) {
                prop_assert!(win[0].0 < win[1].0, "adj[{i}] not strictly sorted: {row:?}");
            }
        }
        for (&(i, j), &w) in &adj_map {
            let rev = adj_map.get(&(j, i)).copied();
            prop_assert!(rev.is_some(), "adj not symmetric for ({i}, {j})");
            prop_assert!((rev.unwrap() - w).abs() < 1e-12);
        }

        // total_weight and edge_count consistency.
        let deg_sum: f64 = (0..n).map(|i| g.degree(i)).sum();
        prop_assert!((g.total_weight() - deg_sum / 2.0).abs() < 1e-9);
        let deg_cnt: usize = g.adj.iter().map(|r| r.len()).sum();
        prop_assert_eq!(deg_cnt % 2, 0);
        prop_assert_eq!(g.edge_count(), deg_cnt / 2);

        // Directed edge transpose & sorted/deduped invariants.
        for i in 0..n {
            prop_assert_eq!(g.fan_in(i), g.in_edges[i].len());
            for &j in &g.out_edges[i] {
                prop_assert!(j < n && i != j);
                prop_assert!(g.in_edges[j].contains(&i));
            }
            for &j in &g.in_edges[i] {
                prop_assert!(j < n && i != j);
                prop_assert!(g.out_edges[j].contains(&i));
            }
            for win in g.out_edges[i].windows(2) {
                prop_assert!(win[0] < win[1]);
            }
            for win in g.in_edges[i].windows(2) {
                prop_assert!(win[0] < win[1]);
            }
        }

        // `cochange` and `contracts` sorted, deduplicated, canonical `(low, high)` with `low < high < n`.
        for &(a, b) in &g.cochange {
            prop_assert!(a < b && b < n, "bad cochange pair ({a}, {b})");
        }
        for win in g.cochange.windows(2) {
            prop_assert!(win[0] < win[1], "cochange not sorted/deduped: {:?}", g.cochange);
        }
        for &(a, b) in &g.contracts {
            prop_assert!(a < b && b < n, "bad contract pair ({a}, {b})");
            prop_assert!(g.out_edges[a].contains(&b) && g.out_edges[b].contains(&a));
        }
        for win in g.contracts.windows(2) {
            prop_assert!(win[0] < win[1], "contracts not sorted/deduped: {:?}", g.contracts);
        }
    }

    /// Directory clique cap invariant: `2..=30` files in one dir get `W_DIRECTORY`, `> 30` get none.
    #[test]
    fn prop_graph_directory_clique_cap(k in 0usize..36) {
        let entries: Vec<(String, Language, FileClass)> = (0..k)
            .map(|i| (format!("same/f{i}.ts"), Language::Ts, FileClass::Source))
            .collect();
        let inv = make_inventory(&entries);
        let g = graph::build(&inv, &Resolution::default(), &CoChange::default(), &[]);
        if (2..=30).contains(&k) {
            prop_assert_eq!(g.edge_count(), k * (k - 1) / 2);
            let expected_weight = (k * (k - 1) / 2) as f64 * W_DIRECTORY;
            prop_assert!((g.total_weight() - expected_weight).abs() < 1e-9);
        } else {
            prop_assert_eq!(g.edge_count(), 0);
            prop_assert_eq!(g.total_weight(), 0.0);
        }
    }

    /// Weight fusion additivity invariant for distinct signals on the same pair.
    #[test]
    fn prop_graph_weight_fusion_additivity(
        has_imp_ab in any::<bool>(),
        has_imp_ba in any::<bool>(),
        has_url in any::<bool>(),
        has_sem in any::<bool>(),
        cc_w in prop::option::of(0.05f64..=1.0f64),
        same_dir in any::<bool>(),
    ) {
        let entries = if same_dir {
            vec![
                ("d/a.ts".into(), Language::Ts, FileClass::Source),
                ("d/b.py".into(), Language::Python, FileClass::Source),
            ]
        } else {
            vec![
                ("d1/a.ts".into(), Language::Ts, FileClass::Source),
                ("d2/b.py".into(), Language::Python, FileClass::Source),
            ]
        };
        let inv = make_inventory(&entries);
        let mut res = Resolution::default();
        if has_imp_ab {
            res.edges.push((0, 1));
        }
        if has_imp_ba {
            res.edges.push((1, 0));
        }
        let cc = match cc_w {
            Some(w) => CoChange {
                pairs: vec![((0, 1), w)],
                churn: vec![1, 1],
                commits_read: 1,
            },
            None => CoChange::default(),
        };
        let url = if has_url { vec![(0, 1)] } else { vec![] };
        let sem = if has_sem { vec![(0, 1)] } else { vec![] };
        let g = graph::build_with_semantic(&inv, &res, &cc, &url, &sem);

        let mut expected = 0.0;
        if has_imp_ab {
            expected += W_IMPORT;
        }
        if has_imp_ba {
            expected += W_IMPORT;
        }
        if has_url {
            expected += W_CONTRACT;
        }
        if has_sem {
            expected += W_CONTRACT_SEMANTIC;
        }
        if let Some(w) = cc_w {
            expected += W_COCHANGE * w;
        }
        if same_dir {
            expected += W_DIRECTORY;
        }
        prop_assert!((g.total_weight() - expected).abs() < 1e-9);
    }

    /// Confidence scoring invariants: bounds `[0.0, 1.0]`, band alignment, monotonicity,
    /// global weighting bounds.
    #[test]
    fn prop_confidence_bounds_and_monotonicity(
        n in 1usize..10,
        edges in prop::collection::vec((0usize..10, 0usize..10), 0..15),
        unresolved_from in prop::collection::vec(0usize..10, 0..10),
        cc_pairs in prop::collection::vec((0usize..10, 0usize..10), 0..10),
        stab in prop::collection::vec(0.0f64..=1.0f64, 1..10),
        res_rate in 0.0f64..=1.0f64,
        has_cochange in any::<bool>(),
    ) {
        let count = n.min(stab.len());
        let entries: Vec<(String, Language, FileClass)> = (0..count)
            .map(|i| (format!("d{i}/f{i}.ts"), Language::Ts, FileClass::Source))
            .collect();
        let inv = make_inventory(&entries);

        let mut res = Resolution {
            resolution_rate: res_rate,
            ..Default::default()
        };
        for (a, b) in edges {
            let u = a % count;
            let v = b % count;
            if u != v && !res.edges.contains(&(u, v)) {
                res.edges.push((u, v));
            }
        }
        for u in unresolved_from {
            res.unresolved.push((u % count, "./missing".into()));
        }

        let cc = CoChange {
            pairs: cc_pairs
                .into_iter()
                .filter_map(|(a, b)| {
                    let u = a % count;
                    let v = b % count;
                    (u != v).then_some(((u, v), 0.5))
                })
                .collect(),
            churn: vec![1; count],
            commits_read: 1,
        };
        let g = graph::build(&inv, &res, &cc, &[]);

        let files: Vec<FileId> = (0..count).collect();
        let c = confidence::for_cluster(&files, &res, &g, &stab[..count], has_cochange);

        prop_assert!(c.score.is_finite() && (0.0..=1.000001).contains(&c.score));
        prop_assert!(c.resolution.is_finite() && (0.0..=1.000001).contains(&c.resolution));
        prop_assert!(c.stability.is_finite() && (0.0..=1.000001).contains(&c.stability));
        if !has_cochange {
            prop_assert_eq!(c.agreement, None);
        } else if let Some(a) = c.agreement {
            prop_assert!(a.is_finite() && (0.0..=1.000001).contains(&a));
        }

        // Band consistency.
        match c.band() {
            Band::High => prop_assert!(c.score >= confidence::HIGH),
            Band::Medium => prop_assert!(c.score >= confidence::MEDIUM && c.score < confidence::HIGH),
            Band::Low => prop_assert!(c.score < confidence::MEDIUM),
        }

        // Monotonicity in stability: bumping every file's stability to 1.0 must not decrease score.
        let max_stab = vec![1.0; count];
        let c_hi = confidence::for_cluster(&files, &res, &g, &max_stab, has_cochange);
        prop_assert!(c_hi.score + 1e-12 >= c.score);

        // Global confidence lies within [min, max] of component scores.
        let global = confidence::global(&[c, c_hi], &[count, count]);
        prop_assert!(global + 1e-12 >= c.score.min(c_hi.score));
        prop_assert!(global <= c.score.max(c_hi.score) + 1e-12);
    }

    /// Cross-language `contract::join` and `contract::semantic_join` invariants:
    /// - Strictly cross-ecosystem (`is_python(i) != is_python(j)`), `i < j`, sorted, deduplicated.
    /// - `semantic_join` is strictly disjoint from `join`.
    /// - Both are invariant to permutation of `parsed` AND work when `parsed` is a sparse subset
    ///   (non-contiguous `FileId`s, not matching slice indices!).
    #[test]
    fn prop_contract_joins_cross_ecosystem_disjoint_and_order_independent(
        n in 2usize..10,
        langs in prop::collection::vec(arb_language(), 2..10),
        url_idx in prop::collection::vec(prop::collection::vec(0usize..3, 0..3), 2..10),
        sym_specs in prop::collection::vec(
            prop::collection::vec((0usize..5, any::<bool>()), 0..4),
            2..10,
        ),
        drop_first in any::<bool>(),
    ) {
        let count = n.min(langs.len()).min(url_idx.len()).min(sym_specs.len());
        let entries: Vec<(String, Language, FileClass)> = (0..count)
            .map(|i| {
                let ext = if langs[i].is_python() { "py" } else { "ts" };
                (format!("f{i}.{ext}"), langs[i], FileClass::Source)
            })
            .collect();
        let inv = make_inventory(&entries);

        let url_pool = ["api/orders", "api/users", "api/invoices"];
        let sym_pool_ts = ["syncCart", "chargeOrder", "exportAudit", "run", "ab"];
        let sym_pool_py = ["sync_cart", "charge_order", "export_audit", "run", "ab"];

        let mut parsed: Vec<FileParse> = (0..count)
            .map(|file| {
                let is_py = langs[file].is_python();
                FileParse {
                    file,
                    urls: url_idx[file].iter().map(|&u| url_pool[u].to_string()).collect(),
                    symbols: sym_specs[file]
                        .iter()
                        .map(|&(s, exp)| Symbol {
                            name: if is_py { sym_pool_py[s] } else { sym_pool_ts[s] }.to_string(),
                            kind: SymbolKind::Function,
                            exported: exp,
                            line: 1,
                        })
                        .collect(),
                    ..Default::default()
                }
            })
            .collect();

        // Optionally drop file 0 from `parsed` so slice index != `p.file`!
        if drop_first && parsed.len() > 2 {
            parsed.remove(0);
        }

        let urls = contract::join(&inv, &parsed);
        let sems = contract::semantic_join(&inv, &parsed);

        // Verify permutation invariance by reversing `parsed`.
        let mut reversed = parsed.clone();
        reversed.reverse();
        prop_assert_eq!(&urls, &contract::join(&inv, &reversed));
        prop_assert_eq!(&sems, &contract::semantic_join(&inv, &reversed));

        let url_set: HashSet<(FileId, FileId)> = urls.iter().copied().collect();
        for &(i, j) in &urls {
            prop_assert!(i < j && j < count);
            prop_assert_ne!(inv.get(i).language.is_python(), inv.get(j).language.is_python());
        }
        for win in urls.windows(2) {
            prop_assert!(win[0] < win[1]);
        }

        for &(i, j) in &sems {
            prop_assert!(i < j && j < count);
            prop_assert_ne!(inv.get(i).language.is_python(), inv.get(j).language.is_python());
            prop_assert!(!url_set.contains(&(i, j)), "semantic_join duplicated url pair ({i}, {j})");
        }
        for win in sems.windows(2) {
            prop_assert!(win[0] < win[1]);
        }
    }

    /// `contract::route_join_with_imports` invariants:
    /// - Terminates on arbitrary `extends` cycles.
    /// - Output sorted by `(view_file, view)` with unique keys.
    /// - `view_file` is always Python; every caller is non-test non-Python.
    /// - Duplicate definitions of a view/class within the SAME file do not break resolution.
    #[test]
    fn prop_route_join_cycles_and_same_file_dups(
        ts_count in 2usize..7,
        extends_edges in prop::collection::vec((0usize..7, 0usize..7), 0..10),
        http_flags in prop::collection::vec(any::<bool>(), 2..7),
        classes in prop::collection::vec(arb_file_class(), 2..7),
        dup_view_in_same_file in any::<bool>(),
    ) {
        let tc = ts_count.min(http_flags.len()).min(classes.len());
        let mut entries = vec![
            ("backend/urls.py".into(), Language::Python, FileClass::Source),
            ("backend/views.py".into(), Language::Python, FileClass::Source),
        ];
        for (i, &class) in classes.iter().enumerate().take(tc) {
            entries.push((format!("ui/svc{i}.ts"), Language::Ts, class));
        }
        let inv = make_inventory(&entries);

        let mut view_syms = vec![Symbol {
            name: "ItemView".into(),
            kind: SymbolKind::Class,
            exported: false,
            line: 1,
        }];
        if dup_view_in_same_file {
            // Simulate conditional/overloaded definition in the same Python file.
            view_syms.push(Symbol {
                name: "ItemView".into(),
                kind: SymbolKind::Class,
                exported: false,
                line: 10,
            });
        }

        let mut parsed = vec![
            FileParse {
                file: 0,
                routes: vec![Route {
                    segments: vec!["api".into(), "items".into()],
                    view: "ItemView".into(),
                    method: None,
                    shape: vec!["api".into(), "items".into()],
                    open: false,
                }],
                ..Default::default()
            },
            FileParse {
                file: 1,
                symbols: view_syms,
                ..Default::default()
            },
        ];

        for (i, &http) in http_flags.iter().enumerate().take(tc) {
            let file_id = 2 + i;
            let mut ext = Vec::new();
            for &(from, to) in &extends_edges {
                if from % tc == i {
                    ext.push(format!("Svc{}", to % tc));
                }
            }
            parsed.push(FileParse {
                file: file_id,
                symbols: vec![Symbol {
                    name: format!("Svc{i}"),
                    kind: SymbolKind::Class,
                    exported: true,
                    line: 1,
                }],
                http,
                extends: ext,
                url_segments: vec!["api".into(), "items".into()],
                url_segment_seqs: vec![vec!["api".into(), "items".into()]],
                ..Default::default()
            });
        }

        let links = contract::route_join_with_imports(&inv, &parsed, &[]);

        for win in links.windows(2) {
            prop_assert!((win[0].view_file, &win[0].view) < (win[1].view_file, &win[1].view));
        }
        for l in &links {
            prop_assert!(inv.get(l.view_file).language.is_python());
            prop_assert!(!l.routes.is_empty());
            for &c in &l.callers {
                let f = inv.get(c);
                prop_assert!(!f.language.is_python());
                prop_assert_ne!(f.class, FileClass::Test);
            }
            for win in l.callers.windows(2) {
                prop_assert!(win[0] < win[1]);
            }
            for win in l.routes.windows(2) {
                prop_assert!(win[0] < win[1]);
            }
        }

        // Backend routes are always retained even with 0 callers, including when defined
        // twice in the same Python file; callers appear iff a non-test TS file sends HTTP.
        prop_assert_eq!(links.len(), 1, "expected ItemView link even with 0 callers or same-file dup");
        prop_assert_eq!(links[0].view_file, 1);
        let any_direct_http = (0..tc).any(|i| http_flags[i] && classes[i] != FileClass::Test);
        if any_direct_http {
            prop_assert!(!links[0].callers.is_empty());
        } else {
            prop_assert!(links[0].callers.is_empty());
        }
        let parsed_md = query::parse_routes(&contract::routes_markdown(&inv, &links));
        prop_assert_eq!(parsed_md.get("ItemView").map(Vec::len), Some(1));
    }

    /// `query::importers` BFS invariants on arbitrary cyclic reverse-import graphs:
    /// - Always terminates.
    /// - Target itself is never listed.
    /// - Results are sorted by `(depth, path)`, with unique paths and `1 <= depth <= max_depth`.
    #[test]
    fn prop_query_importers_terminates_and_orders_on_cycles(
        n in 1usize..8,
        edges in prop::collection::vec((0usize..8, 0usize..8), 0..20),
        target_idx in 0usize..8,
        max_depth in prop::option::of(1usize..5),
    ) {
        let names: Vec<String> = (0..n).map(|i| format!("f{i}.ts")).collect();
        let mut index: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (a, b) in edges {
            index
                .entry(names[a % n].clone())
                .or_default()
                .push(names[b % n].clone());
        }
        let target = &names[target_idx % n];
        let hits = query::importers(&index, target, max_depth);

        let mut seen = HashSet::new();
        for (path, depth) in &hits {
            prop_assert_ne!(path, target);
            prop_assert!(*depth >= 1);
            if let Some(m) = max_depth {
                prop_assert!(*depth <= m);
            }
            prop_assert!(seen.insert(path.clone()), "duplicate importer {path}");
        }
        for win in hits.windows(2) {
            prop_assert!((win[0].1, &win[0].0) < (win[1].1, &win[1].0));
        }
    }

    /// `Freshness::to_json` and `Freshness::summary_line` invariants.
    #[test]
    fn prop_freshness_json_and_summary_invariants(
        state_idx in 0u8..3,
        age in prop::option::of(0u64..10_000),
        changed_count in 0usize..20,
        refreshed in any::<bool>(),
        err in prop::option::of("[a-z ]{1,20}"),
    ) {
        let state = match state_idx {
            0 => State::Fresh,
            1 => State::Stale,
            _ => State::Unknown,
        };
        let count = match state {
            State::Fresh | State::Unknown => 0,
            State::Stale => changed_count.max(1),
        };
        let changed: Vec<String> = (0..count.min(5)).map(|i| format!("src/f{i}.ts")).collect();
        let f = Freshness {
            state,
            index_age_minutes: age,
            changed_count: count,
            changed,
            refreshed,
            refresh_error: err.clone(),
        };

        let j = f.to_json();
        prop_assert_eq!(j["state"].as_str(), Some(state.as_str()));
        prop_assert_eq!(j["changed_count"].as_u64(), Some(count as u64));
        prop_assert_eq!(j.get("index_age_minutes").is_some(), age.is_some());
        prop_assert_eq!(j.get("refreshed").is_some(), refreshed);
        prop_assert_eq!(j.get("refresh_error").is_some(), err.is_some());

        let line = f.summary_line();
        prop_assert!(line.starts_with("index: "));
        if state != State::Fresh {
            prop_assert!(line.contains("run codearch"));
        }
        if let Some(e) = &err {
            prop_assert!(line.contains(e.as_str()));
        }
    }
}

#[test]
fn freshness_readonly_never_writes_and_missing_imports_is_not_fresh() {
    let tmp = std::env::temp_dir().join(format!("codearch-prop-fresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    let dir = tmp.join("state");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/a.ts"), "export const a = 1;\n").unwrap();

    // Read-only resolve must never create `dir`.
    let ro = freshness::resolve(&repo, &dir, false);
    assert_eq!(ro.state, State::Unknown);
    assert!(!dir.exists());

    // Build index.
    let built = freshness::resolve(&repo, &dir, true);
    assert_eq!(built.state, State::Fresh);
    assert!(built.refreshed);

    // Delete `imports.md` while leaving `cache/manifest.json` intact.
    std::fs::remove_file(dir.join("imports.md")).unwrap();
    let after_del = freshness::check(&repo, &dir);
    assert_ne!(
        after_del.state,
        State::Fresh,
        "cache without imports.md must not report Fresh"
    );

    // `resolve(..., true)` must rebuild `imports.md` and return Fresh.
    let recovered = freshness::resolve(&repo, &dir, true);
    assert_eq!(recovered.state, State::Fresh);
    assert!(recovered.refreshed);
    assert!(dir.join("imports.md").is_file());

    let _ = std::fs::remove_dir_all(&tmp);
}

fn arb_ts_fast_line() -> impl Strategy<Value = String> {
    prop_oneof![
        // Clean imports & re-export barrels (fast-path candidates)
        Just("import { alpha, beta } from './mod_a';".to_string()),
        Just("import React from 'react';".to_string()),
        Just("import './polyfill';".to_string()),
        Just("import * as util from '@/lib/util';".to_string()),
        Just("export { alpha, beta } from './mod_a';".to_string()),
        Just("export * from './barrel';".to_string()),
        Just("export { default as Widget } from './widget';".to_string()),
        Just("export * as ns from './ns';".to_string()),
        // Clean functions & consts with routes/fetch
        Just("export function loadUsers() { return fetch('/api/v1/users'); }".to_string()),
        Just("export async function createOrder() { return fetch('/api/v1/orders'); }".to_string()),
        Just("function helper(x: number) { return x + 1; }".to_string()),
        Just("export const API_BASE = '/api/v1/items';".to_string()),
        Just("export const x = 1;".to_string()),
        Just("export function f() { return 1; }".to_string()),
        // String literals containing `import` / `from`
        Just("export const msg = \"import foo from './evil'\";".to_string()),
        Just("export const note = 'export { a } from \"./fake\"';".to_string()),
        Just("export function describe() { return \"from './not-a-dep'\"; }".to_string()),
        Just("export const tricky = \"hello\" + ' from \"./other\"';".to_string()),
    ]
}

fn arb_ts_adversarial_line() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("export { localOnly };".to_string()),
        // Inline /* */ block comments
        Just("/* inline */ import { a } from './commented';".to_string()),
        Just("import /* mid */ { a } from './commented';".to_string()),
        Just("export /* inline */ const commented = 1;".to_string()),
        Just("export function withComment(/* x */) { return fetch('/api/v1/c'); }".to_string()),
        // Tricky / multi-statement / nested / invalid TS lines
        Just("import './a'; import './b';".to_string()),
        Just("export function outer() { const innerVal = 1; return innerVal; }".to_string()),
        Just("export const run = () => { const innerFn = 2; return innerFn; };".to_string()),
        Just("export const { a, b } = obj;".to_string()),
        Just("export const a = 1, b = 2;".to_string()),
        Just("import type { User } from './types';".to_string()),
        Just("export default function main() { return 0; }".to_string()),
        Just("export const broken = ;".to_string()),
        Just("import from './missing';".to_string()),
        Just("export function () { return 1; }".to_string()),
        Just("export const call = foo('/api/v1/a', '/api/v1/b');".to_string()),
        Just("app.post('/api/users', (req, res) => res.json({}));".to_string()),
        Just("app.use('/api/v1', usersRouter);".to_string()),
        Just("export const badStr = \"unterminated".to_string()),
    ]
}

fn arb_ts_line() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => arb_ts_fast_line(),
        1 => arb_ts_adversarial_line(),
    ]
}

fn arb_py_fast_block() -> impl Strategy<Value = String> {
    prop_oneof![
        // Clean imports (fast-path candidates)
        Just("import os".to_string()),
        Just("import os, sys".to_string()),
        Just("import pkg.sub as sub".to_string()),
        Just("from pkg.sub import alpha, beta".to_string()),
        Just("from . import sibling".to_string()),
        Just("from ..core import service as svc".to_string()),
        Just("from __future__ import annotations".to_string()),
        Just("from pkg import *".to_string()),
        // Decorators & routes
        Just("@app.get('/api/v1/users')\ndef list_users():\n    return []".to_string()),
        Just("@app.post(\"/api/v1/orders\")\nasync def create_order():\n    return {}".to_string()),
        Just("@app.route('/api/v1/health')\n@app.get('/api/v1/ping')\ndef health_check():\n    return 'ok'".to_string()),
        Just("@other.tag('/not/a/route')\ndef tagged_fn():\n    return 1".to_string()),
        // String literals containing `import` / `from` inside functions
        Just("def literal_fn():\n    return \"from a import b\"".to_string()),
        Just("def __init__(self):\n    pass".to_string()),
        Just("def fn():\n    return 1".to_string()),
    ]
}

fn arb_py_adversarial_block() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("@custom_decorator\ndef plain_handler():\n    pass".to_string()),
        Just("@app.get('/api/v1/items', tags=['items'])\ndef list_items():\n    return []".to_string()),
        Just("@app.get('/orphan/route')".to_string()),
        // Triple-quoted docstrings containing imports/decorators
        Just("\"\"\"Module doc\nimport fake_mod\nfrom fake_pkg import fake_sym\n\"\"\"".to_string()),
        Just("'''\n@app.get('/fake/route')\ndef fake_handler():\n    pass\n'''".to_string()),
        Just("def documented():\n    \"\"\"from fake import x\"\"\"\n    return 1".to_string()),
        // Top-level string literals containing `import` / `from`
        Just("MSG = \"import fake_mod\"".to_string()),
        Just("TEXT = 'from pkg import fake'".to_string()),
        Just("def default_arg(s='from a import b'):\n    return s".to_string()),
        Just("def multi_stmt():\n    x = 1\n    return x".to_string()),
        Just("def nested():\n    def inner_fn():\n        return 1\n    return inner_fn".to_string()),
        Just("from import broken".to_string()),
        Just("import a as b as c".to_string()),
        Just("def bad_sig(a, b)".to_string()),
        Just("from pkg import a, ".to_string()),
        Just("from pkg import (a, b)".to_string()),
    ]
}

fn arb_py_block() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => arb_py_fast_block(),
        1 => arb_py_adversarial_block(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    /// Differential property test: whenever `try_fast_parse` returns `Some(fast)`
    /// for any generated TypeScript, JavaScript, or Python source (including inline
    /// `/* */` block comments, Python triple-quoted docstrings, string literals
    /// containing `import`/`from`, re-export barrels, decorators, and mixed
    /// imports/routes), its `FileParse` must be 100% identical to `parse_one_treesitter`.
    #[test]
    fn prop_fast_parse_matches_treesitter_ts(
        lang in prop_oneof![Just(Language::Ts), Just(Language::Js)],
        clean_only in any::<bool>(),
        clean_lines in prop::collection::vec(arb_ts_fast_line(), 1..10),
        mixed_lines in prop::collection::vec(arb_ts_line(), 1..12),
    ) {
        let src = if clean_only { clean_lines.join("\n") } else { mixed_lines.join("\n") };
        if let Some(fast) = parse::try_fast_parse(0, lang, &src) {
            let mut parsers = Parsers::new();
            let slow = parse::parse_one_treesitter(&mut parsers, 0, lang, &src);
            prop_assert_eq!(
                fast,
                slow,
                "fast_parse diverged from tree-sitter for {:?} source:\n{}",
                lang,
                src
            );
        }
    }

    #[test]
    fn prop_fast_parse_matches_treesitter_py(
        clean_only in any::<bool>(),
        clean_blocks in prop::collection::vec(arb_py_fast_block(), 1..8),
        mixed_blocks in prop::collection::vec(arb_py_block(), 1..10),
    ) {
        let src = if clean_only { clean_blocks.join("\n\n") } else { mixed_blocks.join("\n\n") };
        if let Some(fast) = parse::try_fast_parse(0, Language::Python, &src) {
            let mut parsers = Parsers::new();
            let slow = parse::parse_one_treesitter(&mut parsers, 0, Language::Python, &src);
            prop_assert_eq!(
                fast,
                slow,
                "fast_parse diverged from tree-sitter for Python source:\n{}",
                src
            );
        }
    }

    // -------------------------------------------------------------------------
    // 10. Index codec round-trip invariants (render/contract <-> query::parse_*)
    // -------------------------------------------------------------------------

    #[test]
    fn prop_imports_markdown_roundtrips_through_query_parser(
        n in 2usize..12,
        edges in prop::collection::vec((0usize..12, 0usize..12), 0..32),
        with_spaces in any::<bool>(),
    ) {
        let owned_paths: Vec<String> = (0..n)
            .map(|i| {
                if with_spaces && i % 3 == 0 {
                    format!("src/dir {}/mod-{i}.ts", i % 2)
                } else {
                    format!("pkg{}/sub/file_{i}.tsx", i % 3)
                }
            })
            .collect();
        let path_refs: Vec<&str> = owned_paths.iter().map(String::as_str).collect();

        let mut in_edges = vec![Vec::new(); n];
        for (from_raw, to_raw) in edges {
            let (from, to) = (from_raw % n, to_raw % n);
            if from != to {
                in_edges[to].push(from);
            }
        }
        for row in &mut in_edges {
            row.sort_unstable();
            row.dedup();
        }

        let built = render::import_index("prop-repo", &path_refs, &in_edges, 0.95, 1);
        let parsed = query::parse_imports(&built.markdown);

        let mut expected: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (to, imps) in in_edges.iter().enumerate() {
            if !imps.is_empty() {
                let mut names: Vec<String> = imps.iter().map(|&f| owned_paths[f].clone()).collect();
                names.sort();
                expected.insert(owned_paths[to].clone(), names);
            }
        }
        prop_assert_eq!(&parsed, &expected);
        prop_assert_eq!(built.imported_files, expected.len());
        prop_assert_eq!(
            built.imports,
            expected.values().map(Vec::len).sum::<usize>()
        );

        // Forward index must invert every edge cleanly.
        let forward = query::forward_index(&parsed);
        for (target, imps) in &expected {
            for imp in imps {
                prop_assert!(
                    forward.get(imp).is_some_and(|deps| deps.contains(target)),
                    "forward_index missing edge {imp} -> {target}"
                );
            }
        }
    }

    #[test]
    fn prop_routes_markdown_roundtrips_through_query_parser(
        link_specs in prop::collection::vec(
            (
                "[A-Za-z][A-Za-z0-9_]{1,12}",
                0usize..3,
                prop::collection::vec("[a-z0-9/_-]{1,14}", 1..4),
                prop::collection::vec(3usize..8, 1..4),
            ),
            1..8,
        ),
    ) {
        let entries: Vec<(String, Language, FileClass)> = (0..8)
            .map(|i| {
                if i < 3 {
                    (format!("backend/views_{i}.py"), Language::Python, FileClass::Source)
                } else {
                    (format!("ui/client_{i}.ts"), Language::Ts, FileClass::Source)
                }
            })
            .collect();
        let inv = make_inventory(&entries);

        let mut links: Vec<RouteLink> = link_specs
            .into_iter()
            .map(|(view, vf, mut routes, mut callers)| {
                routes.sort();
                routes.dedup();
                callers.sort_unstable();
                callers.dedup();
                RouteLink { view, view_file: vf, routes, callers }
            })
            .collect();
        links.sort_by(|a, b| (a.view_file, &a.view).cmp(&(b.view_file, &b.view)));
        links.dedup_by(|a, b| a.view_file == b.view_file && a.view == b.view);

        let md = contract::routes_markdown(&inv, &links);
        let parsed = query::parse_routes(&md);

        let mut expected: BTreeMap<String, Vec<RouteEntry>> = BTreeMap::new();
        for l in &links {
            expected.entry(l.view.clone()).or_default().push(RouteEntry {
                file: inv.get(l.view_file).rel.clone(),
                routes: l.routes.clone(),
                callers: l.callers.iter().map(|&c| inv.get(c).rel.clone()).collect(),
            });
        }
        prop_assert_eq!(parsed, expected);
    }

    // -------------------------------------------------------------------------
    // 11. Cluster & split partition coverage, determinism, and bijection
    // -------------------------------------------------------------------------

    #[test]
    fn prop_cluster_and_split_cover_all_files_deterministically(
        n in 1usize..18,
        import_edges in prop::collection::vec((0usize..18, 0usize..18), 0..36),
        max_domains in 1usize..8,
        seed in any::<u64>(),
    ) {
        let entries: Vec<(String, Language, FileClass)> = (0..n)
            .map(|i| (format!("mod{}/f{i}.ts", i % 4), Language::Ts, FileClass::Source))
            .collect();
        let inv = make_inventory(&entries);
        let rels: Vec<String> = inv.files.iter().map(|f| f.rel.clone()).collect();
        let res = Resolution { edges: import_edges, ..Default::default() };
        let g = graph::build(&inv, &res, &CoChange::default(), &[]);

        let p1 = cluster::partition_targeting(&g, max_domains, seed);
        let p2 = cluster::partition_targeting(&g, max_domains, seed);
        prop_assert_eq!(&p1.membership, &p2.membership);
        prop_assert_eq!(p1.count, p2.count);
        prop_assert_eq!(p1.membership.len(), n);
        let unique_clusters: HashSet<usize> = p1.membership.iter().copied().collect();
        for &c in &unique_clusters {
            prop_assert!(c < p1.count);
        }
        prop_assert_eq!(unique_clusters.len(), p1.count);

        let u1 = split::coarse(&g, &rels, seed, max_domains);
        let u2 = split::coarse(&g, &rels, seed, max_domains);
        prop_assert_eq!(u1.len(), u2.len());
        let mut seen = vec![0usize; n];
        for (a, b) in u1.iter().zip(&u2) {
            prop_assert_eq!(a.kind, b.kind);
            prop_assert_eq!(&a.files, &b.files);
            prop_assert!(!a.files.is_empty());
            for &f in &a.files {
                prop_assert!(f < n);
                seen[f] += 1;
            }
        }
        prop_assert!(seen.iter().all(|&c| c == 1), "coarse units must cover every file once: {seen:?}");

        // align_by_files on reversed unit list must produce an exact bijection.
        let orig_files: Vec<Vec<FileId>> = u1.iter().map(|u| u.files.clone()).collect();
        let rev_files: Vec<Vec<FileId>> = orig_files.iter().rev().cloned().collect();
        let aligned = split::align_by_files(&orig_files, &rev_files);
        prop_assert_eq!(aligned.len(), orig_files.len());
        let mut target_slots: Vec<usize> = aligned.clone();
        target_slots.sort_unstable();
        let expected_slots: Vec<usize> = (0..orig_files.len()).collect();
        prop_assert_eq!(target_slots, expected_slots);
        for (src_idx, &dst_idx) in aligned.iter().enumerate() {
            let mut a = orig_files[src_idx].clone();
            let mut b = rev_files[dst_idx].clone();
            a.sort_unstable();
            b.sort_unstable();
            prop_assert_eq!(a, b);
        }
    }

    // -------------------------------------------------------------------------
    // 12. Multi-target impact invariants: termination, disjointness, depth cap
    // -------------------------------------------------------------------------

    #[test]
    fn prop_impact_terminates_disjoint_and_respects_depth_cap(
        n in 2usize..12,
        edges in prop::collection::vec((0usize..12, 0usize..12), 0..24),
        changed_idxs in prop::collection::vec(0usize..12, 1..4),
        max_depth in prop::option::of(1usize..5),
    ) {
        let names: Vec<String> = (0..n)
            .map(|i| {
                if i % 3 == 0 {
                    format!("src/f{i}.test.ts")
                } else {
                    format!("src/f{i}.ts")
                }
            })
            .collect();
        let mut idx: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (from_raw, to_raw) in edges {
            idx.entry(names[to_raw % n].clone())
                .or_default()
                .push(names[from_raw % n].clone());
        }
        let changed: Vec<String> = changed_idxs.into_iter().map(|i| names[i % n].clone()).collect();
        let report = query::compute_impact(&idx, None, &changed, max_depth);

        let changed_set: HashSet<&str> = report.changed.iter().map(String::as_str).collect();
        let mut seen_src: HashSet<&str> = HashSet::new();
        for (p, d) in &report.affected_source {
            prop_assert!(!changed_set.contains(p.as_str()));
            prop_assert!(!codearch::inventory::is_test_path(p));
            prop_assert!(*d >= 1);
            if let Some(m) = max_depth {
                prop_assert!(*d <= m);
            }
            prop_assert!(seen_src.insert(p.as_str()));
        }
        let mut seen_test: HashSet<&str> = HashSet::new();
        for (p, d) in &report.affected_tests {
            prop_assert!(codearch::inventory::is_test_path(p));
            prop_assert!(!seen_src.contains(p.as_str()));
            if let Some(m) = max_depth {
                prop_assert!(*d <= m);
            }
            prop_assert!(seen_test.insert(p.as_str()));
        }
        // Directly changed test files always appear at depth 0.
        for c in &report.changed {
            if codearch::inventory::is_test_path(c) {
                prop_assert!(report.affected_tests.iter().any(|(p, d)| p == c && *d == 0));
            }
        }
    }
}

#[derive(Debug, Clone)]
enum FreshOp {
    EditBase,
    AddUser(usize),
    DeleteUser(usize),
    EditTsConfig(bool),
    QueryReadOnly,
    QueryRefresh,
    CorruptManifest,
}

fn arb_fresh_op() -> impl Strategy<Value = FreshOp> {
    prop_oneof![
        Just(FreshOp::EditBase),
        (0usize..3).prop_map(FreshOp::AddUser),
        (0usize..3).prop_map(FreshOp::DeleteUser),
        any::<bool>().prop_map(FreshOp::EditTsConfig),
        Just(FreshOp::QueryReadOnly),
        Just(FreshOp::QueryRefresh),
        Just(FreshOp::CorruptManifest),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Stateful oracle test for freshness + incremental cache:
    /// - Read-only checks never mutate `.codearch/imports.md` or `cache/manifest.json`.
    /// - Whenever `freshness::resolve` reports `State::Fresh`, the cached `imports.md`
    ///   parses identically to a cold from-scratch index of the same repo.
    #[test]
    fn prop_stateful_freshness_model_matches_cold_oracle(
        ops in prop::collection::vec(arb_fresh_op(), 1..10),
    ) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!("codearch-prop-fresh-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        let dir = tmp.join("state");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/base.ts"), "export const base = 0;\n").unwrap();
        std::fs::write(
            repo.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
        )
        .unwrap();

        let mut rev = 1usize;
        for op in ops {
            rev += 1;
            match op {
                FreshOp::EditBase => {
                    let pad = " ".repeat(rev);
                    std::fs::write(
                        repo.join("src/base.ts"),
                        format!("export const base = {rev};{pad}\n"),
                    )
                    .unwrap();
                }
                FreshOp::AddUser(k) => {
                    let pad = " ".repeat(rev);
                    std::fs::write(
                        repo.join(format!("src/u{k}.ts")),
                        format!("import {{ base }} from '@/base';\nexport const u{k} = base + {rev};{pad}\n"),
                    )
                    .unwrap();
                }
                FreshOp::DeleteUser(k) => {
                    let _ = std::fs::remove_file(repo.join(format!("src/u{k}.ts")));
                }
                FreshOp::EditTsConfig(valid_alias) => {
                    let target = if valid_alias { "src/*" } else { "missing/*" };
                    let pad = " ".repeat(rev);
                    std::fs::write(
                        repo.join("tsconfig.json"),
                        format!("{{\"compilerOptions\":{{\"baseUrl\":\".\",\"paths\":{{\"@/*\":[\"{target}\"]}}}}}}{pad}\n"),
                    )
                    .unwrap();
                }
                FreshOp::CorruptManifest => {
                    let m = dir.join("cache").join("manifest.json");
                    if m.is_file() {
                        std::fs::write(&m, "{corrupt").unwrap();
                    }
                }
                FreshOp::QueryReadOnly => {
                    let imp_before = std::fs::read(dir.join("imports.md")).ok();
                    let man_before = std::fs::read(dir.join("cache").join("manifest.json")).ok();
                    let f = freshness::resolve(&repo, &dir, false);
                    prop_assert_eq!(std::fs::read(dir.join("imports.md")).ok(), imp_before);
                    prop_assert_eq!(std::fs::read(dir.join("cache").join("manifest.json")).ok(), man_before);
                    if f.state == State::Fresh {
                        let cold_dir = tmp.join(format!("cold-{rev}"));
                        freshness::rebuild(&repo, &cold_dir).unwrap();
                        let live = query::parse_imports(&std::fs::read_to_string(dir.join("imports.md")).unwrap());
                        let cold = query::parse_imports(&std::fs::read_to_string(cold_dir.join("imports.md")).unwrap());
                        prop_assert_eq!(live, cold);
                    }
                }
                FreshOp::QueryRefresh => {
                    let f = freshness::resolve(&repo, &dir, true);
                    prop_assert_eq!(f.state, State::Fresh);
                    prop_assert!(f.refresh_error.is_none());
                    let cold_dir = tmp.join(format!("cold-{rev}"));
                    freshness::rebuild(&repo, &cold_dir).unwrap();
                    let live = query::parse_imports(&std::fs::read_to_string(dir.join("imports.md")).unwrap());
                    let cold = query::parse_imports(&std::fs::read_to_string(cold_dir.join("imports.md")).unwrap());
                    prop_assert_eq!(live, cold);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `query::symbol_importers` invariants on arbitrary cyclic barrel graphs:
    /// - Always terminates even with arbitrary re-export & alias cycles.
    /// - Never returns the target file itself; every path is unique.
    /// - Output is strictly sorted by `(depth, path)` and respects `max_depth`.
    #[test]
    fn prop_symbol_importers_terminates_and_orders_on_cyclic_barrels(
        n in 2usize..7,
        raw_edges in prop::collection::vec((0usize..7, 0usize..7, 0usize..4, 0usize..5), 0..24),
        target_idx in 0usize..7,
        sym_idx in 0usize..3,
        max_depth in prop::option::of(1usize..4),
    ) {
        use codearch::cache::{SymbolEdge, SymbolIndex};
        let names = ["alpha", "beta", "default", "*"];
        let exports = [None, Some("alpha"), Some("beta"), Some("gamma"), Some("*")];
        let files: Vec<String> = (0..n).map(|i| format!("src/m{i}.ts")).collect();
        let mut incoming: BTreeMap<String, Vec<SymbolEdge>> = BTreeMap::new();
        for (from_i, to_i, imp_i, exp_i) in raw_edges {
            let from = files[from_i % n].clone();
            let to = files[to_i % n].clone();
            incoming.entry(to).or_default().push(SymbolEdge {
                from,
                imported: names[imp_i % names.len()].to_string(),
                exported: exports[exp_i % exports.len()].map(str::to_string),
            });
        }
        let index = SymbolIndex {
            version: codearch::cache::FORMAT,
            default_exports: BTreeMap::new(),
            incoming,
            type_only_edges: BTreeMap::new(),
            broken_imports: Vec::new(), api_gaps: Default::default(), packages: Default::default(), package_paths: Default::default(),
        };
        let target = &files[target_idx % n];
        let sym = names[sym_idx % 3];
        let hits = query::symbol_importers(&index, target, sym, max_depth);

        let mut seen = HashSet::new();
        for (p, d) in &hits {
            prop_assert_ne!(p, target);
            prop_assert!(*d >= 1);
            if let Some(cap) = max_depth {
                prop_assert!(*d <= cap);
            }
            prop_assert!(seen.insert(p.clone()), "duplicate hit {p}");
        }
        for win in hits.windows(2) {
            prop_assert!((win[0].1, &win[0].0) < (win[1].1, &win[1].0));
        }
    }

    /// `check::find_cycles` invariants on arbitrary directed graphs:
    /// - Every returned cycle is closed (`first == last`), has length >= 2, and every consecutive
    ///   step `(u, v)` is a genuine edge in `forward`.
    /// - Every internal node in a global cycle is unique (simple cycle) and starts at its min node.
    /// - Returns empty iff the graph is a DAG (no SCC of size >= 2 and no self-loop).
    #[test]
    fn prop_find_cycles_returns_valid_canonical_simple_cycles(
        n in 1usize..9,
        raw_edges in prop::collection::vec((0usize..9, 0usize..9), 0..24),
    ) {
        let files: Vec<String> = (0..n).map(|i| format!("src/n{i}.ts")).collect();
        let mut forward: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (u, v) in raw_edges {
            let from = files[u % n].clone();
            let to = files[v % n].clone();
            let row = forward.entry(from).or_default();
            if !row.contains(&to) {
                row.push(to);
            }
        }
        for row in forward.values_mut() {
            row.sort();
        }
        let sccs = codearch::check::strongly_connected_cycles(&forward);
        let cycles = codearch::check::find_cycles(&forward, None);

        prop_assert_eq!(sccs.is_empty(), cycles.is_empty());
        for c in &cycles {
            prop_assert!(c.len() >= 2);
            prop_assert_eq!(c.first(), c.last());
            let body = &c[..c.len() - 1];
            let uniq: HashSet<&String> = body.iter().collect();
            prop_assert_eq!(uniq.len(), body.len(), "cycle not simple: {:?}", c);
            let min_node = body.iter().min().unwrap();
            prop_assert_eq!(&body[0], min_node, "cycle not canonical: {:?}", c);
            for win in c.windows(2) {
                let deps = forward.get(&win[0]).expect("source exists");
                prop_assert!(deps.contains(&win[1]), "phantom edge {} -> {}", win[0], win[1]);
            }
        }
        for win in cycles.windows(2) {
            prop_assert!((win[0].len(), &win[0]) < (win[1].len(), &win[1]));
        }
    }

    /// Differential test: Vue and Svelte SFC `<script>` extraction must match parsing
    /// the inner TypeScript/JavaScript directly (refs, symbols, bindings, type_only_specs).
    #[test]
    fn prop_vue_svelte_sfc_matches_script_parse(
        is_vue in any::<bool>(),
        is_ts in any::<bool>(),
        specs in prop::collection::vec("[a-z]{2,6}", 1..4),
        sym in "[A-Z][a-z]{3,8}",
        type_only in any::<bool>(),
    ) {
        let mut script = String::new();
        for (i, s) in specs.iter().enumerate() {
            if type_only && is_ts && i == 0 {
                script.push_str(&format!("import type {{ T{i} }} from './{s}';\n"));
            } else {
                script.push_str(&format!("import {{ v{i} }} from './{s}';\n"));
            }
        }
        script.push_str(&format!("export function {sym}() {{ return 1; }}\n"));
        let lang_attr = if is_ts { " lang=\"ts\"" } else { "" };
        let sfc = if is_vue {
            format!("<template><div>{{{{ ok }}}}</div></template>\n<script setup{lang_attr}>\n{script}</script>\n<style>.x{{}}</style>\n")
        } else {
            format!("<script{lang_attr}>\n{script}</script>\n<main><p>hi</p></main>\n")
        };
        let sfc_lang = if is_vue { Language::Vue } else { Language::Svelte };
        let inner_lang = if is_ts { Language::Ts } else { Language::Js };
        let mut p1 = parse::Parsers::new();
        let mut p2 = parse::Parsers::new();
        let got = parse::parse_one(&mut p1, 0, sfc_lang, &sfc);
        let want = parse::parse_one(&mut p2, 0, inner_lang, &script);
        let got_specs: Vec<&str> = got.refs.iter().map(|r| r.specifier.as_str()).collect();
        let want_specs: Vec<&str> = want.refs.iter().map(|r| r.specifier.as_str()).collect();
        prop_assert_eq!(got_specs, want_specs);
        prop_assert_eq!(got.bindings, want.bindings);
        prop_assert_eq!(got.type_only_specs, want.type_only_specs);
        let got_syms: Vec<&str> = got.symbols.iter().map(|s| s.name.as_str()).collect();
        let want_syms: Vec<&str> = want.symbols.iter().map(|s| s.name.as_str()).collect();
        prop_assert_eq!(got_syms, want_syms);
    }

    /// Differential oracle: `query::impact` must match an independent brute-force
    /// reverse-dependency + cross-language route BFS oracle on arbitrary cyclic graphs.
    #[test]
    fn prop_impact_matches_bruteforce_bfs_oracle(
        n in 2usize..10,
        edges in prop::collection::vec((0usize..10, 0usize..10), 0..24),
        changed_idx in prop::collection::vec(0usize..10, 1..4),
        route_pairs in prop::collection::vec((0usize..10, 0usize..10), 0..4),
        max_depth in prop::option::of(1usize..5),
    ) {
        let files: Vec<String> = (0..n)
            .map(|i| {
                if i % 3 == 0 {
                    format!("src/f{i}.test.ts")
                } else {
                    format!("src/f{i}.ts")
                }
            })
            .collect();
        let mut reverse: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (a, b) in edges {
            let target = files[a % n].clone();
            let importer = files[b % n].clone();
            let row = reverse.entry(target).or_default();
            if !row.contains(&importer) {
                row.push(importer);
            }
        }
        for row in reverse.values_mut() {
            row.sort();
        }
        let mut routes: BTreeMap<String, Vec<query::RouteEntry>> = BTreeMap::new();
        for (idx, (be, fe)) in route_pairs.into_iter().enumerate() {
            let be_file = files[be % n].clone();
            let fe_file = files[fe % n].clone();
            routes.entry(format!("view_{idx}")).or_default().push(query::RouteEntry {
                file: be_file,
                routes: vec![format!("api/r{idx}")],
                callers: vec![fe_file],
            });
        }
        let mut changed: Vec<String> = changed_idx.into_iter().map(|i| files[i % n].clone()).collect();
        changed.sort();
        changed.dedup();

        // Independent brute-force BFS reference oracle.
        let changed_set: HashSet<String> = changed.iter().cloned().collect();
        let mut dist: BTreeMap<String, usize> = BTreeMap::new();
        let mut q: std::collections::VecDeque<(String, usize)> = std::collections::VecDeque::new();
        for c in &changed {
            dist.insert(c.clone(), 0);
            q.push_back((c.clone(), 0));
        }
        while let Some((cur, d)) = q.pop_front() {
            if max_depth.is_some_and(|cap| d >= cap) {
                continue;
            }
            let next_d = d + 1;
            if let Some(imps) = reverse.get(&cur) {
                for imp in imps {
                    if !dist.contains_key(imp) {
                        dist.insert(imp.clone(), next_d);
                        q.push_back((imp.clone(), next_d));
                    }
                }
            }
            for entries in routes.values() {
                for e in entries {
                    if e.file == cur {
                        for caller in &e.callers {
                            if !dist.contains_key(caller) {
                                dist.insert(caller.clone(), next_d);
                                q.push_back((caller.clone(), next_d));
                            }
                        }
                    }
                }
            }
        }
        let mut oracle_src: Vec<(String, usize)> = Vec::new();
        let mut oracle_tests: Vec<(String, usize)> = Vec::new();
        for (p, d) in dist {
            if codearch::inventory::is_test_path(&p) {
                oracle_tests.push((p, d));
            } else if !changed_set.contains(&p) && d > 0 {
                oracle_src.push((p, d));
            }
        }
        oracle_src.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        oracle_tests.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));

        let got = query::compute_impact(&reverse, Some(&routes), &changed, max_depth);
        prop_assert_eq!(got.affected_source, oracle_src);
        prop_assert_eq!(got.affected_tests, oracle_tests);
    }

    /// Adversarial MCP JSON-RPC input: `Server::serve` (`handle_line`) must never panic on
    /// arbitrary garbage, and malformed JSON always yields JSON-RPC `-32700` Parse error.
    #[test]
    fn prop_mcp_handle_line_never_panics_and_keeps_protocol_errors(
        raw in "\\PC{0,160}",
        method in "[a-z_/]{1,24}",
    ) {
        let srv = codearch::mcp::Server::auto(None, None);
        let input = format!("{raw}\n");
        let mut out = Vec::new();
        srv.serve(std::io::Cursor::new(input.as_bytes()), &mut out);
        if !raw.trim().is_empty() && serde_json::from_str::<serde_json::Value>(&raw).is_err() {
            let line = String::from_utf8(out).expect("utf8 reply");
            let v: serde_json::Value = serde_json::from_str(line.trim()).expect("json error reply");
            prop_assert_eq!(v["error"]["code"].as_i64(), Some(-32700));
        }

        // Unknown method always produces -32601 (never panics or silently drops).
        if !matches!(method.as_str(), "initialize" | "tools/list" | "tools/call" | "server/discover" | "ping")
            && !method.starts_with("notifications/")
        {
            let req = serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": method});
            let mut out2 = Vec::new();
            srv.serve(std::io::Cursor::new(format!("{req}\n").into_bytes()), &mut out2);
            let v: serde_json::Value = serde_json::from_slice(&out2).expect("json error reply");
            prop_assert_eq!(v["error"]["code"].as_i64(), Some(-32601));
        }
    }

    /// Adversarial parser panic-freedom across all supported languages (TS/JS/Python/Vue/Svelte/Go/Rust).
    #[test]
    fn prop_parse_adversarial_never_panics_all_languages(
        src in "\\PC{0,120}",
        lang_idx in 0usize..9,
    ) {
        let lang = [
            Language::Ts,
            Language::Tsx,
            Language::Js,
            Language::Jsx,
            Language::Python,
            Language::Vue,
            Language::Svelte,
            Language::Go,
            Language::Rust,
        ][lang_idx];
        let mut p = parse::Parsers::new();
        let _ = parse::parse_one(&mut p, 0, lang, &src);
    }
}

#[test]
fn windows_and_path_invariants_unc_drive_crlf_and_uri() {
    // 1. `inventory::canonical_root` strips Windows UNC `\\?\` prefix cleanly.
    let tmp = std::env::temp_dir().join(format!("codearch-winpath-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).expect("mkdir");
    let canon = codearch::inventory::canonical_root(&tmp).expect("canonical_root");
    assert!(
        !canon.to_string_lossy().starts_with(r"\\?\"),
        "UNC prefix leaked: {}",
        canon.display()
    );

    // 2. CRLF vs LF parse parity across TS, Python, Go, and Rust.
    let samples = [
        (Language::Ts, "import { a } from './a';\nexport function run() { return a; }\n"),
        (Language::Python, "from . import helper\n@app.get('/api/items')\ndef list_items():\n    return helper\n"),
        (Language::Go, "package main\nimport \"github.com/acme/x/auth\"\nfunc Run() { auth.Check() }\n"),
        (Language::Rust, "use crate::types::FileId;\npub fn run() -> usize { 1 }\n"),
    ];
    let mut parsers = parse::Parsers::new();
    for (lang, lf) in samples {
        let crlf = lf.replace('\n', "\r\n");
        let a = parse::parse_one(&mut parsers, 0, lang, lf);
        let b = parse::parse_one(&mut parsers, 0, lang, &crlf);
        assert_eq!(a.refs, b.refs, "CRLF ref mismatch for {lang:?}");
        assert_eq!(a.symbols, b.symbols, "CRLF symbol mismatch for {lang:?}");
        assert_eq!(a.routes, b.routes, "CRLF route mismatch for {lang:?}");
    }

    // 3. MCP initialize accepts Windows drive-letter `file:///C:/...` and percent-encoded paths.
    let space_dir = tmp.join("my repo");
    std::fs::create_dir_all(space_dir.join("src")).expect("mkdir space_dir");
    std::fs::write(space_dir.join("src/a.ts"), "export const a = 1;\n").expect("write a.ts");
    std::fs::write(space_dir.join("src/b.ts"), "import { a } from './a';\nexport const b = a;\n").expect("write b.ts");
    let norm = space_dir.canonicalize().expect("canon").to_string_lossy().replace('\\', "/");
    let stripped = norm.strip_prefix("//?/").unwrap_or(&norm);
    let encoded = stripped.replace(' ', "%20");
    let uri = if encoded.starts_with('/') { format!("file://{encoded}") } else { format!("file:///{encoded}") };
    let cache = tmp.join("ext-cache");
    let srv = codearch::mcp::Server::auto(None, None).with_cache_base(cache);
    let reqs = format!(
        "{}\n{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","rootUri":uri,"capabilities":{}}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts"}}}),
    );
    let mut out = Vec::new();
    srv.serve(std::io::Cursor::new(reqs.into_bytes()), &mut out);
    let lines: Vec<serde_json::Value> = String::from_utf8(out)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    let body: serde_json::Value = serde_json::from_str(lines[1]["result"]["content"][0]["text"].as_str().expect("text")).expect("payload");
    assert_eq!(body["importers"][0]["path"], "src/b.ts", "URI with spaces/drive failed: {body}");

    let _ = std::fs::remove_dir_all(&tmp);
}
