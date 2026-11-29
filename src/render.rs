//! Stage 10 — Render: unified budget-aware assembly for CODEBASE.md, split
//! domain files, `.codearch/index.json`, and `.codearch/imports.md`.

use crate::confidence::{self, Band, ClusterConfidence};
use crate::flows::Flow;
use crate::inventory::Inventory;
use crate::label::{ClusterSummary, Label};
use crate::parse::FileParse;
use crate::profile::Profile;
use crate::resolve::Resolution;
use crate::split::{CoarseUnit, UnitKind};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub const IMPORT_HUBS: usize = 8;
pub const IMPORTS_REL: &str = ".codearch/imports.md";
const LADDER: &[(usize, bool)] = &[(8, true), (8, false), (6, false), (5, false), (4, false), (3, false), (2, false), (1, false)];

pub struct MapInput<'a> {
    pub inv: &'a Inventory,
    pub profile: &'a Profile,
    pub res: &'a Resolution,
    pub parsed: &'a [FileParse],
    pub summaries: &'a [ClusterSummary],
    pub labels: &'a [Label],
    pub imports: &'a ImportsIndex,
    pub hubs: &'a [(String, usize)],
    pub confidence: &'a [ClusterConfidence],
    pub flows: &'a [Vec<Flow>],
    pub cochange_pairs: Option<usize>,
    pub contracts: usize,
    pub semantic_contracts: usize,
    pub has_routes: bool,
    pub budget: usize,
}

pub struct RenderedMap {
    pub markdown: String,
    pub tokens: usize,
    pub truncated: bool,
    pub flows_dropped: bool,
}

pub struct ImportsIndex {
    pub markdown: String,
    pub imports: usize,
    pub imported_files: usize,
    pub tokens: usize,
}

pub struct SplitView<'a> {
    pub units: &'a [CoarseUnit],
    pub summaries: &'a [ClusterSummary],
    pub labels: &'a [Label],
    pub terms: &'a [Vec<String>],
    pub slugs: &'a [String],
    pub budgets: &'a [usize],
    pub parent: &'a [usize],
    pub fine_labels: &'a [Option<String>],
}

fn relations_text(cochange_pairs: Option<usize>, contracts: usize, semantic: usize) -> String {
    let mut parts = vec!["imports".to_string()];
    if let Some(p) = cochange_pairs {
        parts.push(format!("{p} cochange"));
    }
    if contracts > 0 {
        parts.push(format!("{contracts} contracts"));
    }
    if semantic > 0 {
        parts.push(format!("{semantic} sym-contracts"));
    }
    parts.push("dir".into());
    parts.join(", ")
}

fn render_map_header(s: &mut String, input: &MapInput, domain_clause: &str) {
    let inv = input.inv;
    let title = map_title(input.profile, inv);
    let sizes: Vec<usize> = input.summaries.iter().map(|c| c.size()).collect();
    let overall = Band::of(confidence::global(input.confidence, &sizes)).label();
    s.push_str(&format!(
        "# {title}\n\
         {} files · {} loc · ~{} tok · {:.0}% res · {domain_clause} · conf:{overall}\n",
        inv.len(),
        inv.total_loc(),
        estimate_source_tokens(inv),
        input.res.resolution_rate * 100.0,
    ));
    if let Some(d) = &input.profile.description
        && !d.trim().is_empty()
    {
        s.push_str(&format!("{}\n", d.trim()));
    }
    if !input.profile.frameworks.is_empty() {
        s.push_str(&format!("Stack: {}\n", input.profile.frameworks.join(", ")));
    }
    let top = input.res.top_externals(8);
    if !top.is_empty() {
        let names: Vec<String> = top.iter().map(|(n, c)| format!("{n}({c})")).collect();
        s.push_str(&format!("Deps: {}\n", names.join(", ")));
    }
    s.push('\n');
}

fn render_file_bullets(
    s: &mut String,
    inv: &Inventory,
    parsed: &[FileParse],
    files: &[usize],
    limit: usize,
    sym_limit: usize,
    show_overflow: bool,
) {
    for &f in files.iter().take(limit) {
        let rel = &inv.get(f).rel;
        match file_symbols(parsed, f, sym_limit) {
            Some(syms) => s.push_str(&format!("- {rel}: {syms}\n")),
            None => s.push_str(&format!("- {rel}\n")),
        }
    }
    if show_overflow && files.len() > limit {
        s.push_str(&format!("+{} files\n", files.len() - limit));
    }
}

fn format_flow_line(inv: &Inventory, f: &Flow) -> String {
    let chain: Vec<&str> = f.path.iter().map(|&id| inv.get(id).rel.as_str()).collect();
    let mut line = format!("Flow: {}: {}", f.entry_label, chain.join(" -> "));
    if f.leaves > 0 {
        line.push_str(&format!(" (+{})", f.leaves));
    }
    line
}

fn render_deps_line(s: &mut String, labels: &[Label], sum: &ClusterSummary) {
    let join_names = |ids: &[usize]| -> String {
        ids.iter().filter_map(|&c| labels.get(c).map(|l| l.name.as_str())).collect::<Vec<_>>().join(", ")
    };
    let (deps, rdeps) = (join_names(&sum.depends_on), join_names(&sum.depended_on_by));
    let mut parts = Vec::new();
    if !deps.is_empty() {
        parts.push(format!("Deps: {deps}"));
    }
    if !rdeps.is_empty() {
        parts.push(format!("Used by: {rdeps}"));
    }
    if !parts.is_empty() {
        s.push_str(&format!("{}\n", parts.join(" | ")));
    }
}

fn render_dir_listing(s: &mut String, inv: &Inventory, files: &[usize], limit: usize, show_overflow: bool) {
    for (dir, names) in files_by_directory(inv, files, limit) {
        s.push_str(&format!("- {dir}: {}\n", names.join(", ")));
    }
    if show_overflow && files.len() > limit {
        s.push_str(&format!("+{} files\n", files.len() - limit));
    }
}

pub fn render_map(input: &MapInput) -> RenderedMap {
    for (i, &(per_domain, with_flows)) in LADDER.iter().enumerate() {
        let md = build(input, per_domain, with_flows);
        let tokens = count_tokens(&md);
        if tokens <= input.budget || i == LADDER.len() - 1 {
            return RenderedMap { markdown: md, tokens, truncated: i > 0, flows_dropped: !with_flows };
        }
    }
    unreachable!()
}

fn build(input: &MapInput, per_domain: usize, with_flows: bool) -> String {
    let inv = input.inv;
    let mut s = String::new();
    render_map_header(&mut s, input, &format!("{} domains", input.summaries.len()));
    s.push_str("## Domains\n");
    for (i, sum) in input.summaries.iter().enumerate() {
        let label = &input.labels[i];
        let band = input.confidence.get(i).map(|c| c.band()).unwrap_or(Band::High);
        s.push_str(&format!("\n### {} ({})\n", label.name, band.label()));
        if band == Band::Low {
            render_dir_listing(&mut s, inv, &sum.files, per_domain, true);
            continue;
        }
        if !sum.entry_points.is_empty() {
            s.push_str(&format!("Entries: {}\n", sum.entry_points.join(", ")));
        }
        render_file_bullets(&mut s, inv, input.parsed, &sum.files, per_domain, 2, true);
        if with_flows
            && let Some(fs) = input.flows.get(i)
            && !fs.is_empty()
        {
            for f in fs {
                s.push_str(&format_flow_line(inv, f));
                s.push('\n');
            }
        }
        render_deps_line(&mut s, input.labels, sum);
    }
    s.push('\n');
    s.push_str(&imports_section(input.hubs, input.imports, input.has_routes));
    s.push_str("## Scope\n");
    s.push_str(&analyzed_boundary(input));
    let relations = relations_text(input.cochange_pairs, input.contracts, input.semantic_contracts);
    s.push_str(&format!("Signals: {relations}\n"));
    s
}

fn analyzed_boundary(input: &MapInput) -> String {
    let e = &input.inv.excluded;
    let mut parts = Vec::new();
    if e.generated > 0 { parts.push(format!("{} gen", e.generated)); }
    if e.declarations > 0 { parts.push(format!("{} d.ts", e.declarations)); }
    if e.config > 0 { parts.push(format!("{} cfg", e.config)); }
    if e.too_large > 0 { parts.push(format!("{} large", e.too_large)); }
    if e.unreadable > 0 { parts.push(format!("{} unread", e.unreadable)); }
    if e.non_supported > 0 { parts.push(format!("{} other-lang", e.non_supported)); }
    if !input.res.unresolved.is_empty() {
        parts.push(format!("{} unresolved", input.res.unresolved.len()));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("Excluded: {}\n", parts.join(", "))
    }
}

fn files_by_directory(inv: &Inventory, files: &[usize], limit: usize) -> Vec<(String, Vec<String>)> {
    let mut order = Vec::new();
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    for &f in files.iter().take(limit) {
        let rec = inv.get(f);
        let dir = if rec.dir().is_empty() { "." } else { rec.dir() };
        let base = rec.rel.rsplit('/').next().unwrap_or(&rec.rel);
        if !grouped.contains_key(dir) {
            order.push(dir.to_string());
        }
        grouped.entry(dir.to_string()).or_default().push(base.to_string());
    }
    order.into_iter().map(|d| (d.clone(), grouped.remove(&d).unwrap_or_default())).collect()
}

fn file_symbols(parsed: &[FileParse], f: usize, n: usize) -> Option<String> {
    let syms = &parsed.get(f)?.symbols;
    let collect = |only_exported: bool| -> Vec<&str> {
        let mut names = Vec::new();
        for sym in syms {
            if (!only_exported || sym.exported) && !names.contains(&sym.name.as_str()) {
                names.push(sym.name.as_str());
                if names.len() >= n {
                    break;
                }
            }
        }
        names
    };
    let names = match collect(true) {
        v if !v.is_empty() => v,
        _ => collect(false),
    };
    (!names.is_empty()).then(|| names.join(", "))
}

fn estimate_source_tokens(inv: &Inventory) -> usize {
    (inv.files.iter().map(|f| f.bytes).sum::<u64>() / 4) as usize
}

pub fn map_title(profile: &Profile, inv: &Inventory) -> String {
    profile.project_name.clone().unwrap_or_else(|| {
        inv.root.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "repository".into())
    })
}

pub fn import_hubs(paths: &[&str], in_edges: &[Vec<usize>], n: usize) -> Vec<(String, usize)> {
    let mut hubs: Vec<(String, usize)> = in_edges
        .iter()
        .enumerate()
        .filter(|(_, imps)| !imps.is_empty())
        .map(|(f, imps)| (paths[f].to_string(), imps.len()))
        .collect();
    hubs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    hubs.truncate(n);
    hubs
}

pub fn import_index(
    title: &str,
    paths: &[&str],
    in_edges: &[Vec<usize>],
    resolution_rate: f64,
    unresolved: usize,
) -> ImportsIndex {
    let mut lines: Vec<(&str, String)> = Vec::new();
    let mut imports = 0;
    for (f, imps) in in_edges.iter().enumerate() {
        if imps.is_empty() {
            continue;
        }
        let mut names: Vec<&str> = imps.iter().map(|&i| paths[i]).collect();
        names.sort_unstable();
        imports += names.len();
        lines.push((paths[f], format!("{} ← {}", paths[f], names.join(", "))));
    }
    lines.sort_by(|a, b| a.0.cmp(b.0));
    let mut s = format!(
        "# Imports — {title} ({imports} edges, {} files, {:.0}% res, {unresolved} unres)\n",
        lines.len(),
        resolution_rate * 100.0
    );
    for (_, line) in &lines {
        s.push_str(line);
        s.push('\n');
    }
    let tokens = count_tokens(&s);
    ImportsIndex { markdown: s, imports, imported_files: lines.len(), tokens }
}

pub fn imports_section(hubs: &[(String, usize)], index: &ImportsIndex, has_routes: bool) -> String {
    let mut s = String::from("## Imports\n");
    if index.imports == 0 {
        s.push_str("No internal imports.\n\n");
        return s;
    }
    if !hubs.is_empty() {
        let h: Vec<String> = hubs.iter().map(|(p, c)| format!("{p}({c})")).collect();
        s.push_str(&format!("Hubs: {}\n", h.join(", ")));
    }
    s.push_str(&format!(
        "Index: {IMPORTS_REL} ({} edges, {} files, ~{} tok) · codearch importers <file>",
        index.imports, index.imported_files, index.tokens
    ));
    if has_routes {
        s.push_str(" · codearch callers <View>");
    }
    s.push_str("\n\n");
    s
}

#[allow(clippy::too_many_arguments)]
pub fn index_json(
    inv: &Inventory,
    res: &Resolution,
    summaries: &[ClusterSummary],
    labels: &[Label],
    conf: &[ClusterConfidence],
    flows: &[Vec<Flow>],
    map_tokens: usize,
    hierarchy: Option<serde_json::Value>,
) -> String {
    let clusters: Vec<serde_json::Value> = summaries
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let domain_flows: Vec<serde_json::Value> = flows
                .get(i)
                .into_iter()
                .flatten()
                .map(|f| serde_json::json!({
                    "entry": f.entry_label,
                    "path": f.path.iter().map(|&id| inv.get(id).rel.clone()).collect::<Vec<_>>(),
                }))
                .collect();
            serde_json::json!({
                "id": s.id,
                "name": labels[i].name,
                "summary": labels[i].summary,
                "files": s.files.iter().map(|&f| inv.get(f).rel.clone()).collect::<Vec<_>>(),
                "depends_on": s.depends_on,
                "depended_on_by": s.depended_on_by,
                "confidence": conf.get(i).map(|c| serde_json::json!({
                    "score": c.score, "band": c.band().label(), "resolution": c.resolution,
                    "stability": c.stability, "agreement": c.agreement,
                })),
                "flows": domain_flows,
            })
        })
        .collect();
    let mut value = serde_json::json!({
        "version": 1,
        "root": inv.root.to_string_lossy(),
        "files": inv.len(),
        "resolution_rate": res.resolution_rate,
        "confidence": confidence::global(conf, &summaries.iter().map(|c| c.size()).collect::<Vec<_>>()),
        "map_tokens": map_tokens,
        "clusters": clusters,
    });
    if let Some(h) = hierarchy
        && let Some(map) = value.as_object_mut()
    {
        map.insert("hierarchy".into(), h);
    }
    serde_json::to_string(&value).unwrap_or_else(|_| "{}".into())
}

static BPE: OnceLock<Option<tiktoken_rs::CoreBPE>> = OnceLock::new();

pub fn count_tokens(s: &str) -> usize {
    match BPE.get_or_init(|| tiktoken_rs::cl100k_base().ok()) {
        Some(b) => b.encode_with_special_tokens(s).len(),
        None => s.chars().count() / 4 + 1,
    }
}

pub fn render_split_root(input: &MapInput, view: &SplitView) -> String {
    let inv = input.inv;
    let mut s = String::new();
    render_map_header(&mut s, input, &format!("{} domains in {} files", view.units.len(), view.slugs.len()));
    s.push_str("## Domains\n");
    for (i, unit) in view.units.iter().enumerate() {
        if unit.kind != UnitKind::Full {
            continue;
        }
        let (label, sum) = (&view.labels[i], &view.summaries[i]);
        s.push_str(&format!("\n### {} -> .codearch/domains/{}.md ({} files)\n", label.name, view.slugs[i], unit.files.len()));
        if !sum.entry_points.is_empty() {
            s.push_str(&format!("Entries: {}\n", sum.entry_points.join(", ")));
        }
        render_file_bullets(&mut s, inv, input.parsed, &sum.files, 3, 2, false);
    }
    let buckets: Vec<usize> = view.units.iter().enumerate().filter(|(_, u)| u.kind == UnitKind::Bucket).map(|(i, _)| i).collect();
    if !buckets.is_empty() {
        s.push_str("\n### Ungrouped\n");
        for &i in &buckets {
            s.push_str(&format!("- {} ({} files) -> .codearch/domains/{}.md\n", view.units[i].dir_key, view.units[i].files.len(), view.slugs[i]));
        }
    }
    s.push_str("\n## Routing\n");
    for (i, terms) in view.terms.iter().enumerate() {
        if !terms.is_empty() {
            s.push_str(&format!("{} -> .codearch/domains/{}.md\n", terms.join(", "), view.slugs[i]));
        }
    }
    s.push('\n');
    s.push_str(&imports_section(input.hubs, input.imports, input.has_routes));
    s.push_str("## Scope\n");
    s.push_str(&analyzed_boundary(input));
    let relations = relations_text(input.cochange_pairs, input.contracts, input.semantic_contracts);
    s.push_str(&format!("Signals: {relations}\n"));
    s
}

pub fn render_domain(input: &MapInput, view: &SplitView, unit_idx: usize, detail_cap: usize) -> String {
    let (inv, unit, label, sum) = (input.inv, &view.units[unit_idx], &view.labels[unit_idx], &view.summaries[unit_idx]);
    let mut s = format!("# {} — {}\n", label.name, map_title(input.profile, inv));
    if !sum.entry_points.is_empty() {
        s.push_str(&format!("Entries: {}\n", sum.entry_points.join(", ")));
    }
    if unit.kind == UnitKind::Full {
        render_file_bullets(&mut s, inv, input.parsed, &sum.files, detail_cap, 2, true);
        let mut seen = HashSet::new();
        let mut chains: Vec<String> = unit
            .fine
            .iter()
            .filter_map(|&fid| input.flows.get(fid))
            .flatten()
            .map(|f| format_flow_line(inv, f))
            .filter(|l| seen.insert(l.clone()))
            .collect();
        chains.sort();
        for line in chains {
            s.push_str(&line);
            s.push('\n');
        }
        render_deps_line(&mut s, view.labels, sum);
    }
    let (subsections, mut singletons) = fine_subsections(input, view, unit, detail_cap);
    s.push_str(&subsections);
    if !singletons.is_empty() {
        singletons.sort_by(|&a, &b| inv.get(a).rel.cmp(&inv.get(b).rel));
        s.push_str("\n### Ungrouped\n");
        let (cap, show_overflow) = if unit.kind == UnitKind::Full {
            (singletons.len(), false)
        } else {
            (detail_cap, true)
        };
        render_dir_listing(&mut s, inv, &singletons, cap, show_overflow);
    }
    let scope = analyzed_boundary(input);
    if !scope.is_empty() {
        s.push_str("\n## Scope\n");
        s.push_str(&scope);
    }
    s
}

fn fine_subsections(input: &MapInput, view: &SplitView, unit: &CoarseUnit, detail_cap: usize) -> (String, Vec<usize>) {
    let (mut s, mut singletons) = (String::new(), Vec::new());
    for &fid in &unit.fine {
        let files = input.summaries.get(fid).map(|fs| fs.files.as_slice()).unwrap_or(&[]);
        match view.fine_labels.get(fid).and_then(|o| o.as_deref()) {
            Some(name) => {
                s.push_str(&format!("\n### {name}\n"));
                render_file_bullets(&mut s, input.inv, input.parsed, files, detail_cap, 2, true);
            }
            None => singletons.extend_from_slice(files),
        }
    }
    (s, singletons)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_edges(n: usize, pairs: &[(usize, usize)]) -> Vec<Vec<usize>> {
        let mut v = vec![Vec::new(); n];
        for &(from, to) in pairs {
            v[to].push(from);
        }
        v.iter_mut().for_each(|r| r.sort_unstable());
        v
    }

    #[test]
    fn token_counting_and_hubs() {
        assert!(count_tokens("export function authenticateUser() {}") > 3);
        assert!(count_tokens(&"hello world ".repeat(50)) > count_tokens("hello world") * 10);
        let paths = ["b.ts", "a.ts", "c.ts", "d.ts"];
        let edges = in_edges(4, &[(3, 0), (2, 0), (3, 1), (2, 1), (3, 2)]);
        assert_eq!(import_hubs(&paths, &edges, 2), vec![("a.ts".into(), 2), ("b.ts".into(), 2)]);
        let all = import_hubs(&paths, &edges, 10);
        assert_eq!(all.len(), 3);
        assert!(all.iter().all(|(p, _)| p != "d.ts"));
    }

    #[test]
    fn import_index_and_section_formatting() {
        let paths = ["src/z.ts", "src/a.ts", "src/m.ts"];
        let edges = in_edges(3, &[(0, 1), (2, 1), (1, 0)]);
        let idx = import_index("hono", &paths, &edges, 0.98, 19);
        let lines: Vec<&str> = idx.markdown.lines().filter(|l| l.contains(" ← ")).collect();
        assert_eq!(lines, vec!["src/a.ts ← src/m.ts, src/z.ts", "src/z.ts ← src/a.ts"]);
        assert_eq!((idx.imports, idx.imported_files, idx.tokens), (3, 2, count_tokens(&idx.markdown)));
        assert!(idx.markdown.contains("98% res") && idx.markdown.contains("19 unres"));
        let s = imports_section(&import_hubs(&paths, &edges, 8), &idx, false);
        assert!(s.contains("src/a.ts(2)") && s.contains(".codearch/imports.md") && !s.contains("callers"));
        assert!(imports_section(&import_hubs(&paths, &edges, 8), &idx, true).contains("codearch callers <View>"));
        let empty = import_index("t", &["a.ts", "b.ts"], &in_edges(2, &[]), 0.0, 0);
        assert_eq!(empty.imports, 0);
        assert!(imports_section(&[], &empty, false).contains("No internal imports"));
    }

    #[test]
    fn relations_text_sentences() {
        assert_eq!(relations_text(None, 0, 0), "imports, dir");
        assert_eq!(relations_text(Some(3), 0, 0), "imports, 3 cochange, dir");
        assert_eq!(relations_text(None, 1, 0), "imports, 1 contracts, dir");
        assert_eq!(relations_text(Some(2), 3, 0), "imports, 2 cochange, 3 contracts, dir");
        assert_eq!(relations_text(None, 0, 1), "imports, 1 sym-contracts, dir");
        assert_eq!(relations_text(None, 2, 3), "imports, 2 contracts, 3 sym-contracts, dir");
    }
}
