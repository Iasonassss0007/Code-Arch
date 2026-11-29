//! Hierarchical split: coarse full units plus directory buckets for the disconnected tail.

use crate::cluster;
use crate::graph::CodeGraph;
use crate::types::FileId;
use std::collections::{HashMap, HashSet};

pub const COARSE_GAMMA: f64 = 0.5;
pub const DOMAIN_BUDGET_MIN: usize = 300;
pub const DOMAIN_BUDGET_MAX: usize = 1200;

const ROUTING_STOP: &[&str] = &[
    "src", "lib", "index", "test", "tests", "spec", "app", "main", "init",
    "util", "utils", "common", "core", "shared", "helper", "helpers",
    "ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs", "py", "json", "md", "yml", "yaml", "lock",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    Full,
    Bucket,
}

#[derive(Debug, Clone)]
pub struct CoarseUnit {
    pub kind: UnitKind,
    pub files: Vec<FileId>,
    pub fine: Vec<usize>,
    pub dir_key: String,
}

pub fn coarse(g: &CodeGraph, rels: &[String], seed: u64, max_full: usize) -> Vec<CoarseUnit> {
    let base = cluster::merge_small(g, cluster::partition(g, COARSE_GAMMA, seed), cluster::MIN_CLUSTER_SIZE);
    let (mut full, mut tail) = (Vec::new(), Vec::new());
    for files in base.members().into_iter().filter(|f| !f.is_empty()) {
        if external_weight(g, &files) > 0.0 {
            full.push(files);
        } else {
            tail.extend(files);
        }
    }
    let mut units: Vec<CoarseUnit> = merge_full_units(g, full, max_full)
        .into_iter()
        .map(|files| CoarseUnit { kind: UnitKind::Full, files, fine: Vec::new(), dir_key: String::new() })
        .chain(buckets_by_rel(&tail, rels).into_iter().map(|(dir_key, files)| CoarseUnit {
            kind: UnitKind::Bucket,
            files,
            fine: Vec::new(),
            dir_key,
        }))
        .collect();
    units.sort_by(|a, b| match (a.kind, b.kind) {
        (UnitKind::Full, UnitKind::Bucket) => std::cmp::Ordering::Less,
        (UnitKind::Bucket, UnitKind::Full) => std::cmp::Ordering::Greater,
        _ => a.dir_key.cmp(&b.dir_key),
    });
    units
}

fn external_weight(g: &CodeGraph, files: &[FileId]) -> f64 {
    let member: HashSet<FileId> = files.iter().copied().collect();
    files.iter().flat_map(|&i| &g.adj[i]).filter(|(j, _)| !member.contains(j)).map(|(_, w)| *w).sum()
}

fn merge_full_units(g: &CodeGraph, mut full: Vec<Vec<FileId>>, max: usize) -> Vec<Vec<FileId>> {
    while full.len() > max {
        let index_of: HashMap<FileId, usize> =
            full.iter().enumerate().flat_map(|(u, fs)| fs.iter().map(move |&f| (f, u))).collect();
        let mut order: Vec<usize> = (0..full.len()).collect();
        order.sort_by_key(|&u| (full[u].len(), u));
        let mut folded = false;
        for &u in &order {
            let mut pull = vec![0.0f64; full.len()];
            for &i in &full[u] {
                for &(j, w) in &g.adj[i] {
                    if let Some(&v) = index_of.get(&j)
                        && v != u
                    {
                        pull[v] += w;
                    }
                }
            }
            if let Some(v) = pull
                .iter()
                .enumerate()
                .filter(|(v, _)| *v != u)
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                .filter(|(_, w)| **w > 0.0)
                .map(|(v, _)| v)
            {
                let mut moved = std::mem::take(&mut full[u]);
                full[v].append(&mut moved);
                full.remove(u);
                folded = true;
                break;
            }
        }
        if !folded { break; }
    }
    full
}

pub fn buckets_by_rel(files: &[FileId], rels: &[String]) -> Vec<(String, Vec<FileId>)> {
    let mut groups: HashMap<String, Vec<FileId>> = HashMap::new();
    for &f in files {
        let key = rels[f].split_once('/').map_or_else(|| "(root)".into(), |(top, _)| top.to_string());
        groups.entry(key).or_default().push(f);
    }
    let mut out: Vec<(String, Vec<FileId>)> = groups.into_iter().collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, fs) in &mut out {
        fs.sort_by(|&a, &b| rels[a].cmp(&rels[b]));
    }
    out
}

pub fn nest(members: &[Vec<FileId>], file_unit: &[usize]) -> Vec<usize> {
    members
        .iter()
        .map(|fs| {
            let mut counts: HashMap<usize, usize> = HashMap::new();
            for &f in fs {
                if let Some(&u) = file_unit.get(f) {
                    *counts.entry(u).or_insert(0) += 1;
                }
            }
            let mut ranked: Vec<(usize, usize)> = counts.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            ranked.first().map_or(0, |&(u, _)| u)
        })
        .collect()
}

pub fn align_by_files(groups: &[Vec<FileId>], summaries: &[Vec<FileId>]) -> Vec<usize> {
    let key_of: HashMap<Vec<FileId>, usize> = summaries
        .iter()
        .enumerate()
        .map(|(i, fs)| {
            let mut s = fs.clone();
            s.sort_unstable();
            (s, i)
        })
        .collect();
    groups
        .iter()
        .enumerate()
        .map(|(u, fs)| {
            let mut s = fs.clone();
            s.sort_unstable();
            key_of.get(&s).copied().unwrap_or_else(|| u.min(summaries.len().saturating_sub(1)))
        })
        .collect()
}

pub fn fine_connected(g: &CodeGraph, members: &[Vec<FileId>]) -> Vec<bool> {
    members
        .iter()
        .map(|fs| {
            let set: HashSet<FileId> = fs.iter().copied().collect();
            fs.iter().any(|&i| g.out_edges[i].iter().any(|j| *j != i && set.contains(j)))
        })
        .collect()
}

pub fn domain_budgets(units: &[CoarseUnit], churn: &[usize]) -> Vec<usize> {
    let weights: Vec<f64> = units
        .iter()
        .map(|u| {
            let churn_sum: usize = u.files.iter().map(|&f| churn.get(f).copied().unwrap_or(0)).sum();
            u.files.len() as f64 * (1.0 + churn_sum as f64).ln_1p()
        })
        .collect();
    let total = weights.iter().sum::<f64>().max(1.0);
    let pool = (units.len() * DOMAIN_BUDGET_MAX) as f64;
    weights
        .iter()
        .map(|w| ((w / total * pool) as usize).clamp(DOMAIN_BUDGET_MIN, DOMAIN_BUDGET_MAX))
        .collect()
}

pub fn routing_terms(units: &[CoarseUnit], rels: &[String], extra: &[Vec<String>]) -> Vec<Vec<String>> {
    let per_unit: Vec<Vec<String>> = units
        .iter()
        .enumerate()
        .map(|(u, unit)| {
            let mut terms: Vec<String> = unit
                .files
                .iter()
                .flat_map(|&f| rels[f].split('/').flat_map(|seg| seg.split('.')).flat_map(split_ident))
                .collect();
            if let Some(syms) = extra.get(u) {
                terms.extend(syms.iter().flat_map(|s| split_ident(s)));
            }
            terms
        })
        .collect();
    let mut doc_of: HashMap<&str, usize> = HashMap::new();
    for terms in &per_unit {
        let unique: HashSet<&str> = terms.iter().map(String::as_str).collect();
        for t in unique {
            *doc_of.entry(t).or_insert(0) += 1;
        }
    }
    per_unit
        .iter()
        .map(|terms| {
            let mut freq: HashMap<&str, usize> = HashMap::new();
            for t in terms {
                if doc_of.get(t.as_str()).copied().unwrap_or(0) <= 1 {
                    *freq.entry(t.as_str()).or_insert(0) += 1;
                }
            }
            let mut ranked: Vec<(&str, usize)> = freq.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            ranked.into_iter().take(8).map(|(t, _)| t.to_string()).collect()
        })
        .collect()
}

fn split_ident(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut prev_lower) = (Vec::new(), String::new(), false);
    for c in s.chars() {
        if c == '_' || c == '-' {
            if !cur.is_empty() { out.push(std::mem::take(&mut cur)); }
            prev_lower = false;
        } else if c.is_ascii_uppercase() && prev_lower {
            if !cur.is_empty() { out.push(std::mem::take(&mut cur)); }
            cur.push(c);
            prev_lower = false;
        } else {
            cur.push(c);
            prev_lower = c.is_ascii_lowercase();
        }
    }
    if !cur.is_empty() { out.push(cur); }
    out.into_iter()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| t.len() > 2 && !ROUTING_STOP.contains(&t.as_str()))
        .collect()
}

pub fn slugify(s: &str) -> String {
    let (mut out, mut dash) = (String::new(), false);
    for c in s.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') { out.pop(); }
    if out.is_empty() { "domain".into() } else { out }
}

pub fn assign_slugs(names: &[String]) -> Vec<String> {
    let mut used = HashSet::new();
    names
        .iter()
        .map(|n| {
            let base = slugify(n);
            let (mut slug, mut i) = (base.clone(), 2);
            while !used.insert(slug.clone()) {
                slug = format!("{base}-{i}");
                i += 1;
            }
            slug
        })
        .collect()
}

pub fn hierarchy_json(units: &[CoarseUnit], names: &[String], parent: &[usize]) -> serde_json::Value {
    let coarse: Vec<serde_json::Value> = units
        .iter()
        .enumerate()
        .map(|(i, u)| serde_json::json!({
            "id": i,
            "name": names.get(i).cloned().unwrap_or_default(),
            "kind": match u.kind { UnitKind::Full => "full", UnitKind::Bucket => "bucket" },
            "files": u.files.len(),
            "fine": u.fine,
        }))
        .collect();
    serde_json::json!({ "coarse": coarse, "parent": parent })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_nesting_alignment_slugs_and_routing_terms() {
        let rels: Vec<String> = ["a/x.ts", "a/y.ts", "root.ts", "b/pay/checkout.ts", "b/billing/invoice.ts"].iter().map(|s| s.to_string()).collect();
        let b = buckets_by_rel(&[0, 1, 2], &rels);
        assert_eq!(b[0].0, "(root)");
        assert_eq!(b[1].0, "a");
        assert_eq!(nest(&[vec![0, 1, 2], vec![1, 2]], &[0, 0, 1]), vec![0, 0]);
        assert_eq!(align_by_files(&[vec![2, 0], vec![1]], &[vec![1], vec![0, 2]]), vec![1, 0]);
        assert_eq!(assign_slugs(&["Core!".into(), "core".into(), "---".into()]), vec!["core", "core-2", "domain"]);

        let u0 = CoarseUnit { kind: UnitKind::Full, files: vec![3], fine: vec![], dir_key: String::new() };
        let u1 = CoarseUnit { kind: UnitKind::Full, files: vec![4], fine: vec![], dir_key: String::new() };
        let terms = routing_terms(&[u0.clone(), u1.clone()], &rels, &[vec!["chargeCard".into()], vec!["sendInvoice".into()]]);
        assert!(terms[0].contains(&"checkout".into()) && !terms[0].contains(&"invoice".into()));
        let budgets = domain_budgets(&[u0, u1], &[0, 0, 0, 50, 0]);
        assert!(budgets[0] >= budgets[1] && budgets[1] >= DOMAIN_BUDGET_MIN && budgets[0] <= DOMAIN_BUDGET_MAX);
        assert_eq!(external_weight(&CodeGraph::from_edges(3, &[(0, 1, 1.0), (1, 2, 0.5)]), &[0, 1]), 0.5);
    }
}
