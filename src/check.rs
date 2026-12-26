//! Import cycle detection and `.codearch.toml` architecture boundary checks.

use crate::cache::BrokenImport;
use crate::freshness::Freshness;
use crate::query::{ImportMap, LookupOutcome};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DenyRule {
    pub from: String,
    pub to: String,
    pub reason: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CheckConfig {
    pub max_cycles: Option<usize>,
    pub deny: Vec<DenyRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundaryViolation {
    pub from: String,
    pub to: String,
    pub rule_from: String,
    pub rule_to: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub ok: bool,
    pub violations: Vec<BoundaryViolation>,
    pub cycles: Vec<Vec<String>>,
    pub max_cycles: Option<usize>,
    pub cycle_limit_exceeded: bool,
    pub baseline: Option<BaselineSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaselineSummary {
    pub accepted_violations: usize,
    pub accepted_cycles: usize,
    pub fixed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedViolation {
    pub from: String,
    pub to: String,
    pub rule_from: String,
    pub rule_to: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Baseline {
    pub violations: BTreeSet<AcceptedViolation>,
    pub cyclic_imports: BTreeMap<String, BTreeSet<String>>,
}

/// Iterative Tarjan SCC over a forward adjacency map (`from -> [deps]`).
/// Returns all strongly connected components of size >= 2 (or self-loops),
/// with each SCC's nodes sorted lexicographically.
pub fn strongly_connected_cycles(forward: &ImportMap) -> Vec<Vec<String>> {
    let mut all_nodes: BTreeSet<&str> = BTreeSet::new();
    for (u, vs) in forward {
        all_nodes.insert(u.as_str());
        for v in vs {
            all_nodes.insert(v.as_str());
        }
    }
    let nodes: Vec<&str> = all_nodes.into_iter().collect();
    let n = nodes.len();
    if n == 0 {
        return Vec::new();
    }
    let id_of: BTreeMap<&str, usize> = nodes.iter().enumerate().map(|(i, &s)| (s, i)).collect();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, vs) in forward {
        if let Some(&ui) = id_of.get(u.as_str()) {
            for v in vs {
                if let Some(&vi) = id_of.get(v.as_str()) {
                    adj[ui].push(vi);
                }
            }
            adj[ui].sort_unstable();
            adj[ui].dedup();
        }
    }

    let mut index = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut sccs: Vec<Vec<usize>> = Vec::new();

    for start in 0..n {
        if indices[start] != usize::MAX {
            continue;
        }
        indices[start] = index;
        lowlink[start] = index;
        index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some((v, next_i)) = call_stack.pop() {
            if next_i < adj[v].len() {
                call_stack.push((v, next_i + 1));
                let w = adj[v][next_i];
                if indices[w] == usize::MAX {
                    indices[w] = index;
                    lowlink[w] = index;
                    index += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w]);
                }
            } else {
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == indices[v] {
                    let mut comp = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    let has_self_loop = comp.len() == 1 && adj[comp[0]].contains(&comp[0]);
                    if comp.len() >= 2 || has_self_loop {
                        comp.sort_unstable();
                        sccs.push(comp);
                    }
                }
            }
        }
    }

    sccs.into_iter()
        .map(|comp| comp.into_iter().map(|i| nodes[i].to_string()).collect())
        .collect()
}

/// Shortest simple cycle starting and ending at `start` restricted to nodes in `allowed`.
fn shortest_cycle_through(
    forward: &ImportMap,
    start: &str,
    allowed: &BTreeSet<&str>,
) -> Option<Vec<String>> {
    let deps = forward.get(start)?;
    let mut parent: BTreeMap<&str, &str> = BTreeMap::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    for dep in deps {
        let d = dep.as_str();
        if d == start {
            return Some(vec![start.to_string(), start.to_string()]);
        }
        if allowed.contains(d) && !parent.contains_key(d) {
            parent.insert(d, start);
            queue.push_back(d);
        }
    }
    while let Some(cur) = queue.pop_front() {
        let Some(nexts) = forward.get(cur) else {
            continue;
        };
        for nxt in nexts {
            let ns = nxt.as_str();
            if ns == start {
                let mut chain = vec![start.to_string()];
                let mut walk = cur;
                let mut rev = Vec::new();
                while walk != start {
                    rev.push(walk.to_string());
                    match parent.get(walk) {
                        Some(&p) => walk = p,
                        None => break,
                    }
                }
                rev.reverse();
                chain.extend(rev);
                chain.push(start.to_string());
                return Some(chain);
            }
            if allowed.contains(ns) && !parent.contains_key(ns) {
                parent.insert(ns, cur);
                queue.push_back(ns);
            }
        }
    }
    None
}

/// Rotate a closed cycle `[a, b, c, a]` so the lexicographically smallest node starts and ends it.
fn canonicalize_cycle(cycle: &[String]) -> Vec<String> {
    if cycle.len() <= 2 {
        return cycle.to_vec();
    }
    let body = &cycle[..cycle.len() - 1];
    let min_pos = body
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.cmp(b.1))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let mut out = Vec::with_capacity(cycle.len());
    out.extend_from_slice(&body[min_pos..]);
    out.extend_from_slice(&body[..min_pos]);
    out.push(out[0].clone());
    out
}

fn cycles_from(forward: &ImportMap, file: &str, allowed: &BTreeSet<&str>) -> BTreeSet<Vec<String>> {
    let mut unique = BTreeSet::new();
    if let Some(deps) = forward.get(file) {
        for dep in deps {
            let d = dep.as_str();
            if d == file {
                unique.insert(vec![file.to_string(), file.to_string()]);
                continue;
            }
            if !allowed.contains(d) {
                continue;
            }
            // BFS from `d` back to `file` inside `allowed` to capture each distinct minimal cycle through `file`.
            let mut parent: BTreeMap<&str, &str> = BTreeMap::new();
            let mut queue: VecDeque<&str> = VecDeque::new();
            parent.insert(d, file);
            queue.push_back(d);
            'bfs: while let Some(cur) = queue.pop_front() {
                let Some(nexts) = forward.get(cur) else {
                    continue;
                };
                for nxt in nexts {
                    let ns = nxt.as_str();
                    if ns == file {
                        let mut rev = Vec::new();
                        let mut walk = cur;
                        while walk != file {
                            rev.push(walk.to_string());
                            match parent.get(walk) {
                                Some(&p) => walk = p,
                                None => break,
                            }
                        }
                        rev.reverse();
                        let mut chain = Vec::with_capacity(rev.len() + 2);
                        chain.push(file.to_string());
                        chain.extend(rev);
                        chain.push(file.to_string());
                        unique.insert(chain);
                        break 'bfs;
                    }
                    if allowed.contains(ns) && !parent.contains_key(ns) {
                        parent.insert(ns, cur);
                        queue.push_back(ns);
                    }
                }
            }
        }
    }
    unique
}

/// Detect canonical simple import cycles in `forward` (`from -> [deps]`).
/// When `target` is `Some(path)`, returns only minimal cycles involving `path`.
pub fn find_cycles(forward: &ImportMap, target: Option<&str>) -> Vec<Vec<String>> {
    let sccs = strongly_connected_cycles(forward);
    let mut unique: BTreeSet<Vec<String>> = BTreeSet::new();

    if let Some(file) = target {
        let Some(scc) = sccs.iter().find(|c| c.iter().any(|n| n == file)) else {
            return Vec::new();
        };
        let allowed: BTreeSet<&str> = scc.iter().map(String::as_str).collect();
        unique.extend(cycles_from(forward, file, &allowed));
    } else {
        for scc in &sccs {
            let allowed: BTreeSet<&str> = scc.iter().map(String::as_str).collect();
            for node in scc {
                if let Some(cyc) = shortest_cycle_through(forward, node, &allowed) {
                    unique.insert(canonicalize_cycle(&cyc));
                }
            }
        }
    }

    let mut out: Vec<Vec<String>> = unique.into_iter().collect();
    out.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    out
}

pub fn answer_cycles(
    forward: &ImportMap,
    target: Option<&str>,
    limit: Option<usize>,
    fresh: Freshness,
) -> LookupOutcome {
    let mut cycles = find_cycles(forward, target);
    let total = cycles.len();
    let truncated = limit.is_some_and(|cap| cycles.len() > cap);
    if let Some(cap) = limit {
        cycles.truncate(cap);
    }
    let mut payload = serde_json::json!({
        "cycles": cycles,
        "count": total,
        "freshness": fresh.to_json(),
    });
    if let Some(t) = target {
        payload["file"] = serde_json::json!(t);
    }
    if truncated {
        payload["total"] = serde_json::json!(total);
        payload["truncated"] = serde_json::json!(true);
    }
    let json = payload.to_string();
    let miss = (total == 0).then(|| match target {
        Some(t) => format!("no import cycles involving '{t}'"),
        None => "no import cycles found".to_string(),
    });
    let mut text = if miss.is_some() {
        String::new()
    } else {
        cycles
            .iter()
            .map(|c| format!("{}\n", c.join(" -> ")))
            .collect()
    };
    if truncated {
        text.push_str(&format!("... and {} more ({total} total)\n", total - cycles.len()));
    }
    LookupOutcome { freshness: fresh, text, json, miss, not_in_index: false }
}

pub fn answer_broken_imports(
    broken: &[BrokenImport],
    analyzed: &BTreeSet<String>,
    target: Option<&str>,
    limit: Option<usize>,
    fresh: Freshness,
) -> LookupOutcome {
    let matching: Vec<&BrokenImport> = broken.iter().filter(|b| target.is_none_or(|t| b.file == t)).collect();
    let total = matching.len();
    let shown = &matching[..limit.unwrap_or(total).min(total)];
    let mut payload = serde_json::json!({
        "broken": shown,
        "count": total,
        "freshness": fresh.to_json(),
    });
    if let Some(t) = target {
        payload["file"] = serde_json::json!(t);
    }
    let mut text: String = shown.iter().map(|b| format!("{}:{}  {}\n", b.file, b.line, b.specifier)).collect();
    if shown.len() < total {
        payload["truncated"] = serde_json::json!(true);
        text.push_str(&format!("... and {} more ({total} total)\n", total - shown.len()));
    }
    let not_in_index = target.is_some_and(|t| !analyzed.contains(t));
    let miss = (total == 0).then(|| match target {
        Some(t) if not_in_index => format!("'{t}' is not in the index"),
        Some(t) => format!("no broken imports in '{t}'"),
        None => "no broken imports found".to_string(),
    });
    LookupOutcome { freshness: fresh, text, json: payload.to_string(), miss, not_in_index }
}

/// Glob matcher for forward-slash repo-relative paths.
/// Supports `**` (zero or more path segments), `*` (within one segment), `?` (one non-`/` char),
/// and trailing `/` shorthand (`src/ui/` == `src/ui/**`).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let norm_pat = pattern.replace('\\', "/");
    let norm_pat = norm_pat.strip_prefix("./").unwrap_or(&norm_pat);
    let expanded = if norm_pat.ends_with('/') {
        format!("{norm_pat}**")
    } else {
        norm_pat.to_string()
    };
    let norm_path = path.replace('\\', "/");
    let norm_path = norm_path.strip_prefix("./").unwrap_or(&norm_path);
    let p_segs: Vec<&str> = expanded.split('/').filter(|s| !s.is_empty()).collect();
    let t_segs: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();
    match_segments(&p_segs, &t_segs)
}

fn match_segments(p: &[&str], t: &[&str]) -> bool {
    let (m, n) = (p.len(), t.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if p[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if p[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if dp[i - 1][j - 1] && match_single_segment(p[i - 1], t[j - 1]) {
                dp[i][j] = true;
            }
        }
    }
    dp[m][n]
}

fn match_single_segment(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Return a copy of `forward` with TypeScript type-only edges removed so cycle checks
/// report only runtime circular dependencies by default.
pub fn strip_type_only_edges(forward: &ImportMap, type_only: &BTreeMap<String, Vec<String>>) -> ImportMap {
    if type_only.is_empty() {
        return forward.clone();
    }
    forward
        .iter()
        .map(|(from, deps)| {
            let filtered = match type_only.get(from) {
                Some(skip) => deps.iter().filter(|d| !skip.contains(d)).cloned().collect(),
                None => deps.clone(),
            };
            (from.clone(), filtered)
        })
        .collect()
}

/// Evaluate `.codearch.toml` boundary rules and `max_cycles` against `forward` (`from -> [deps]`).
pub fn evaluate(forward: &ImportMap, cfg: &CheckConfig) -> CheckReport {
    evaluate_with_cycle_graph(forward, forward, cfg)
}

/// Evaluate boundary rules on `forward` and `max_cycles` on `cycle_graph` (which may exclude type-only edges).
pub fn evaluate_with_cycle_graph(forward: &ImportMap, cycle_graph: &ImportMap, cfg: &CheckConfig) -> CheckReport {
    let mut violations = Vec::new();
    for (from, deps) in forward {
        for to in deps {
            for rule in &cfg.deny {
                if glob_match(&rule.from, from) && glob_match(&rule.to, to) {
                    violations.push(BoundaryViolation {
                        from: from.clone(),
                        to: to.clone(),
                        rule_from: rule.from.clone(),
                        rule_to: rule.to.clone(),
                        reason: rule.reason.clone(),
                    });
                }
            }
        }
    }
    violations.sort_by(|a, b| {
        (&a.from, &a.to, &a.rule_from, &a.rule_to).cmp(&(&b.from, &b.to, &b.rule_from, &b.rule_to))
    });
    let cycles = if cfg.max_cycles.is_some() {
        find_cycles(cycle_graph, None)
    } else {
        Vec::new()
    };
    let cycle_limit_exceeded = cfg.max_cycles.is_some_and(|max| cycles.len() > max);
    let ok = violations.is_empty() && !cycle_limit_exceeded;
    CheckReport {
        ok,
        violations,
        cycles,
        max_cycles: cfg.max_cycles,
        cycle_limit_exceeded,
        baseline: None,
    }
}

pub fn baseline_path(repo: &Path, config: Option<&Path>) -> PathBuf {
    config_path(repo, config).with_extension("baseline.json")
}

pub fn load_baseline(path: &Path) -> Result<Option<Baseline>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let parsed = serde_json::from_str(text.trim_start_matches('\u{feff}'));
    parsed.map(Some).map_err(|e| format!("{} is not a valid baseline ({e}); run codearch check --update-baseline to write it again", path.display()))
}

pub fn save_baseline(path: &Path, report: &CheckReport, cycle_graph: &ImportMap) -> Result<Baseline, String> {
    let baseline = Baseline {
        violations: report.violations.iter().map(accepted).collect(),
        cyclic_imports: if report.max_cycles.is_some() { cyclic_imports(cycle_graph) } else { BTreeMap::new() },
    };
    let text = serde_json::to_string_pretty(&baseline).map_err(|e| e.to_string())?;
    crate::cache::write_atomic(path, &format!("{text}\n")).map_err(|e| format!("{e:#}"))?;
    Ok(baseline)
}

fn accepted(v: &BoundaryViolation) -> AcceptedViolation {
    AcceptedViolation { from: v.from.clone(), to: v.to.clone(), rule_from: v.rule_from.clone(), rule_to: v.rule_to.clone() }
}

fn cyclic_imports(graph: &ImportMap) -> BTreeMap<String, BTreeSet<String>> {
    let mut imports = BTreeMap::new();
    for scc in strongly_connected_cycles(graph) {
        let members: BTreeSet<&String> = scc.iter().collect();
        for file in &scc {
            let inside = graph.get(file).into_iter().flatten().filter(|dep| members.contains(dep));
            imports.insert(file.clone(), inside.cloned().collect());
        }
    }
    imports
}

fn new_cycles(graph: &ImportMap, baseline: &Baseline) -> Vec<Vec<String>> {
    let mut found: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut covered: BTreeSet<(String, String)> = BTreeSet::new();
    for scc in strongly_connected_cycles(graph) {
        let members: BTreeSet<&str> = scc.iter().map(String::as_str).collect();
        for file in &scc {
            let is_new = |dep: &String| {
                members.contains(dep.as_str())
                    && !baseline.accepts_import(file, dep)
                    && !covered.contains(&(file.clone(), dep.clone()))
            };
            let new_deps: BTreeSet<String> = graph.get(file).into_iter().flatten().filter(|dep| is_new(dep)).cloned().collect();
            if new_deps.is_empty() {
                continue;
            }
            for cycle in cycles_from(graph, file, &members) {
                if new_deps.contains(&cycle[1]) {
                    covered.extend(cycle.windows(2).map(|pair| (pair[0].clone(), pair[1].clone())));
                    found.insert(canonicalize_cycle(&cycle));
                }
            }
        }
    }
    let mut cycles: Vec<Vec<String>> = found.into_iter().collect();
    cycles.sort_by_key(Vec::len);
    cycles
}

impl Baseline {
    fn accepts_import(&self, from: &str, to: &str) -> bool {
        self.cyclic_imports.get(from).is_some_and(|deps| deps.contains(to))
    }
}

pub fn apply_baseline(mut report: CheckReport, baseline: &Baseline, cycle_graph: &ImportMap) -> CheckReport {
    let found: BTreeSet<AcceptedViolation> = report.violations.iter().map(accepted).collect();
    let mut fixed = baseline.violations.difference(&found).count();
    let violations_before = report.violations.len();
    report.violations.retain(|v| !baseline.violations.contains(&accepted(v)));

    let is_accepted = |cycle: &&Vec<String>| cycle.windows(2).all(|pair| baseline.accepts_import(&pair[0], &pair[1]));
    let accepted_cycles = report.cycles.iter().filter(is_accepted).count();
    if report.max_cycles.is_some() {
        let current = cyclic_imports(cycle_graph);
        let still_cyclic = |from: &str, to: &String| current.get(from).is_some_and(|deps| deps.contains(to));
        fixed += baseline.cyclic_imports.iter().map(|(from, deps)| deps.iter().filter(|to| !still_cyclic(from, to)).count()).sum::<usize>();
        report.cycles = new_cycles(cycle_graph, baseline);
    }
    report.cycle_limit_exceeded &= !report.cycles.is_empty();
    report.ok = report.violations.is_empty() && !report.cycle_limit_exceeded;
    report.baseline = Some(BaselineSummary { accepted_violations: violations_before - report.violations.len(), accepted_cycles, fixed });
    report
}

pub fn check_text(report: &CheckReport) -> String {
    check_text_limited(report, None)
}

pub fn check_text_limited(report: &CheckReport, limit: Option<usize>) -> String {
    let mut out = String::new();
    if !report.violations.is_empty() {
        let total = report.violations.len();
        let shown = limit.map_or(total, |cap| cap.min(total));
        out.push_str(&format!("{}oundary violations ({total}):\n", if report.baseline.is_some() { "New b" } else { "B" }));
        for v in &report.violations[..shown] {
            let reason = v.reason.as_deref().map(|r| format!(" — {r}")).unwrap_or_default();
            out.push_str(&format!(
                "  {} -> {}  [deny: {} -> {}]{reason}\n",
                v.from, v.to, v.rule_from, v.rule_to
            ));
        }
        if shown < total {
            out.push_str(&format!("  ... and {} more ({total} total)\n", total - shown));
        }
    }
    if report.cycle_limit_exceeded {
        let total = report.cycles.len();
        let shown = limit.map_or(total, |cap| cap.min(total));
        let max = report.max_cycles.unwrap_or(0);
        out.push_str(&match report.baseline {
            Some(b) => format!("New import cycles ({total}, plus {} accepted, max allowed: {max}):\n", b.accepted_cycles),
            None => format!("Import cycles ({total}, max allowed: {max}):\n"),
        });
        for c in &report.cycles[..shown] {
            out.push_str(&format!("  {}\n", c.join(" -> ")));
        }
        if shown < total {
            out.push_str(&format!("  ... and {} more ({total} total)\n", total - shown));
        }
    }
    if report.ok {
        let cyc_note = match report.max_cycles {
            Some(_) if report.baseline.is_some_and(|b| b.accepted_cycles > 0) => format!(", {} new cycle(s)", report.cycles.len()),
            Some(max) => format!(", {} cycle(s) <= max {max}", report.cycles.len()),
            None => String::new(),
        };
        let new = if report.baseline.is_some() { "new " } else { "" };
        out.push_str(&format!("ok (0 {new}boundary violations{cyc_note})\n"));
    }
    if let Some(b) = report.baseline {
        out.push_str(&format!("baseline accepts {} violation(s) and {} cycle(s)\n", b.accepted_violations, b.accepted_cycles));
        if b.fixed > 0 {
            out.push_str(&format!("{} baseline entries are fixed; run codearch check --update-baseline to remove them\n", b.fixed));
        }
    }
    out
}

pub fn check_json(report: &CheckReport, fresh: &Freshness) -> String {
    check_json_limited(report, None, fresh)
}

pub fn check_json_limited(report: &CheckReport, limit: Option<usize>, fresh: &Freshness) -> String {
    let total_v = report.violations.len();
    let v_truncated = limit.is_some_and(|cap| total_v > cap);
    let shown_v = limit.map_or(total_v, |cap| cap.min(total_v));
    let violations: Vec<serde_json::Value> = report.violations[..shown_v]
        .iter()
        .map(|v| {
            let mut obj = serde_json::json!({
                "from": v.from,
                "to": v.to,
                "rule": {"from": v.rule_from, "to": v.rule_to},
            });
            if let Some(r) = &v.reason {
                obj["reason"] = serde_json::json!(r);
            }
            obj
        })
        .collect();
    let mut payload = serde_json::json!({
        "ok": report.ok,
        "violations": violations,
        "freshness": fresh.to_json(),
    });
    if let Some(b) = report.baseline {
        payload["baseline"] = serde_json::json!({
            "accepted_violations": b.accepted_violations,
            "accepted_cycles": b.accepted_cycles,
            "fixed": b.fixed,
        });
    }
    let mut c_truncated = false;
    if let Some(max) = report.max_cycles {
        let total_c = report.cycles.len();
        c_truncated = limit.is_some_and(|cap| total_c > cap);
        let shown_c = limit.map_or(total_c, |cap| cap.min(total_c));
        payload["max_cycles"] = serde_json::json!(max);
        payload["cycles"] = serde_json::json!(&report.cycles[..shown_c]);
        payload["cycle_limit_exceeded"] = serde_json::json!(report.cycle_limit_exceeded);
        if c_truncated {
            payload["total_cycles"] = serde_json::json!(total_c);
        }
    }
    if v_truncated {
        payload["total_violations"] = serde_json::json!(total_v);
    }
    if v_truncated || c_truncated {
        payload["truncated"] = serde_json::json!(true);
    }
    payload.to_string()
}

fn config_path(repo: &Path, explicit: Option<&Path>) -> PathBuf {
    explicit.map_or_else(|| repo.join(".codearch.toml"), PathBuf::from)
}

/// Load `.codearch.toml` from `path` (or `<repo>/.codearch.toml` when `explicit` is `None`).
pub fn load_config(repo: &Path, explicit: Option<&Path>) -> Result<CheckConfig, String> {
    let path = config_path(repo, explicit);
    let text = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "no config file at {}; create .codearch.toml with `max_cycles = 0` and/or `[[deny]]` (`from = \"src/ui/**\"`, `to = \"src/db/**\"`), or pass --config <path>",
            path.display()
        )
    })?;
    parse_config(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Minimal zero-dependency parser for `.codearch.toml`:
/// - `max_cycles = <usize>`
/// - `[[deny]]` tables with `from`, `to`, optional `reason`
/// - `deny = [{ from = "...", to = "...", reason = "..." }, ...]` (single- or multi-line)
pub fn parse_config(src: &str) -> Result<CheckConfig, String> {
    let mut cfg = CheckConfig::default();
    let cleaned = strip_toml_comments(src);
    let lines: Vec<&str> = cleaned.lines().collect();
    let mut i = 0usize;
    let mut cur_deny: Option<DenyRule> = None;

    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() {
            continue;
        }
        if line == "[[deny]]" {
            if let Some(rule) = cur_deny.take() {
                finish_deny_rule(rule, &mut cfg.deny)?;
            }
            cur_deny = Some(DenyRule::default());
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(rule) = cur_deny.take() {
                finish_deny_rule(rule, &mut cfg.deny)?;
            }
            let section = line.trim_matches(|c| c == '[' || c == ']').trim();
            if section != "check" && section != "rules" {
                return Err(format!("unsupported section '{line}'"));
            }
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(format!("expected 'key = value', got '{line}'"));
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        if let Some(rule) = cur_deny.as_mut() {
            match key {
                "from" => rule.from = parse_toml_string(val)?,
                "to" => rule.to = parse_toml_string(val)?,
                "reason" => rule.reason = Some(parse_toml_string(val)?),
                _ => return Err(format!("unknown key '{key}' inside [[deny]]")),
            }
            continue;
        }

        match key {
            "max_cycles" => {
                let n: usize = val
                    .parse()
                    .map_err(|_| format!("invalid max_cycles integer: '{val}'"))?;
                cfg.max_cycles = Some(n);
            }
            "deny" => {
                let mut buf = val.to_string();
                let mut depth = bracket_delta(&buf);
                while depth > 0 && i < lines.len() {
                    buf.push(' ');
                    buf.push_str(lines[i].trim());
                    depth = bracket_delta(&buf);
                    i += 1;
                }
                if depth != 0 {
                    return Err("unclosed 'deny = [...]' array".to_string());
                }
                for rule in parse_inline_deny_array(&buf)? {
                    finish_deny_rule(rule, &mut cfg.deny)?;
                }
            }
            _ => return Err(format!("unknown config key '{key}'")),
        }
    }
    if let Some(rule) = cur_deny.take() {
        finish_deny_rule(rule, &mut cfg.deny)?;
    }
    Ok(cfg)
}

fn finish_deny_rule(rule: DenyRule, out: &mut Vec<DenyRule>) -> Result<(), String> {
    if rule.from.is_empty() || rule.to.is_empty() {
        return Err("each deny rule requires non-empty 'from' and 'to' glob patterns".to_string());
    }
    out.push(rule);
    Ok(())
}

fn strip_toml_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for ch in line.chars() {
            if let Some(q) = quote {
                out.push(ch);
                if escaped {
                    escaped = false;
                } else if q == '"' && ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            } else if ch == '#' {
                break;
            } else {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                }
                out.push(ch);
            }
        }
        out.push('\n');
    }
    out
}

fn bracket_delta(s: &str) -> i32 {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0i32;
    for ch in s.chars() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else {
            match ch {
                '"' | '\'' => quote = Some(ch),
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
        }
    }
    depth
}

fn parse_toml_string(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return Ok(s[1..s.len() - 1].to_string());
    }
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let mut out = String::with_capacity(s.len() - 2);
        let mut chars = s[1..s.len() - 1].chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return Err(format!("unterminated escape in {s}")),
                }
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    Err(format!("expected quoted string, got '{s}'"))
}

fn split_top_level(s: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0i32;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else {
            match ch {
                '"' | '\'' => quote = Some(ch),
                '{' | '[' => depth += 1,
                '}' | ']' => depth -= 1,
                c if c == delim && depth == 0 => {
                    parts.push(&s[start..idx]);
                    start = idx + c.len_utf8();
                }
                _ => {}
            }
        }
    }
    parts.push(&s[start..]);
    parts
}

fn parse_inline_deny_array(raw: &str) -> Result<Vec<DenyRule>, String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| format!("expected array '[...]', got '{raw}'"))?;
    let mut out = Vec::new();
    for item in split_top_level(inner, ',') {
        let t = item.trim();
        if t.is_empty() {
            continue;
        }
        let body = t
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .ok_or_else(|| format!("expected inline table '{{ ... }}', got '{t}'"))?;
        let mut rule = DenyRule::default();
        for pair in split_top_level(body, ',') {
            let p = pair.trim();
            if p.is_empty() {
                continue;
            }
            let (k, v) = p
                .split_once('=')
                .ok_or_else(|| format!("expected 'key = value' in inline table, got '{p}'"))?;
            match k.trim() {
                "from" => rule.from = parse_toml_string(v)?,
                "to" => rule.to = parse_toml_string(v)?,
                "reason" => rule.reason = Some(parse_toml_string(v)?),
                other => return Err(format!("unknown key '{other}' in deny rule")),
            }
        }
        out.push(rule);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(edges: &[(&str, &[&str])]) -> ImportMap {
        edges
            .iter()
            .map(|(k, vs)| ((*k).to_string(), vs.iter().map(|s| (*s).to_string()).collect()))
            .collect()
    }

    #[test]
    fn glob_match_supports_double_star_single_star_question_and_dir_prefix() {
        assert!(glob_match("src/ui/**", "src/ui/Button.tsx"));
        assert!(glob_match("src/ui/**", "src/ui/nested/deep/Card.tsx"));
        assert!(!glob_match("src/ui/**", "src/ui_extra/Button.tsx"));
        assert!(glob_match("src/ui/*.ts", "src/ui/a.ts"));
        assert!(!glob_match("src/ui/*.ts", "src/ui/nested/a.ts"));
        assert!(glob_match("src/**/db/*.py", "src/db/models.py"));
        assert!(glob_match("src/**/db/*.py", "src/api/v1/db/models.py"));
        assert!(glob_match("src/a?.ts", "src/a1.ts"));
        assert!(!glob_match("src/a?.ts", "src/a12.ts"));
        assert!(glob_match("src/db/", "src/db/pool.ts"));
    }

    #[test]
    fn cycles_finds_global_and_per_file_minimal_cycles() {
        let g = map(&[
            ("a.ts", &["b.ts", "leaf.ts"]),
            ("b.ts", &["c.ts"]),
            ("c.ts", &["a.ts"]),
            ("x.ts", &["y.ts"]),
            ("y.ts", &["x.ts"]),
            ("leaf.ts", &[]),
        ]);
        let all = find_cycles(&g, None);
        assert_eq!(
            all,
            vec![
                vec!["x.ts".to_string(), "y.ts".to_string(), "x.ts".to_string()],
                vec!["a.ts".to_string(), "b.ts".to_string(), "c.ts".to_string(), "a.ts".to_string()],
            ]
        );
        let only_b = find_cycles(&g, Some("b.ts"));
        assert_eq!(only_b, vec![vec!["b.ts", "c.ts", "a.ts", "b.ts"]]);
        assert!(find_cycles(&g, Some("leaf.ts")).is_empty());
    }

    #[test]
    fn parse_config_supports_table_array_and_inline_deny_syntax() {
        let toml = r#"
# Architecture rules
max_cycles = 0

deny = [
  { from = 'src/domain/**', to = 'src/infra/**' },
]

[[deny]]
from = "src/ui/**"
to = "src/db/**"
reason = "UI must not import DB"
"#;
        let cfg = parse_config(toml).unwrap();
        assert_eq!(cfg.max_cycles, Some(0));
        assert_eq!(cfg.deny.len(), 2);
        assert_eq!(cfg.deny[0].from, "src/domain/**");
        assert_eq!(cfg.deny[0].to, "src/infra/**");
        assert_eq!(cfg.deny[0].reason, None);
        assert_eq!(cfg.deny[1].from, "src/ui/**");
        assert_eq!(cfg.deny[1].to, "src/db/**");
        assert_eq!(cfg.deny[1].reason.as_deref(), Some("UI must not import DB"));

        assert!(parse_config("[[deny]]\nfrom = \"a/**\"\n").is_err());
        assert!(parse_config("max_cycles = nope\n").is_err());
    }

    #[test]
    fn evaluate_flags_boundary_violations_and_cycle_cap() {
        let g = map(&[
            ("src/ui/page.ts", &["src/db/client.ts", "src/ui/btn.ts"]),
            ("src/ui/btn.ts", &["src/ui/page.ts"]),
        ]);
        let cfg = CheckConfig {
            max_cycles: Some(0),
            deny: vec![DenyRule {
                from: "src/ui/**".into(),
                to: "src/db/**".into(),
                reason: Some("keep UI decoupled".into()),
            }],
        };
        let rep = evaluate(&g, &cfg);
        assert!(!rep.ok);
        assert_eq!(rep.violations.len(), 1);
        assert_eq!(rep.violations[0].from, "src/ui/page.ts");
        assert_eq!(rep.violations[0].to, "src/db/client.ts");
        assert!(rep.cycle_limit_exceeded);
        assert_eq!(rep.cycles.len(), 1);
        let text = check_text(&rep);
        assert!(text.contains("Boundary violations (1):"));
        assert!(text.contains("keep UI decoupled"));
        assert!(text.contains("Import cycles (1, max allowed: 0):"));

        // Bounded check output & self-explanatory missing-config hint.
        let fresh = Freshness {
            state: crate::freshness::State::Fresh,
            index_age_minutes: Some(0),
            changed_count: 0,
            changed: Vec::new(),
            refreshed: false,
            refresh_error: None,
        };
        let mut rep2 = rep.clone();
        rep2.violations.push(BoundaryViolation {
            from: "src/ui/other.ts".into(),
            to: "src/db/client.ts".into(),
            rule_from: "src/ui/**".into(),
            rule_to: "src/db/**".into(),
            reason: None,
        });
        let j: serde_json::Value = serde_json::from_str(&check_json_limited(&rep2, Some(1), &fresh)).unwrap();
        assert_eq!(j["ok"], false);
        assert_eq!(j["violations"].as_array().unwrap().len(), 1);
        assert_eq!(j["total_violations"], 2);
        assert_eq!(j["truncated"], true);

        let missing = load_config(Path::new("nonexistent-codearch-repo-xyz"), None).unwrap_err();
        assert!(missing.contains("max_cycles = 0") && missing.contains("[[deny]]"), "got: {missing}");
    }
}
