//! Cross-language API contracts: URL joins, rare-symbol semantic joins, and route caller joins.

use crate::inventory::Inventory;
use crate::parse::{FileParse, Route};
use crate::types::{FileClass, FileId, SymbolKind};
use std::collections::{HashMap, HashSet};

const COMMON_SHAPE_STEMS: &[&str] = &[
    "get", "set", "list", "find", "run", "init", "main", "call", "exec", "apply",
    "create", "update", "delete", "remove", "add", "handle", "load", "save", "new",
    "index", "test", "setup", "start", "stop", "open", "close", "read", "write",
    "send", "check", "make", "build", "parse", "format", "validate", "process",
    "use", "data", "info", "config", "utils", "helper",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteLink {
    pub view: String,
    pub view_file: FileId,
    pub routes: Vec<String>,
    pub callers: Vec<FileId>,
}

fn cross_ecosystem_pairs(inv: &Inventory, mut files: Vec<FileId>, out: &mut Vec<(FileId, FileId)>, skip: Option<&HashSet<(FileId, FileId)>>) {
    files.sort_unstable();
    files.dedup();
    for (a, &i) in files.iter().enumerate() {
        for &j in &files[a + 1..] {
            if inv.get(i).language.is_backend_only() != inv.get(j).language.is_backend_only()
                && skip.is_none_or(|s| !s.contains(&(i, j)))
            {
                out.push((i, j));
            }
        }
    }
}

pub fn join(inv: &Inventory, parsed: &[FileParse]) -> Vec<(FileId, FileId)> {
    let mut by_url: HashMap<&str, Vec<FileId>> = HashMap::new();
    for p in parsed {
        for u in &p.urls {
            by_url.entry(u.as_str()).or_default().push(p.file);
        }
    }
    let mut urls: Vec<&str> = by_url.keys().copied().collect();
    urls.sort_unstable();
    let mut out = Vec::new();
    for u in urls {
        cross_ecosystem_pairs(inv, by_url.remove(u).unwrap_or_default(), &mut out, None);
    }
    out.sort_unstable();
    out.dedup();
    out
}

pub fn semantic_join(inv: &Inventory, parsed: &[FileParse]) -> Vec<(FileId, FileId)> {
    let common: HashSet<&str> = COMMON_SHAPE_STEMS.iter().copied().collect();
    let url_pairs: HashSet<(FileId, FileId)> = join(inv, parsed).into_iter().collect();
    let mut by_stem: HashMap<String, Vec<FileId>> = HashMap::new();
    for p in parsed {
        let is_backend = inv.get(p.file).language.is_backend_only();
        let stems: HashSet<String> = p
            .symbols
            .iter()
            .filter(|s| matches!(s.kind, SymbolKind::Function | SymbolKind::Class | SymbolKind::Method) && (is_backend || s.exported))
            .map(|s| s.stem_key())
            .filter(|k| k.len() >= 3 && !common.contains(k.as_str()))
            .collect();
        for stem in stems {
            by_stem.entry(stem).or_default().push(p.file);
        }
    }
    let mut pairs = Vec::new();
    for (_, mut files) in by_stem {
        files.sort_unstable();
        files.dedup();
        let backend = files.iter().filter(|&&f| inv.get(f).language.is_backend_only()).count();
        let ts = files.len() - backend;
        if backend > 0 && ts > 0 && backend <= 3 && ts <= 3 {
            cross_ecosystem_pairs(inv, files, &mut pairs, Some(&url_pairs));
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

pub fn route_join(inv: &Inventory, parsed: &[FileParse]) -> Vec<RouteLink> {
    route_join_with_imports(inv, parsed, &[])
}

pub fn route_join_with_imports(inv: &Inventory, parsed: &[FileParse], import_edges: &[(FileId, FileId)]) -> Vec<RouteLink> {
    let routes: Vec<(FileId, &Route)> = parsed
        .iter()
        .filter(|p| inv.get(p.file).class != FileClass::Test)
        .flat_map(|p| p.routes.iter().map(move |r| (p.file, r)))
        .filter(|(_, r)| !r.segments.is_empty())
        .collect();
    if routes.is_empty() {
        return Vec::new();
    }

    let mut first: HashMap<&str, usize> = HashMap::new();
    let nested = routes.iter().filter(|(_, r)| r.segments.len() > 1).count();
    for (_, r) in routes.iter().filter(|(_, r)| r.segments.len() > 1) {
        *first.entry(r.segments[0].as_str()).or_default() += 1;
    }
    let single_seg_roots: HashSet<&str> = routes
        .iter()
        .filter(|(_, r)| r.segments.len() == 1)
        .map(|(_, r)| r.segments[0].as_str())
        .collect();
    let mount: HashSet<&str> = first
        .into_iter()
        .filter(|&(s, n)| n > 1 && n * 2 > nested && (is_api_version_seg(s) || !single_seg_roots.contains(s)))
        .map(|(s, _)| s)
        .collect();

    let mut backend_defs: HashMap<&str, Vec<FileId>> = HashMap::new();
    let mut ts_defs: HashMap<&str, Vec<FileId>> = HashMap::new();
    for p in parsed {
        let is_backend = inv.get(p.file).language.is_backend_only();
        let map = if is_backend { &mut backend_defs } else { &mut ts_defs };
        for s in p.symbols.iter().filter(|s| matches!(s.kind, SymbolKind::Class | SymbolKind::Function | SymbolKind::Method | SymbolKind::Const)) {
            if is_backend && s.kind == SymbolKind::Const {
                continue;
            }
            map.entry(s.name.as_str()).or_default().push(p.file);
        }
    }
    backend_defs.values_mut().for_each(|v| { v.sort_unstable(); v.dedup(); });
    ts_defs.values_mut().for_each(|v| { v.sort_unstable(); v.dedup(); });

    let ts: Vec<&FileParse> = parsed
        .iter()
        .filter(|p| {
            let f = inv.get(p.file);
            f.language.is_js_ts() && f.class != FileClass::Test
        })
        .collect();
    let mut owner: HashMap<&str, Vec<FileId>> = HashMap::new();
    for p in &ts {
        for s in p.symbols.iter().filter(|s| s.kind == SymbolKind::Class) {
            owner.entry(s.name.as_str()).or_default().push(p.file);
        }
    }
    owner.values_mut().for_each(|v| { v.sort_unstable(); v.dedup(); });

    let mut rev_imports: HashMap<FileId, Vec<FileId>> = HashMap::new();
    for &(from, to) in import_edges {
        if from != to {
            rev_imports.entry(to).or_default().push(from);
        }
    }
    let non_test_ts: HashSet<FileId> = ts.iter().map(|p| p.file).collect();
    let parsed_by_file: HashMap<FileId, &FileParse> = ts.iter().map(|p| (p.file, *p)).collect();

    let mut http: HashSet<FileId> = ts.iter().filter(|p| p.http).map(|p| p.file).collect();
    let wrappers: HashSet<FileId> = ts.iter().filter(|p| p.http && is_http_wrapper(&inv.get(p.file).rel, p)).map(|p| p.file).collect();
    if !wrappers.is_empty() {
        for &(from, to) in import_edges {
            if wrappers.contains(&to) && non_test_ts.contains(&from) {
                http.insert(from);
            }
        }
    }
    loop {
        let before = http.len();
        for p in &ts {
            if !http.contains(&p.file)
                && p.extends.iter().any(|b| owner.get(b.as_str()).is_some_and(|fs| fs.len() == 1 && http.contains(&fs[0])))
            {
                http.insert(p.file);
            }
        }
        if http.len() == before {
            break;
        }
    }
    struct CallerEvidence<'a> {
        file: FileId,
        segs: HashSet<&'a str>,
        seqs: Vec<Vec<&'a str>>,
        calls: &'a [crate::parse::FrontendCall],
        is_multi_sdk: bool,
    }
    let callers: Vec<CallerEvidence<'_>> = ts
        .iter()
        .filter(|p| http.contains(&p.file))
        .map(|p| {
            let distinct_handlers: HashSet<&str> = p.frontend_calls.iter().filter_map(|c| c.handler.as_deref()).collect();
            CallerEvidence {
                file: p.file,
                segs: p.url_segments.iter().map(String::as_str).collect(),
                seqs: p.url_segment_seqs.iter().map(|s| s.iter().map(String::as_str).collect()).collect(),
                calls: &p.frontend_calls,
                is_multi_sdk: is_sdk_file(&inv.get(p.file).rel, p, distinct_handlers.len()),
            }
        })
        .collect();

    let strip_mount = |segs: &[String]| -> Vec<String> {
        segs.iter().enumerate().filter(|&(i, s)| !(i == 0 && mount.contains(s.as_str()))).map(|(_, s)| s.clone()).collect()
    };
    let all_keys: HashSet<Vec<String>> = routes.iter().map(|(_, r)| strip_mount(&r.segments)).filter(|k| !k.is_empty()).collect();

    let mut links: HashMap<(String, FileId), (Vec<String>, Vec<FileId>)> = HashMap::new();
    for (route_file, r) in routes {
        let key_owned = strip_mount(&r.segments);
        if key_owned.is_empty() {
            continue;
        }
        let key: Vec<&str> = key_owned.iter().map(String::as_str).collect();
        let core_key = strip_api_version_prefix(&r.segments);
        let lang = inv.get(route_file).language;
        let view_file = if lang.is_python() {
            match backend_defs.get(r.view.as_str()).map(Vec::as_slice) {
                Some([only]) => *only,
                Some(many) if many.contains(&route_file) => route_file,
                _ => continue,
            }
        } else if lang.is_backend_only() {
            let leaf = r.view.rsplit(['.', ':']).next().unwrap_or(r.view.as_str());
            match backend_defs.get(r.view.as_str()).or_else(|| backend_defs.get(leaf)).map(Vec::as_slice) {
                Some([only]) => *only,
                Some(many) if many.contains(&route_file) => route_file,
                _ => route_file,
            }
        } else {
            match ts_defs.get(r.view.as_str()).map(Vec::as_slice) {
                Some([only]) => *only,
                Some(many) if many.contains(&route_file) => route_file,
                _ => route_file,
            }
        };
        let has_param_shape = !r.shape.is_empty() && r.shape.iter().any(|s| s == "*");
        let route_label = if r.segments.len() > key_owned.len() && is_api_version_prefix(&r.segments) {
            if has_param_shape { r.shape.join("/") } else { r.segments.join("/") }
        } else if has_param_shape {
            strip_mount(&r.shape).join("/")
        } else {
            key.join("/")
        };
        let r_shape_core = strip_api_version_prefix(if r.shape.is_empty() { &r.segments } else { &r.shape });
        let entry = links.entry((r.view.clone(), view_file)).or_default();
        entry.0.push(route_label);
        for caller in &callers {
            if caller.file == route_file || caller.file == view_file {
                continue;
            }
            if !caller.calls.is_empty() {
                let mut matched_handlers: Vec<&str> = Vec::new();
                let mut direct_structured_hit = false;
                let mut saw_path_with_other_method = false;
                for fc in caller.calls {
                    let fc_shape = if fc.shape.is_empty() { &fc.segments } else { &fc.shape };
                    let fc_shape_core = strip_api_version_prefix(fc_shape);
                    let fc_core = strip_api_version_prefix(&fc.segments);
                    let base_path_matches = (key.iter().all(|k| fc.segments.iter().any(|s| s == k))
                        || (!core_key.is_empty() && core_key == fc_core))
                        && !shadowed_single(&key, &fc.segments, &all_keys);
                    if !base_path_matches {
                        continue;
                    }
                    let shape_compatible = if !r.shape.is_empty() && !fc.shape.is_empty() {
                        r_shape_core == fc_shape_core
                            || (r.open && starts_with_shape(fc_shape_core, r_shape_core))
                            || (r.shape.iter().all(|s| s != "*")
                                && fc.shape.iter().all(|s| s != "*")
                                && key.iter().all(|k| fc.segments.iter().any(|s| s == k)))
                    } else {
                        true
                    };
                    let method_ok = match (&r.method, &fc.method) {
                        (Some(rm), Some(fm)) => rm == fm,
                        _ => true,
                    };
                    if shape_compatible && method_ok {
                        direct_structured_hit = true;
                        if let Some(h) = fc.handler.as_deref() {
                            matched_handlers.push(h);
                        }
                    } else {
                        saw_path_with_other_method = true;
                    }
                }
                if direct_structured_hit {
                    if caller.is_multi_sdk && !matched_handlers.is_empty() {
                        let sdk_consumers = find_sdk_consumers(
                            caller.file,
                            &matched_handlers,
                            &rev_imports,
                            &non_test_ts,
                            &parsed_by_file,
                        );
                        for c in sdk_consumers {
                            if c != route_file && c != view_file {
                                entry.1.push(c);
                            }
                        }
                        continue;
                    }
                    entry.1.push(caller.file);
                    continue;
                }
                // File has structured HTTP calls to this route path with a different HTTP verb: do not
                // fall back to method-blind string matching.
                if saw_path_with_other_method || caller.is_multi_sdk {
                    continue;
                }
            }
            if key.iter().all(|k| caller.segs.contains(k)) && !shadowed(&key, &caller.seqs, &all_keys) {
                entry.1.push(caller.file);
            }
        }
    }

    let mut out: Vec<RouteLink> = links
        .into_iter()
        .map(|((view, view_file), (mut routes, mut callers))| {
            routes.sort();
            routes.dedup();
            callers.sort_unstable();
            callers.dedup();
            RouteLink { view, view_file, routes, callers }
        })
        .collect();
    out.sort_by(|a, b| (a.view_file, &a.view).cmp(&(b.view_file, &b.view)));
    out
}

fn starts_with_shape(call: &[String], route: &[String]) -> bool {
    let fixed = route.iter().rposition(|s| s != "*").map_or(0, |last| last + 1);
    let route = &route[..fixed];
    call.len() >= fixed && call.iter().zip(route).all(|(c, r)| r == "*" || c == r)
}

fn is_sdk_file(rel: &str, parsed: &FileParse, distinct_handlers: usize) -> bool {
    if distinct_handlers < 2 || !parsed.extends.is_empty() {
        return false;
    }
    if parsed.frontend_calls.iter().any(|c| c.sdk_style) {
        return true;
    }
    let low = rel.to_ascii_lowercase();
    low.contains(".gen.")
        || low.contains("sdk")
        || low.contains("openapi")
        || low.contains("generated")
        || low.contains("/client/")
        || low.starts_with("client/")
}

fn is_http_wrapper(rel: &str, parsed: &FileParse) -> bool {
    if !parsed.urls.is_empty() || !parsed.frontend_calls.is_empty() {
        return false;
    }
    if parsed.url_segments.len() <= 2 {
        return true;
    }
    let stem = rel.rsplit('/').next().unwrap_or(rel).split('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(stem.as_str(), "api" | "http" | "client" | "request" | "fetch" | "axios" | "apiclient" | "httpclient")
}

fn is_api_version_seg(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    low == "api"
        || (low.starts_with('v') && low.len() >= 2 && low[1..].bytes().all(|b| b.is_ascii_digit()))
}

fn is_api_version_prefix(segs: &[String]) -> bool {
    segs.first().is_some_and(|s| is_api_version_seg(s))
}

fn strip_api_version_prefix(segs: &[String]) -> &[String] {
    let mut i = 0;
    while i < segs.len() && is_api_version_seg(&segs[i]) {
        i += 1;
    }
    &segs[i..]
}

fn shadowed_single(key: &[&str], segs: &[String], all_keys: &HashSet<Vec<String>>) -> bool {
    all_keys.iter().any(|k2| {
        k2.len() > key.len()
            && k2.iter().zip(key).all(|(x, k)| x == k)
            && k2.iter().all(|x| segs.iter().any(|s| s == x))
    })
}

fn find_sdk_consumers(
    sdk_file: FileId,
    handlers: &[&str],
    rev_imports: &HashMap<FileId, Vec<FileId>>,
    non_test_ts: &HashSet<FileId>,
    parsed_by_file: &HashMap<FileId, &FileParse>,
) -> Vec<FileId> {
    let mut candidates: Vec<(FileId, Vec<String>)> = Vec::new();
    let mut seen: HashSet<FileId> = HashSet::new();
    seen.insert(sdk_file);
    let aliased_handlers = |barrel: &FileParse| -> Vec<String> {
        let mut names = Vec::new();
        for &h in handlers {
            if let Some((cls, method)) = h.split_once('.') {
                for b in &barrel.bindings {
                    if b.imported == cls
                        && let Some(exp) = b.exported.as_deref()
                        && exp != "*"
                        && exp != cls
                    {
                        names.push(format!("{exp}.{method}"));
                    }
                }
            } else {
                for b in &barrel.bindings {
                    if b.imported == h
                        && let Some(exp) = b.exported.as_deref()
                        && exp != "*"
                        && exp != h
                    {
                        names.push(exp.to_string());
                    }
                }
            }
        }
        names
    };
    // Direct importers of the SDK file + 1-hop barrel importers (e.g. `src/client/index.ts` -> `items.tsx`).
    if let Some(direct) = rev_imports.get(&sdk_file) {
        for &imp in direct {
            if seen.insert(imp) && non_test_ts.contains(&imp) {
                candidates.push((imp, Vec::new()));
                let extra = parsed_by_file.get(&imp).map(|p| aliased_handlers(p)).unwrap_or_default();
                if let Some(hop2) = rev_imports.get(&imp) {
                    for &imp2 in hop2 {
                        if seen.insert(imp2) && non_test_ts.contains(&imp2) {
                            candidates.push((imp2, extra.clone()));
                        }
                    }
                }
            }
        }
    }
    let mut matched = Vec::new();
    for (c, extra) in candidates {
        if let Some(p) = parsed_by_file.get(&c)
            && (handlers.iter().any(|h| p.called_names.binary_search_by(|n| n.as_str().cmp(h)).is_ok())
                || extra.iter().any(|h| p.called_names.binary_search(h).is_ok()))
        {
            matched.push(c);
        }
    }
    matched
}

fn shadowed(key: &[&str], seqs: &[Vec<&str>], all_keys: &HashSet<Vec<String>>) -> bool {
    let mut covered = false;
    for s in seqs {
        if !key.iter().all(|k| s.contains(k)) {
            continue;
        }
        covered = true;
        let longer = all_keys.iter().any(|k2| {
            k2.len() > key.len() && k2.iter().zip(key).all(|(x, k)| x == k) && k2.iter().all(|x| s.contains(&x.as_str()))
        });
        if !longer {
            return false;
        }
    }
    covered
}

pub fn routes_markdown(inv: &Inventory, links: &[RouteLink]) -> String {
    let mut s = String::from("# Routes\n");
    for l in links {
        if l.callers.is_empty() {
            s.push_str(&format!(
                "{} @ {} [{}]\n",
                l.view,
                inv.get(l.view_file).rel,
                l.routes.join(", "),
            ));
        } else {
            let callers: Vec<&str> = l.callers.iter().map(|c| inv.get(*c).rel.as_str()).collect();
            s.push_str(&format!(
                "{} @ {} [{}] ← {}\n",
                l.view,
                inv.get(l.view_file).rel,
                l.routes.join(", "),
                callers.join(", ")
            ));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{Parsers, normalize_url, parse_one};
    use crate::types::{FileRecord, Language, Symbol};

    fn parse_files(files: &[(&str, Language, &str)]) -> (Inventory, Vec<FileParse>) {
        let inv = Inventory {
            root: ".".into(),
            files: files
                .iter()
                .enumerate()
                .map(|(id, (rel, language, _))| FileRecord { id, rel: (*rel).into(), abs: (*rel).into(), language: *language, bytes: 100, loc: 10, class: FileClass::Source })
                .collect(),
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        };
        let mut p = Parsers::new();
        let parsed = files.iter().enumerate().map(|(i, (_, l, src))| parse_one(&mut p, i, *l, src)).collect();
        (inv, parsed)
    }

    #[test]
    fn url_and_semantic_contract_rules() {
        assert_eq!(normalize_url("/api/users?p=2#t").as_deref(), Some("api/users"));
        assert_eq!(normalize_url("/health"), None);
        let (inv, parsed) = parse_files(&[
            ("ui/api.ts", Language::Ts, "export function createUser() { fetch('/api/users/42'); }\nexport function syncCart() {}\nfunction internalThing() {}\nexport function run() {}\n"),
            ("be/srv.py", Language::Python, "@app.get('/api/users/<int:id>')\ndef create_user(): pass\ndef sync_cart(): pass\ndef internal_thing(): pass\ndef run(): pass\n"),
            ("ui/other.tsx", Language::Tsx, "export function syncCart() { fetch('/api/users/1'); }\n"),
        ]);
        assert_eq!(join(&inv, &parsed), vec![(0, 1), (1, 2)]);
        assert!(semantic_join(&inv, &parsed).is_empty(), "already paired by URL");

        let mut sym_parsed = vec![
            FileParse { file: 0, symbols: vec![Symbol { name: "chargeOrder".into(), kind: SymbolKind::Function, exported: true, line: 1 }], ..Default::default() },
            FileParse { file: 1, symbols: vec![Symbol { name: "charge_order".into(), kind: SymbolKind::Function, exported: false, line: 1 }], ..Default::default() },
        ];
        assert_eq!(semantic_join(&inv, &sym_parsed), vec![(0, 1)]);
        sym_parsed[0].symbols[0].exported = false;
        assert!(semantic_join(&inv, &sym_parsed).is_empty());
    }

    #[test]
    fn route_join_mount_inheritance_tests_ambiguity_and_shadowing() {
        let (mut inv, parsed) = parse_files(&[
            ("src/urls.py", Language::Python, "router.register(r'tags', TagViewSet)\nurlpatterns = [re_path(r'^api/', include([re_path('^documents/', include([re_path('^bulk_edit/', BulkEditView.as_view()), re_path('^chat/', ChatView.as_view())])), path('documents/', DocView.as_view()), path('ambig/', AmbigView.as_view())]))]\n"),
            ("src/views.py", Language::Python, "class TagViewSet: ...\nclass BulkEditView: ...\nclass DocView: ...\nclass ChatView: ...\nclass AmbigView: ...\n"),
            ("src/dup.py", Language::Python, "class AmbigView: ...\n"),
            ("ui/abs.ts", Language::Ts, "export abstract class Abs { constructor(private http: HttpClient) {} }\n"),
            ("ui/tag.ts", Language::Ts, "export class TagSvc extends Abs { resourceName = 'tags' }\n"),
            ("ui/chat.ts", Language::Ts, "export class ChatSvc extends Abs { ask() { return this.http.post(`${base}documents/chat/`, {}) } }\n"),
            ("ui/doc.ts", Language::Ts, "export class DocSvc extends Abs { resourceName = 'documents' }\n"),
            ("ui/test.spec.ts", Language::Ts, "fetch('/api/tags/')\n"),
        ]);
        inv.files[7].class = FileClass::Test;
        let links = route_join(&inv, &parsed);
        let callers = |view: &str| -> Vec<String> {
            links.iter().find(|l| l.view == view).map(|l| l.callers.iter().map(|c| inv.get(*c).rel.clone()).collect()).unwrap_or_default()
        };
        assert_eq!(callers("TagViewSet"), vec!["ui/tag.ts"]);
        assert_eq!(callers("ChatView"), vec!["ui/chat.ts"]);
        assert_eq!(callers("DocView"), vec!["ui/doc.ts"]);
        assert!(callers("AmbigView").is_empty());
        assert!(routes_markdown(&inv, &links).contains("TagViewSet @ src/views.py ["));
    }
}
