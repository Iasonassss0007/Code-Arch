use crate::cache::{ApiGaps, UnmatchedCall};
use crate::freshness::Freshness;
use crate::inventory::Inventory;
use crate::parse::{FileParse, FrontendCall, route_shape};
use crate::query::{LookupOutcome, RouteMap};
use crate::types::FileClass;
use std::collections::{BTreeSet, HashSet};

const WILDCARD: &str = "*";
const HOLE: char = '\u{0}';
const MAX_STRIPPED_PREFIX: usize = 3;
const STATIC_FILE_EXTS: &[&str] = &[
    "json", "js", "mjs", "css", "html", "svg", "png", "jpg", "jpeg", "gif", "webp", "ico", "txt", "md", "xml", "wasm", "pdf", "csv", "woff", "woff2",
];
const LOCAL_HOSTS: &[&str] = &["localhost", "127.0.0.1", "0.0.0.0", "[::1]"];

struct KnownRoute<'a> {
    shape: &'a [String],
    method: Option<&'a str>,
    open: bool,
}

impl KnownRoute<'_> {
    fn accepts(&self, method: Option<&str>) -> bool {
        match (self.method, method) {
            (Some(own), Some(asked)) => own == asked || (own == "GET" && asked == "HEAD"),
            _ => true,
        }
    }
}

struct CallPath {
    shapes: [Vec<String>; 2],
    base: Option<String>,
}

pub fn find(inv: &Inventory, parsed: &[FileParse]) -> ApiGaps {
    let sources = || parsed.iter().filter(|p| inv.get(p.file).class != FileClass::Test);
    let mut routes: Vec<KnownRoute<'_>> = sources()
        .flat_map(|p| &p.routes)
        .map(|r| KnownRoute { shape: if r.shape.is_empty() { &r.segments } else { &r.shape }, method: r.method.as_deref(), open: r.open })
        .collect();
    if routes.is_empty() {
        return ApiGaps::default();
    }
    let prefixes = sources().flat_map(|p| {
        let includes = p.includes.iter().map(|i| (i.prefix.as_slice(), i.external));
        let mounts = p.router_mounts.iter().map(|m| (m.prefix.as_slice(), m.external));
        includes.chain(mounts).chain(p.open_prefixes.iter().map(|o| (o.prefix.as_slice(), o.external)))
    });
    let (shared, unread): (Vec<_>, Vec<_>) = prefixes
        .filter(|(prefix, _)| !prefix.is_empty())
        .partition(|(prefix, _)| routes.iter().any(|r| r.shape.windows(prefix.len()).any(|w| w == *prefix)));
    let shared_with_unread_router: Vec<&[String]> = shared.into_iter().filter(|(_, external)| *external).map(|(prefix, _)| prefix).collect();
    routes.extend(unread.into_iter().map(|(shape, _)| KnownRoute { shape, method: None, open: true }));

    let calls: Vec<(&str, &FrontendCall, CallPath)> = sources()
        .flat_map(|p| p.frontend_calls.iter().map(|c| (inv.get(p.file).rel.as_str(), c)))
        .filter_map(|(file, call)| call_path(call).map(|path| (file, call, path)))
        .collect();
    let candidates: Vec<Vec<&KnownRoute<'_>>> =
        calls.iter().map(|(_, _, path)| routes.iter().filter(|r| path.shapes.iter().any(|s| path_matches(s, r.shape, r.open))).collect()).collect();
    let backend_bases: HashSet<&str> = calls
        .iter()
        .zip(&candidates)
        .filter(|((_, call, path), hits)| hits.iter().any(|r| r.accepts(call.method.as_deref()) && names_part_of(&path.shapes[0], r.shape)))
        .filter_map(|((_, _, path), _)| path.base.as_deref())
        .collect();
    let any_open = routes.iter().any(|r| r.open);

    let mut gaps = ApiGaps { has_routes: true, ..Default::default() };
    for ((file, call, path), hits) in calls.iter().zip(&candidates) {
        let accepted: BTreeSet<&str> = hits.iter().filter_map(|r| r.method).collect();
        if hits.iter().any(|r| r.accepts(call.method.as_deref())) {
            continue;
        }
        let base_is_uncertain = |b: &str| !backend_bases.contains(b) || (any_open && b.starts_with("this."));
        let below_unread_router = || shared_with_unread_router.iter().any(|prefix| path.shapes.iter().any(|s| path_matches(s, prefix, true)));
        let unchecked = path.base.as_deref().is_some_and(base_is_uncertain) || (hits.is_empty() && below_unread_router());
        let list = if unchecked { &mut gaps.unchecked_calls } else { &mut gaps.unmatched_calls };
        list.push(UnmatchedCall {
            file: file.to_string(),
            line: call.line,
            method: call.method.clone(),
            path: call.raw.trim_matches('`').to_string(),
            accepts: accepted.into_iter().map(str::to_string).collect(),
        });
    }
    for list in [&mut gaps.unmatched_calls, &mut gaps.unchecked_calls] {
        list.sort();
        list.dedup();
    }
    gaps
}

fn is_other_host(host: &str) -> bool {
    !host.starts_with(HOLE) && !LOCAL_HOSTS.iter().any(|h| host.starts_with(h))
}

fn client_base(client: &str) -> Option<String> {
    let (text, _) = punch_holes(client);
    match text.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or_default();
            (scheme.contains(HOLE) || !is_other_host(host)).then(|| host.to_string())
        }
        None => Some(client.to_string()),
    }
}

fn call_path(call: &FrontendCall) -> Option<CallPath> {
    let (text, first_expr) = punch_holes(call.raw.trim().trim_matches('`'));
    let mut path = text.split(['?', '#']).next().unwrap_or_default();
    let mut local_origin = None;
    if let Some((scheme, rest)) = path.split_once("://") {
        let host = rest.split('/').next().unwrap_or_default();
        if !scheme.contains(HOLE) && is_other_host(host) {
            return None;
        }
        local_origin = Some(host.to_string());
        path = &rest[host.len()..];
    } else if path.starts_with("//") || path.split('/').next().is_some_and(|head| head.contains(':') && head.len() > 1 && !head.starts_with(':')) {
        return None;
    }
    let base = if let Some(rest) = path.strip_prefix(HOLE) {
        path = rest;
        first_expr
    } else if local_origin.is_some() {
        local_origin
    } else if let Some(client) = &call.client {
        Some(client_base(client)?)
    } else {
        (!path.starts_with('/')).then(String::new)
    };
    let last = path.rsplit('/').next().unwrap_or_default();
    if last.rsplit_once('.').is_some_and(|(_, ext)| STATIC_FILE_EXTS.contains(&ext.to_ascii_lowercase().as_str())) {
        return None;
    }
    let filled: Vec<&str> = path.split('/').map(|seg| if seg.contains(HOLE) || seg.contains('{') { "{x}" } else { seg }).collect();
    let named_only = route_shape(&filled.join("/"));
    let every_part: Vec<String> = filled
        .iter()
        .filter(|seg| !seg.is_empty())
        .flat_map(|seg| Some(route_shape(seg)).filter(|s| !s.is_empty()).unwrap_or_else(|| vec![WILDCARD.to_string()]))
        .collect();
    let is_known = !named_only.is_empty() && (base.is_none() || named_only.iter().any(|s| s != WILDCARD));
    is_known.then_some(CallPath { shapes: [named_only, every_part], base })
}

fn punch_holes(raw: &str) -> (String, Option<String>) {
    let (mut out, mut first_expr, mut rest) = (String::new(), None, raw);
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        out.push(HOLE);
        let body = &rest[start + 2..];
        let mut depth = 1;
        let end = body
            .char_indices()
            .find(|&(_, c)| {
                depth += i32::from(c == '{') - i32::from(c == '}');
                depth == 0
            })
            .map_or(body.len(), |(i, _)| i);
        first_expr.get_or_insert_with(|| body[..end].trim().to_string());
        rest = body.get(end + 1..).unwrap_or_default();
    }
    out.push_str(rest);
    (out, first_expr)
}

fn path_matches(call: &[String], route: &[String], open: bool) -> bool {
    if aligned(call, route, open) {
        return true;
    }
    let under_base_url = (1..route.len()).any(|skip| {
        let tail = &route[skip..];
        let anchored = if call[0] == WILDCARD { shares_literal(call, tail) } else { call[0].eq_ignore_ascii_case(&tail[0]) };
        anchored && aligned(call, tail, open)
    });
    let behind_proxy = || {
        (1..call.len().min(MAX_STRIPPED_PREFIX + 1)).any(|skip| {
            call[..skip].iter().all(|s| s != WILDCARD)
                && route.first().is_some_and(|r| r.eq_ignore_ascii_case(&call[skip]))
                && aligned(&call[skip..], route, open)
        })
    };
    under_base_url || behind_proxy()
}

fn aligned(call: &[String], route: &[String], open: bool) -> bool {
    !route.is_empty()
        && (call.len() == route.len() || (open && call.len() > route.len()))
        && call.iter().zip(route).all(|(c, r)| c == WILDCARD || r == WILDCARD || c.eq_ignore_ascii_case(r))
}

fn shares_literal(call: &[String], route: &[String]) -> bool {
    call.iter().zip(route).any(|(c, r)| c != WILDCARD && c.eq_ignore_ascii_case(r))
}

fn names_part_of(call: &[String], route: &[String]) -> bool {
    call.iter().any(|c| c != WILDCARD && route.iter().any(|r| c.eq_ignore_ascii_case(r)))
}

fn call_line(call: &UnmatchedCall) -> String {
    let verb = call.method.as_deref().unwrap_or("ANY");
    let hint = if call.accepts.is_empty() { String::new() } else { format!("  (route accepts {})", call.accepts.join(", ")) };
    format!("  {}:{}  {verb} {}{hint}\n", call.file, call.line, call.path)
}

fn full_paths(paths: &[String]) -> Vec<&str> {
    let is_tail = |path: &str| paths.iter().any(|other| other.strip_suffix(path).is_some_and(|head| head.ends_with('/')));
    paths.iter().map(String::as_str).filter(|path| !is_tail(path)).collect()
}

pub fn answer(gaps: &ApiGaps, routes: &RouteMap, limit: Option<usize>, fresh: Freshness) -> LookupOutcome {
    let calls = &gaps.unmatched_calls;
    let uncalled: Vec<(&str, &str, Vec<&str>)> = routes
        .iter()
        .flat_map(|(view, entries)| entries.iter().filter(|e| e.callers.is_empty()).map(move |e| (view.as_str(), e.file.as_str(), full_paths(&e.routes))))
        .collect();
    let shown_calls = &calls[..limit.unwrap_or(calls.len()).min(calls.len())];
    let shown_routes = &uncalled[..limit.unwrap_or(uncalled.len()).min(uncalled.len())];
    let unchecked = &gaps.unchecked_calls;
    let shown_unchecked = &unchecked[..limit.unwrap_or(unchecked.len()).min(unchecked.len())];
    let truncated = shown_calls.len() < calls.len() || shown_routes.len() < uncalled.len() || shown_unchecked.len() < unchecked.len();

    let mut payload = serde_json::json!({
        "calls_without_route": shown_calls,
        "calls_without_route_count": calls.len(),
        "routes_without_caller": shown_routes
            .iter()
            .map(|(view, file, paths)| serde_json::json!({"view": view, "file": file, "routes": paths}))
            .collect::<Vec<_>>(),
        "routes_without_caller_count": uncalled.len(),
        "unchecked_calls": shown_unchecked,
        "unchecked_calls_count": unchecked.len(),
        "freshness": fresh.to_json(),
    });
    if truncated {
        payload["truncated"] = serde_json::json!(true);
    }

    let mut text = String::new();
    if !calls.is_empty() {
        text.push_str(&format!("Calls with no matching route found ({}):\n", calls.len()));
        shown_calls.iter().for_each(|c| text.push_str(&call_line(c)));
    }
    if !uncalled.is_empty() {
        text.push_str(&format!("Routes with no caller found ({}):\n", uncalled.len()));
        for (view, file, paths) in shown_routes {
            text.push_str(&format!("  {view}  {file}  [{}]\n", paths.join(", ")));
        }
    }
    if !unchecked.is_empty() {
        text.push_str(&format!("Calls not checked, because another server or router may answer them ({}):\n", unchecked.len()));
        shown_unchecked.iter().for_each(|c| text.push_str(&call_line(c)));
    }
    if truncated {
        text.push_str("... more not shown; raise --limit\n");
    }
    let any_route_called = routes.values().flatten().any(|e| !e.callers.is_empty());
    let miss = if !gaps.has_routes {
        Some("no backend routes in the index, so there is nothing to compare".to_string())
    } else if calls.is_empty() && unchecked.is_empty() && !any_route_called {
        Some("no frontend call in the index matches any route, so there is nothing to compare".to_string())
    } else if calls.is_empty() && uncalled.is_empty() && unchecked.is_empty() {
        Some("no API mismatches found".to_string())
    } else {
        None
    };
    LookupOutcome { freshness: fresh, text, json: payload.to_string(), miss, not_in_index: false }
}
