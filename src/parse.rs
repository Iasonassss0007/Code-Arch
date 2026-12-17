//! Stage 2 — Parse: tree-sitter extraction of symbols, imports, URLs, and routes.

use crate::inventory::Inventory;
use crate::types::{FileId, Language, RawRef, Symbol, SymbolKind};
use rayon::prelude::*;
use std::collections::HashMap;
use tree_sitter::{Node, Parser};

pub const DJANGO_INCLUDE_MARKER: &str = "django-include:";
const IMPORT_NODES: &[&str] = &["import_statement", "export_statement"];
const IMPORT_CALLS: &[&str] = &["require", "import"];
const EXPORT_NODE: &str = "export_statement";
const PY_SKIPPED_NAMES: &[&str] = &["__init__"];
const MAX_DEPTH: usize = 400;
const MAX_ROUTE_LITERAL: usize = 120;
const HTTP_MARKERS: &[&str] = &["HttpClient", "this.http.", "fetch(", "$fetch(", "ofetch", "axios", "ky.", "useFetch("];
const HTTP_GET_RECEIVERS: &[&str] = &["http", "axios", "api", "client", "fetch", "ky", "request"];
const ROUTER_PATH_KEYS: &[&str] = &["path", "redirectTo", "routerLink"];
const NON_REQUEST_METHODS: &[&str] = &[
    "navigate", "navigateByUrl", "getElementById", "querySelector",
    "addControl", "removeControl", "setControl", "replace",
];
const SYMBOL_NODES: &[(&str, SymbolKind)] = &[
    ("function_declaration", SymbolKind::Function),
    ("generator_function_declaration", SymbolKind::Function),
    ("function_signature", SymbolKind::Function),
    ("class_declaration", SymbolKind::Class),
    ("abstract_class_declaration", SymbolKind::Class),
    ("interface_declaration", SymbolKind::Interface),
    ("type_alias_declaration", SymbolKind::TypeAlias),
    ("enum_declaration", SymbolKind::Enum),
    ("method_definition", SymbolKind::Method),
    ("method_signature", SymbolKind::Method),
    ("variable_declarator", SymbolKind::Const),
    ("function_definition", SymbolKind::Function),
    ("class_definition", SymbolKind::Class),
];

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileParse {
    pub file: FileId,
    pub symbols: Vec<Symbol>,
    pub refs: Vec<RawRef>,
    pub urls: Vec<String>,
    #[serde(default)]
    pub routes: Vec<Route>,
    #[serde(default)]
    pub url_segments: Vec<String>,
    #[serde(default)]
    pub url_segment_seqs: Vec<Vec<String>>,
    #[serde(default)]
    pub http: bool,
    #[serde(default)]
    pub extends: Vec<String>,
    #[serde(default)]
    pub py_members: Vec<RawRef>,
    #[serde(default)]
    pub includes: Vec<RouteInclude>,
    #[serde(default)]
    pub router_mounts: Vec<RouterMount>,
    pub partial: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Route {
    pub segments: Vec<String>,
    pub view: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RouteInclude {
    pub segments: Vec<String>,
    pub module: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RouterMount {
    pub segments: Vec<String>,
    pub target: String,
}

pub struct Parsers {
    ts: Parser,
    js: Parser,
    py: Parser,
}

impl Parsers {
    pub fn new() -> Parsers {
        let (mut ts, mut js, mut py) = (Parser::new(), Parser::new(), Parser::new());
        let _ = ts.set_language(&tree_sitter_typescript::LANGUAGE_TSX.into());
        let _ = js.set_language(&tree_sitter_javascript::LANGUAGE.into());
        let _ = py.set_language(&tree_sitter_python::LANGUAGE.into());
        Parsers { ts, js, py }
    }

    fn for_language(&mut self, l: Language) -> &mut Parser {
        match l {
            Language::Ts | Language::Tsx | Language::Vue | Language::Svelte => &mut self.ts,
            Language::Js | Language::Jsx => &mut self.js,
            Language::Python => &mut self.py,
        }
    }
}

impl Default for Parsers {
    fn default() -> Self {
        Parsers::new()
    }
}

fn node_text<'a>(node: Node, src: &'a str) -> Option<&'a str> {
    node.utf8_text(src.as_bytes()).ok()
}

fn sort_dedup<T: Ord>(v: &mut Vec<T>) {
    v.sort();
    v.dedup();
}

pub fn parse_all_cached(
    inv: &Inventory,
    files: &mut HashMap<String, crate::cache::StoredFile>,
) -> Vec<FileParse> {
    let need: Vec<FileId> = inv
        .files
        .iter()
        .filter(|f| files.get(&f.rel).is_none_or(|e| e.parse_hash != e.hash))
        .map(|f| f.id)
        .collect();
    if std::env::var_os("CODEARCH_TIME").is_some() {
        eprintln!("time parse-cache     hits={} miss={}", inv.len() - need.len(), need.len());
    }
    let fresh: Vec<(FileId, FileParse, String)> = need
        .par_iter()
        .map_init(Parsers::new, |parsers, &id| {
            let f = inv.get(id);
            let text = std::fs::read_to_string(&f.abs).unwrap_or_default();
            let mut parsed = parse_one(parsers, id, f.language, &text);
            parsed.file = id;
            (id, parsed, crate::cache::sha_hex(text.as_bytes()))
        })
        .collect();
    for (id, parsed, hash) in fresh {
        if let Some(entry) = files.get_mut(&inv.get(id).rel) {
            entry.parse = parsed;
            entry.parse_hash = hash.clone();
            entry.hash = hash;
        }
    }
    inv.files
        .iter()
        .map(|f| {
            let mut p = files.get(&f.rel).map(|e| e.parse.clone()).unwrap_or_default();
            p.file = f.id;
            p
        })
        .collect()
}

fn parse_sfc(parsers: &mut Parsers, id: FileId, src: &str) -> FileParse {
    let mut out = FileParse { file: id, ..Default::default() };
    for (lang, body) in script_blocks(src) {
        let one = parse_one(parsers, id, lang, &body);
        out.refs.extend(one.refs);
        out.symbols.extend(one.symbols);
        out.urls.extend(one.urls);
        out.url_segments.extend(one.url_segments);
        out.url_segment_seqs.extend(one.url_segment_seqs);
        out.extends.extend(one.extends);
        out.http |= one.http;
        out.partial |= one.partial;
    }
    sort_dedup(&mut out.urls);
    sort_dedup(&mut out.url_segments);
    sort_dedup(&mut out.url_segment_seqs);
    out
}

fn script_blocks(src: &str) -> Vec<(Language, String)> {
    let (lower, bytes, mut out, mut search) = (src.to_ascii_lowercase(), src.as_bytes(), Vec::new(), 0);
    while search < src.len() {
        let Some(rel) = lower[search..].find("<script") else { break };
        let start = search + rel;
        let after = start + "<script".len();
        if !matches!(bytes.get(after).copied(), Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')) {
            search = after;
            continue;
        }
        let Some(gt) = src[after..].find('>') else { break };
        let tag_end = after + gt;
        let body_start = tag_end + 1;
        if src[start..=tag_end].ends_with("/>") {
            search = body_start;
            continue;
        }
        let Some(end_rel) = lower[body_start..].find("</script>") else { break };
        let body_end = body_start + end_rel;
        if let Some(lang) = script_lang(&src[start..=tag_end]) {
            let newlines = src[..body_start].bytes().filter(|&b| b == b'\n').count();
            out.push((lang, format!("{}{}", "\n".repeat(newlines), &src[body_start..body_end])));
        }
        search = body_end + "</script>".len();
    }
    out
}

fn script_lang(tag: &str) -> Option<Language> {
    match lang_attr(&tag.to_ascii_lowercase()).as_deref() {
        None | Some("js" | "javascript") => Some(Language::Js),
        Some("ts" | "typescript" | "tsx") => Some(Language::Ts),
        Some("jsx") => Some(Language::Jsx),
        _ => None,
    }
}

fn lang_attr(tag: &str) -> Option<String> {
    let b = tag.as_bytes();
    for i in 0..b.len().saturating_sub(3) {
        if !b[i..].starts_with(b"lang") || (i > 0 && b[i - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let mut j = i + 4;
        while j < b.len() && b[j].is_ascii_whitespace() { j += 1; }
        if b.get(j) != Some(&b'=') { continue; }
        j += 1;
        while j < b.len() && b[j].is_ascii_whitespace() { j += 1; }
        let &first = b.get(j)?;
        if first == b'"' || first == b'\'' {
            let start = j + 1;
            let end = b[start..].iter().position(|&c| c == first).map_or(b.len(), |k| start + k);
            return Some(tag[start..end].to_string());
        }
        let end = b[j..].iter().position(|&c| c.is_ascii_whitespace() || c == b'>' || c == b'/').map_or(b.len(), |k| j + k);
        return Some(tag[j..end].to_string());
    }
    None
}

pub fn parse_one(parsers: &mut Parsers, id: FileId, lang: Language, src: &str) -> FileParse {
    if matches!(lang, Language::Vue | Language::Svelte) {
        return parse_sfc(parsers, id, src);
    }
    if src.is_empty() {
        return FileParse { file: id, ..Default::default() };
    }
    if let Some(fast) = try_fast_parse(id, lang, src) {
        return fast;
    }
    parse_one_treesitter(parsers, id, lang, src)
}

pub fn parse_one_treesitter(parsers: &mut Parsers, id: FileId, lang: Language, src: &str) -> FileParse {
    let mut out = FileParse { file: id, ..Default::default() };
    let Some(tree) = parsers.for_language(lang).parse(src, None) else {
        out.partial = true;
        return out;
    };
    let root = tree.root_node();
    out.partial = root.has_error();
    let py_router_prefixes = if lang.is_python() && (src.contains("APIRouter") || src.contains("Blueprint")) {
        python_router_prefixes(root, src)
    } else {
        HashMap::new()
    };
    let visit_ctx = VisitCtx { src, py: lang.is_python(), py_router_prefixes: &py_router_prefixes };
    visit(root, &visit_ctx, false, false, 0, &mut out);
    sort_dedup(&mut out.urls);
    if lang.is_python() {
        if src.contains("path(") || src.contains("re_path(") || src.contains("url(") || src.contains("register(") {
            python_routes(root, src, &[], &mut out.routes, &mut out.includes, 0);
        }
    } else {
        out.http = HTTP_MARKERS.iter().any(|m| src.contains(m));
        sort_dedup(&mut out.url_segments);
        sort_dedup(&mut out.url_segment_seqs);
    }
    out
}

/// Verified zero-AST single-pass fast path for simple, unambiguous TS/JS and Python modules.
/// Any non-trivial construct (comments, templates, classes/extends, multi-line statements,
/// Django route calls, syntax anomalies) returns `None` and falls back to tree-sitter.
pub fn try_fast_parse(id: FileId, lang: Language, src: &str) -> Option<FileParse> {
    if lang.is_python() {
        fast_parse_py(id, src)
    } else if matches!(lang, Language::Ts | Language::Js) {
        fast_parse_ts(id, lang, src)
    } else {
        None
    }
}

fn unquote_exact(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    if b.len() >= 2 && (b[0] == b'\'' || b[0] == b'"') && b[b.len() - 1] == b[0] {
        let inner = &s[1..s.len() - 1];
        if !inner.as_bytes().contains(&b[0]) && !inner.contains('\\') {
            return Some(inner);
        }
    }
    None
}

fn valid_ts_import_clause(clause: &str) -> bool {
    let c = clause.trim();
    if c.is_empty() || c.contains(['\'', '"', ';', '=']) {
        return false;
    }
    c.starts_with('{') || c.starts_with('*') || c.as_bytes()[0].is_ascii_alphabetic() || c.starts_with(['_', '$'])
}

fn valid_ts_reexport_clause(clause: &str) -> bool {
    let c = clause.trim();
    if c.is_empty() || c.contains(['\'', '"', ';', '=']) {
        return false;
    }
    (c.starts_with('{') && c.ends_with('}')) || c == "*" || c.starts_with("* as ")
}

fn fast_parse_ts(id: FileId, lang: Language, src: &str) -> Option<FileParse> {
    if src.contains("/*")
        || src.contains("//")
        || src.contains('`')
        || src.contains('\\')
        || src.contains('[')
        || src.contains("require(")
        || src.contains("import(")
        || src.contains("declare ")
        || src.contains("extends ")
        || src.contains("class ")
        || src.contains("interface ")
        || src.contains("enum ")
        || src.contains("type ")
        || src.contains("module ")
        || src.contains("navigate")
        || src.contains("replace(")
        || src.contains(".get(")
        || src.contains("path:")
        || src.contains("redirectTo:")
        || src.contains("routerLink:")
    {
        return None;
    }
    let mut out = FileParse { file: id, ..Default::default() };
    let mut brace_depth: i32 = 0;
    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Reject multiple statements on one line (`;` anywhere other than trailing).
        let body = line.strip_suffix(';').unwrap_or(line).trim();
        if body.contains(';') {
            return None;
        }
        // Track braces outside string literals; unbalanced or multi-line top-level constructs fall back.
        let mut quote: Option<u8> = None;
        for b in body.bytes() {
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'\'' || b == b'"' {
                quote = Some(b);
            } else if b == b'{' {
                brace_depth += 1;
            } else if b == b'}' {
                brace_depth -= 1;
                if brace_depth < 0 {
                    return None;
                }
            }
        }
        if quote.is_some() || brace_depth != 0 {
            return None;
        }
        if let Some(rest) = body.strip_prefix("import ") {
            let spec = if let Some(s) = unquote_exact(rest.trim()) {
                s
            } else if let Some((before_from, after_from)) = rest.rsplit_once(" from ") {
                if !valid_ts_import_clause(before_from) {
                    return None;
                }
                unquote_exact(after_from.trim())?
            } else {
                return None;
            };
            out.refs.push(RawRef { specifier: spec.to_string(), line: line_no });
            continue;
        }
        if let Some(rest) = body.strip_prefix("export ") {
            if let Some((before_from, after_from)) = rest.rsplit_once(" from ")
                && valid_ts_reexport_clause(before_from)
            {
                let spec = unquote_exact(after_from.trim())?;
                out.refs.push(RawRef { specifier: spec.to_string(), line: line_no });
                continue;
            }
            let fn_rest = rest.strip_prefix("async ").unwrap_or(rest);
            if let Some(after_fn) = fn_rest.strip_prefix("function ") {
                let (name, body_part) = parse_ts_simple_fn(after_fn, lang)?;
                if is_interesting_symbol(name, SymbolKind::Function) {
                    out.symbols.push(Symbol { name: name.to_string(), kind: SymbolKind::Function, exported: true, line: line_no });
                }
                scan_ts_line_literals(body_part, &mut out)?;
                continue;
            }
            if let Some(after_const) = rest.strip_prefix("const ") {
                let (name, rhs) = parse_ts_simple_const(after_const, lang)?;
                if is_interesting_symbol(name, SymbolKind::Const) {
                    out.symbols.push(Symbol { name: name.to_string(), kind: SymbolKind::Const, exported: true, line: line_no });
                }
                scan_ts_line_literals(rhs, &mut out)?;
                continue;
            }
            return None;
        }
        let fn_rest = body.strip_prefix("async ").unwrap_or(body);
        if let Some(after_fn) = fn_rest.strip_prefix("function ") {
            let (name, body_part) = parse_ts_simple_fn(after_fn, lang)?;
            if is_interesting_symbol(name, SymbolKind::Function) {
                out.symbols.push(Symbol { name: name.to_string(), kind: SymbolKind::Function, exported: false, line: line_no });
            }
            scan_ts_line_literals(body_part, &mut out)?;
            continue;
        }
        return None;
    }
    if brace_depth != 0 {
        return None;
    }
    sort_dedup(&mut out.urls);
    out.http = HTTP_MARKERS.iter().any(|m| src.contains(m));
    sort_dedup(&mut out.url_segments);
    sort_dedup(&mut out.url_segment_seqs);
    Some(out)
}

fn parse_ts_simple_fn(after_fn: &str, lang: Language) -> Option<(&str, &str)> {
    let (name_part, rest) = after_fn.split_once('(')?;
    let name = name_part.trim();
    if !is_identifier(name) {
        return None;
    }
    let (params, after_params) = rest.split_once(')')?;
    if lang == Language::Js && params.contains(':') {
        return None;
    }
    if params.contains(['\'', '"', '{', '}', '(']) {
        return None;
    }
    let (ret_type, body_with_close) = after_params.split_once('{')?;
    if lang == Language::Js && ret_type.contains(':') {
        return None;
    }
    let body = body_with_close.strip_suffix('}')?.trim();
    if body.contains(['{', '}'])
        || body.contains("const ")
        || body.contains("let ")
        || body.contains("var ")
        || body.contains("function ")
        || body.contains("=>")
    {
        return None;
    }
    Some((name, body))
}

fn parse_ts_simple_const(after_const: &str, lang: Language) -> Option<(&str, &str)> {
    let (lhs, rhs_raw) = after_const.split_once('=')?;
    let rhs = rhs_raw.trim();
    if rhs.is_empty()
        || rhs.contains(['{', '}', ','])
        || rhs.contains("=>")
        || rhs.contains("function ")
        || rhs.contains("const ")
    {
        return None;
    }
    let (name, type_ann) = match lhs.split_once(':') {
        Some((n, t)) => (n.trim(), Some(t)),
        None => (lhs.trim(), None),
    };
    if lang == Language::Js && type_ann.is_some() {
        return None;
    }
    if !is_identifier(name) {
        return None;
    }
    Some((name, rhs))
}

fn scan_ts_line_literals(line: &str, out: &mut FileParse) -> Option<()> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let q = b[i];
        if q == b'\'' || q == b'"' {
            let start = i + 1;
            let mut j = start;
            while j < b.len() && b[j] != q {
                j += 1;
            }
            if j >= b.len() {
                return None;
            }
            let lit = &line[start..j];
            // Check if this string is the first argument of a call expression (`callee('...')`).
            if let Some(paren_idx) = b[..i].iter().rposition(|c| !c.is_ascii_whitespace())
                && b[paren_idx] == b'('
                && let Some(before_paren) = b[..paren_idx].iter().rposition(|c| !c.is_ascii_whitespace())
                && (b[before_paren].is_ascii_alphanumeric() || matches!(b[before_paren], b'_' | b'$' | b')' | b']'))
                && lit.starts_with('/')
                && let Some(u) = normalize_url(lit)
            {
                out.urls.push(u);
            }
            if !lit.starts_with('#') && lit.len() <= MAX_ROUTE_LITERAL && !lit.contains(char::is_whitespace) {
                let segs = route_segments(lit);
                if !segs.is_empty() {
                    out.url_segment_seqs.push(segs.clone());
                    out.url_segments.extend(segs);
                }
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    Some(())
}

fn parse_py_import_item(part: &str, allow_dotted: bool) -> Option<&str> {
    let mut it = part.split_whitespace();
    let name = it.next()?;
    if let Some(kw) = it.next() {
        if kw != "as" {
            return None;
        }
        let alias = it.next()?;
        if !is_identifier(alias) || it.next().is_some() {
            return None;
        }
    }
    let valid = if allow_dotted { is_dotted_path(name) } else { name == "*" || is_identifier(name) };
    valid.then_some(name)
}

fn fast_parse_py(id: FileId, src: &str) -> Option<FileParse> {
    if src.contains('#')
        || src.contains('\\')
        || src.contains("\"\"\"")
        || src.contains("'''")
        || src.contains(';')
        || src.contains("include(")
        || src.contains("path(")
        || src.contains("re_path(")
        || src.contains("url(")
        || src.contains("register(")
        || src.contains("APIRouter")
        || src.contains("Blueprint")
        || src.contains("include_router")
        || src.contains("register_blueprint")
        || src.contains("class ")
    {
        return None;
    }
    let mut out = FileParse { file: id, ..Default::default() };
    let mut pending_decs: Vec<String> = Vec::new();
    let mut has_pending_decorator = false;
    let mut expect_def_body = false;
    let mut in_def = false;
    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let indented = raw_line.starts_with([' ', '\t']);
        if indented {
            if !in_def {
                return None;
            }
            if (line.starts_with("return ") || line == "return" || line == "pass" || line == "...")
                && !line.contains('(')
            {
                expect_def_body = false;
                continue;
            }
            return None;
        }
        if expect_def_body {
            return None;
        }
        in_def = false;
        if let Some(rest) = line.strip_prefix("from ") {
            if has_pending_decorator {
                return None;
            }
            let (module_raw, names_raw) = rest.split_once(" import ")?;
            let module = module_raw.trim();
            if module.is_empty() || module.contains(['(', ')']) || names_raw.contains(['(', ')']) {
                return None;
            }
            if module == "__future__" {
                for part in names_raw.split(',') {
                    parse_py_import_item(part, false)?;
                }
                out.refs.push(RawRef { specifier: "__future__".into(), line: line_no });
                continue;
            }
            let dots = module.len() - module.trim_start_matches('.').len();
            let after_dots = &module[dots..];
            if !after_dots.is_empty() && !is_dotted_path(after_dots) {
                return None;
            }
            let sep = if module.ends_with('.') { "" } else { "." };
            for part in names_raw.split(',') {
                let name = parse_py_import_item(part, false)?;
                if name != "*" {
                    out.py_members.push(RawRef { specifier: format!("{module}{sep}{name}"), line: line_no });
                }
            }
            out.refs.push(RawRef { specifier: module.to_string(), line: line_no });
            continue;
        }
        if let Some(rest) = line.strip_prefix("import ") {
            if has_pending_decorator || rest.contains(['(', ')']) {
                return None;
            }
            let mut names = Vec::new();
            for part in rest.split(',') {
                let name = parse_py_import_item(part, true)?;
                names.push(name.to_string());
            }
            sort_dedup(&mut names);
            for spec in names {
                out.refs.push(RawRef { specifier: spec, line: line_no });
            }
            continue;
        }
        if let Some(dec) = line.strip_prefix('@') {
            let (callee, args_rest) = dec.split_once('(')?;
            if !is_dotted_path(callee.trim()) {
                return None;
            }
            let args_inner = args_rest.strip_suffix(')')?;
            if args_inner.contains([',', '(', ')']) {
                return None;
            }
            let (_, method) = callee.trim().rsplit_once('.')?;
            let pattern = unquote_exact(args_inner.trim())?;
            if let Some(u) = normalize_url(pattern) {
                out.urls.push(u);
            }
            if matches!(method, "route" | "get" | "post" | "put" | "patch" | "delete" | "head" | "options" | "trace" | "api_route")
                && pattern.contains('/')
            {
                pending_decs.push(pattern.to_string());
            }
            has_pending_decorator = true;
            continue;
        }
        let def_rest = line.strip_prefix("async ").unwrap_or(line);
        if let Some(after_def) = def_rest.strip_prefix("def ") {
            let (name_raw, params_rest) = after_def.split_once('(')?;
            let name = name_raw.trim();
            let params = params_rest.strip_suffix("):")?;
            if !is_identifier(name)
                || !params.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b',' | b' ' | b'\t'))
            {
                return None;
            }
            for pattern in pending_decs.drain(..) {
                let segments = route_segments(&pattern);
                if !segments.is_empty() {
                    out.routes.push(Route { segments, view: name.to_string() });
                }
            }
            has_pending_decorator = false;
            in_def = true;
            expect_def_body = true;
            if !PY_SKIPPED_NAMES.contains(&name) && name.len() >= 3 {
                out.symbols.push(Symbol { name: name.to_string(), kind: SymbolKind::Function, exported: false, line: line_no });
            }
            continue;
        }
        return None;
    }
    if has_pending_decorator || expect_def_body {
        return None;
    }
    sort_dedup(&mut out.urls);
    Some(out)
}

pub fn route_segments(raw: &str) -> Vec<String> {
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.len() >= 2 && cur.starts_with(|c: char| c.is_ascii_alphabetic()) {
            out.push(std::mem::take(cur));
        }
        cur.clear();
    };
    let (chars, mut out, mut cur, mut i) = (raw.chars().collect::<Vec<_>>(), Vec::new(), String::new(), 0);
    while i < chars.len() {
        let c = chars[i];
        let close = match c { '(' => Some(')'), '<' => Some('>'), '[' => Some(']'), '{' => Some('}'), _ => None };
        if let Some(close) = close {
            flush(&mut cur, &mut out);
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == c { depth += 1; } else if chars[i] == close { depth -= 1; if depth == 0 { break; } }
                i += 1;
            }
        } else if c == '\\' {
            flush(&mut cur, &mut out);
            i += 1;
        } else if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            cur.push(c);
        } else {
            flush(&mut cur, &mut out);
        }
        i += 1;
    }
    flush(&mut cur, &mut out);
    out
}

fn python_routes(node: Node, src: &str, prefix: &[String], out: &mut Vec<Route>, includes: &mut Vec<RouteInclude>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    if node.kind() == "call"
        && let Some((pattern, target)) = route_call(node, src)
    {
        let mut segments = prefix.to_vec();
        segments.extend(route_segments(&pattern));
        if let Some(view) = view_name(target, src) {
            out.push(Route { segments, view });
        } else {
            if let Some(module) = django_include_specifier(target, src).and_then(|s| s.strip_prefix(DJANGO_INCLUDE_MARKER).map(str::to_string)) {
                includes.push(RouteInclude { segments: segments.clone(), module });
            }
            python_routes(target, src, &segments, out, includes, depth + 1);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        python_routes(child, src, prefix, out, includes, depth + 1);
    }
}

fn positional_py_args<'a>(args: Node<'a>) -> Vec<Node<'a>> {
    let mut cursor = args.walk();
    args.named_children(&mut cursor)
        .filter(|c| c.kind() != "keyword_argument" && c.kind() != "comment")
        .collect()
}

fn route_call<'a>(node: Node<'a>, src: &str) -> Option<(String, Node<'a>)> {
    let name = node_text(node.child_by_field_name("function")?, src)?.rsplit('.').next()?;
    if !matches!(name, "path" | "re_path" | "url" | "register") {
        return None;
    }
    let pos = positional_py_args(node.child_by_field_name("arguments")?);
    Some((string_value(*pos.first()?, src)?, *pos.get(1)?))
}

fn view_name(node: Node, src: &str) -> Option<String> {
    match node.kind() {
        "identifier" => node_text(node, src).map(str::to_string),
        "attribute" => node_text(node, src)?.rsplit('.').next().map(str::to_string),
        "call" => {
            let base = node_text(node.child_by_field_name("function")?, src)?.strip_suffix(".as_view")?;
            is_dotted_path(base).then(|| base.rsplit('.').next().unwrap_or(base).to_string())
        }
        _ => None,
    }
}

struct VisitCtx<'a> {
    src: &'a str,
    py: bool,
    py_router_prefixes: &'a HashMap<String, Vec<String>>,
}

fn visit(
    node: Node,
    ctx: &VisitCtx<'_>,
    in_export: bool,
    in_specifier: bool,
    depth: usize,
    out: &mut FileParse,
) {
    let (src, py, py_router_prefixes) = (ctx.src, ctx.py, ctx.py_router_prefixes);
    if depth > MAX_DEPTH {
        out.partial = true;
        return;
    }
    let kind = node.kind();
    let line = node.start_position().row + 1;
    let is_source = IMPORT_NODES.contains(&kind) && node.child_by_field_name("source").is_some();
    let is_import_call = kind == "call_expression" && import_call_specifier(node, src).is_some();
    let skip_args = kind == "call_expression" && call_args_are_non_request(node, src);
    let router_value = router_path_value(node, src);
    let subscript_index = (kind == "subscript_expression").then(|| node.child_by_field_name("index")).flatten();
    let in_type_literal = kind == "literal_type";
    let augmented = (!py && kind == "module")
        .then(|| node.child_by_field_name("name"))
        .flatten()
        .filter(|n| n.kind() == "string");

    if py {
        visit_python(node, src, line, py_router_prefixes, out);
    } else {
        let exported = in_export || kind == EXPORT_NODE;
        if IMPORT_NODES.contains(&kind)
            && let Some(spec) = node.child_by_field_name("source").and_then(|s| string_value(s, src))
        {
            out.refs.push(RawRef { specifier: spec, line });
        }
        if kind == "import_require_clause" {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if let Some(spec) = string_value(child, src) {
                    out.refs.push(RawRef { specifier: spec, line });
                }
            }
        }
        if let Some(spec) = augmented.and_then(|n| string_value(n, src)).filter(|s| !s.contains('*')) {
            out.refs.push(RawRef { specifier: spec, line });
        }
        if kind == "call_expression" {
            if let Some(spec) = import_call_specifier(node, src) {
                out.refs.push(RawRef { specifier: spec, line });
            }
            if let Some(u) = ts_first_string_arg(node, src).filter(|r| r.starts_with('/')).and_then(|r| normalize_url(&r)) {
                out.urls.push(u);
            }
        }
        let literal = match kind {
            "string" if !in_specifier => string_value(node, src),
            "template_string" if !in_specifier => node_text(node, src).map(str::to_string),
            _ => None,
        };
        if let Some(lit) = literal
            && !lit.strip_prefix('`').unwrap_or(&lit).starts_with('#')
            && lit.len() <= MAX_ROUTE_LITERAL
            && !lit.contains(char::is_whitespace)
        {
            let segs = route_segments(&lit);
            if !segs.is_empty() {
                out.url_segment_seqs.push(segs.clone());
                out.url_segments.extend(segs);
            }
        }
        if kind == "extends_clause"
            && let Some(t) = node.child_by_field_name("value").and_then(|v| node_text(v, src))
        {
            let base = t.split('<').next().unwrap_or(t).trim();
            if is_identifier(base) {
                out.extends.push(base.to_string());
            }
        }
        if let Some((_, sym_kind)) = SYMBOL_NODES.iter().find(|(k, _)| *k == kind)
            && let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
            && is_interesting_symbol(name, *sym_kind)
        {
            out.symbols.push(Symbol { name: name.to_string(), kind: *sym_kind, exported, line });
        }
    }

    let mut cursor = node.walk();
    let (source, arguments) = (node.child_by_field_name("source"), node.child_by_field_name("arguments"));
    for child in node.children(&mut cursor) {
        let child_spec = in_specifier
            || kind == "import_require_clause"
            || (is_source && source.is_some_and(|s| s.id() == child.id()))
            || ((is_import_call || skip_args) && arguments.is_some_and(|a| a.id() == child.id()))
            || augmented.is_some_and(|n| n.id() == child.id())
            || subscript_index.is_some_and(|ix| ix.id() == child.id())
            || router_value.is_some_and(|v| v.id() == child.id())
            || in_type_literal;
        visit(child, ctx, in_export || kind == EXPORT_NODE, child_spec, depth + 1, out);
    }
}

fn call_args_are_non_request(node: Node, src: &str) -> bool {
    let Some(callee) = node.child_by_field_name("function").filter(|c| c.kind() == "member_expression") else {
        return false;
    };
    let (Some(obj), Some(prop)) = (
        callee.child_by_field_name("object").and_then(|n| node_text(n, src)),
        callee.child_by_field_name("property").and_then(|n| node_text(n, src)),
    ) else {
        return false;
    };
    NON_REQUEST_METHODS.contains(&prop)
        || (prop == "get" && {
            let lower = obj.to_ascii_lowercase();
            !HTTP_GET_RECEIVERS.iter().any(|r| lower.contains(r))
        })
}

fn router_path_value<'a>(node: Node<'a>, src: &str) -> Option<Node<'a>> {
    if node.kind() != "pair" {
        return None;
    }
    let name = node_text(node.child_by_field_name("key")?, src)?.trim_matches(|c| c == '\'' || c == '"');
    ROUTER_PATH_KEYS.contains(&name).then(|| node.child_by_field_name("value")).flatten()
}

fn visit_python(node: Node, src: &str, line: usize, router_prefixes: &HashMap<String, Vec<String>>, out: &mut FileParse) {
    match node.kind() {
        "import_statement" => {
            for spec in python_import_names(node, src) {
                out.refs.push(RawRef { specifier: spec, line });
            }
        }
        "import_from_statement" => {
            if let Some(spec) = python_from_module(node, src) {
                let sep = if spec.ends_with('.') { "" } else { "." };
                for name in python_from_names(node, src) {
                    out.py_members.push(RawRef { specifier: format!("{spec}{sep}{name}"), line });
                }
                out.refs.push(RawRef { specifier: spec, line });
            }
        }
        "future_import_statement" => out.refs.push(RawRef { specifier: "__future__".into(), line }),
        "call" => {
            if let Some(spec) = django_include_specifier(node, src) {
                out.refs.push(RawRef { specifier: spec, line });
            }
            if let Some(mount) = python_router_mount(node, src) {
                out.router_mounts.push(mount);
            }
            if let Some(u) = path_call_string(node, src).and_then(|r| normalize_url(&r)) {
                out.urls.push(u);
            }
        }
        "decorator" => {
            if let Some(u) = first_string_descendant(node, src).and_then(|r| normalize_url(&r)) {
                out.urls.push(u);
            }
        }
        "function_definition" | "class_definition" => {
            if node.kind() == "function_definition" {
                push_decorator_routes(node, src, router_prefixes, out);
            }
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && !PY_SKIPPED_NAMES.contains(&name)
                && name.len() >= 3
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: if node.kind() == "class_definition" { SymbolKind::Class } else { SymbolKind::Function },
                    exported: false,
                    line,
                });
            }
        }
        _ => {}
    }
}

fn python_import_names(node: Node, src: &str) -> Vec<String> {
    let (mut out, mut stack) = (Vec::new(), vec![node]);
    while let Some(n) = stack.pop() {
        if n.kind() == "dotted_name" {
            if let Some(t) = node_text(n, src).filter(|t| is_dotted_path(t)) {
                out.push(t.to_string());
            }
            continue;
        }
        let mut cursor = n.walk();
        stack.extend(n.children(&mut cursor).filter(|c| c.is_named()));
    }
    sort_dedup(&mut out);
    out
}

fn python_from_module(node: Node, src: &str) -> Option<String> {
    let (mut from_end, mut import_start, mut cursor) = (None, None, node.walk());
    for child in node.children(&mut cursor).filter(|c| !c.is_named()) {
        match node_text(child, src) {
            Some("from") if from_end.is_none() => from_end = Some(child.end_byte()),
            Some("import") => { import_start = Some(child.start_byte()); break; }
            _ => {}
        }
    }
    let slice = src.get(from_end?..import_start?)?.trim();
    if slice.is_empty() || slice.contains(['(', ')', '\n', '\\']) {
        return None;
    }
    let dots = slice.len() - slice.trim_start_matches('.').len();
    let rest = &slice[dots..];
    if rest.is_empty() {
        Some(".".repeat(dots.max(1)))
    } else {
        is_dotted_path(rest).then(|| slice.to_string())
    }
}

fn python_from_names(node: Node, src: &str) -> Vec<String> {
    let (mut out, mut after_import, mut cursor) = (Vec::new(), false, node.walk());
    for child in node.children(&mut cursor) {
        if !child.is_named() {
            after_import |= node_text(child, src) == Some("import");
            continue;
        }
        if !after_import { continue; }
        let name = match child.kind() {
            "dotted_name" => Some(child),
            "aliased_import" => child.child_by_field_name("name"),
            _ => None,
        };
        if let Some(t) = name.and_then(|n| node_text(n, src)).filter(|t| is_identifier(t)) {
            out.push(t.to_string());
        }
    }
    out
}

fn django_include_specifier(node: Node, src: &str) -> Option<String> {
    let mut cursor = node.walk();
    let kids: Vec<_> = node.children(&mut cursor).collect();
    if node_text(*kids.iter().find(|c| c.is_named())?, src)? != "include" {
        return None;
    }
    let args = *kids.iter().find(|c| c.kind() == "argument_list")?;
    let mut c2 = args.walk();
    let text = string_value(args.named_children(&mut c2).next()?, src)?;
    is_dotted_path(&text).then(|| format!("{DJANGO_INCLUDE_MARKER}{text}"))
}

fn is_dotted_path(s: &str) -> bool {
    let mut parts = s.split('.');
    parts.next().is_some_and(is_identifier) && parts.all(is_identifier)
}

fn is_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn import_call_specifier(node: Node, src: &str) -> Option<String> {
    if !IMPORT_CALLS.contains(&node_text(node.child_by_field_name("function")?, src)?) {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    string_value(args.named_children(&mut cursor).next()?, src)
}

fn string_value(node: Node, src: &str) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "string_fragment" | "string_content") {
            return node_text(child, src).map(str::to_string);
        }
    }
    let raw = node_text(node, src)?;
    (raw.len() >= 2).then(|| raw[1..raw.len() - 1].to_string())
}

pub fn normalize_url(raw: &str) -> Option<String> {
    let bare = raw.split(['?', '#']).next().unwrap_or(raw);
    let segs: Vec<&str> = bare
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with(':') || (s.starts_with('<') && s.ends_with('>')) || s.bytes().all(|b| b.is_ascii_digit()) {
                "{}"
            } else {
                s
            }
        })
        .collect();
    (segs.len() >= 2).then(|| segs.join("/"))
}

fn ts_first_string_arg(node: Node, src: &str) -> Option<String> {
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    args.named_children(&mut cursor).filter(|c| c.kind() == "string").find_map(|c| string_value(c, src))
}

fn first_string_descendant(node: Node, src: &str) -> Option<String> {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "string" {
            if let Some(s) = string_value(n, src) {
                return Some(s);
            }
            continue;
        }
        let mut cursor = n.walk();
        let kids: Vec<_> = n.children(&mut cursor).filter(|c| c.is_named()).collect();
        stack.extend(kids.into_iter().rev());
    }
    None
}

fn python_kwarg_string(args: Node, src: &str, keys: &[&str]) -> Option<String> {
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor).filter(|c| c.kind() == "keyword_argument") {
        let name = child.child_by_field_name("name").and_then(|n| node_text(n, src))?;
        if keys.contains(&name) {
            return string_value(child.child_by_field_name("value")?, src);
        }
    }
    None
}

fn python_router_prefixes(root: Node, src: &str) -> HashMap<String, Vec<String>> {
    let (mut map, mut stack) = (HashMap::new(), vec![root]);
    while let Some(node) = stack.pop() {
        if node.kind() == "assignment" {
            if let (Some(left), Some(right)) = (node.child_by_field_name("left"), node.child_by_field_name("right"))
                && left.kind() == "identifier"
                && right.kind() == "call"
                && let Some(var) = node_text(left, src)
                && let Some(callee) = right.child_by_field_name("function").and_then(|c| node_text(c, src))
                && matches!(callee.rsplit('.').next(), Some("APIRouter" | "Blueprint"))
                && let Some(prefix) = right.child_by_field_name("arguments").and_then(|a| python_kwarg_string(a, src, &["prefix", "url_prefix"]))
            {
                let segs = route_segments(&prefix);
                if !segs.is_empty() {
                    map.insert(var.to_string(), segs);
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor).filter(|c| c.is_named()));
    }
    map
}

fn python_router_mount(node: Node, src: &str) -> Option<RouterMount> {
    let callee = node.child_by_field_name("function").filter(|c| c.kind() == "attribute")?;
    let method = node_text(callee.child_by_field_name("attribute")?, src)?;
    if !matches!(method, "include_router" | "register_blueprint") {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let segments = route_segments(&python_kwarg_string(args, src, &["prefix", "url_prefix"])?);
    if segments.is_empty() {
        return None;
    }
    let target = node_text(*positional_py_args(args).first()?, src)?.split('.').next()?.trim();
    is_identifier(target).then(|| RouterMount { segments, target: target.to_string() })
}

fn decorator_route_info(decorator: Node, src: &str) -> Option<(Option<String>, String)> {
    let mut cursor = decorator.walk();
    let call = decorator.children(&mut cursor).find(|c| c.kind() == "call")?;
    let callee = call.child_by_field_name("function").filter(|c| c.kind() == "attribute")?;
    let name = node_text(callee.child_by_field_name("attribute")?, src)?;
    if !matches!(name, "route" | "get" | "post" | "put" | "patch" | "delete" | "head" | "options" | "trace" | "api_route") {
        return None;
    }
    let receiver = callee.child_by_field_name("object").and_then(|o| node_text(o, src)).map(str::to_string);
    let args = call.child_by_field_name("arguments")?;
    Some((receiver, string_value(*positional_py_args(args).first()?, src)?))
}

fn push_decorator_routes(func: Node, src: &str, router_prefixes: &HashMap<String, Vec<String>>, out: &mut FileParse) {
    let Some(parent) = func.parent().filter(|p| p.kind() == "decorated_definition") else { return };
    let Some(view) = func.child_by_field_name("name").and_then(|n| node_text(n, src)).map(str::to_string) else { return };
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor).filter(|c| c.kind() == "decorator") {
        let Some((receiver, pattern)) = decorator_route_info(child, src) else { continue };
        let prefix = receiver.as_deref().and_then(|r| router_prefixes.get(r)).map_or(&[][..], Vec::as_slice);
        if prefix.is_empty() && !pattern.contains('/') {
            continue;
        }
        let mut segments = prefix.to_vec();
        segments.extend(route_segments(&pattern));
        if segments.is_empty() {
            continue;
        }
        if !prefix.is_empty()
            && let Some(u) = normalize_url(&format!("{}/{}", prefix.join("/"), pattern.trim_start_matches('/')))
        {
            out.urls.push(u);
        }
        out.routes.push(Route { segments, view: view.clone() });
    }
}

fn path_call_string(node: Node, src: &str) -> Option<String> {
    let mut cursor = node.walk();
    let first = node.children(&mut cursor).find(|c| c.is_named())?;
    let callee = match first.kind() {
        "identifier" => node_text(first, src)?,
        "attribute" => node_text(first, src)?.rsplit('.').next()?,
        _ => return None,
    };
    matches!(callee, "path" | "re_path" | "url").then(|| first_string_descendant(node, src)).flatten()
}

fn is_interesting_symbol(name: &str, kind: SymbolKind) -> bool {
    name.len() >= 3
        && match kind {
            SymbolKind::Const => name.chars().next().is_some_and(|c| c.is_uppercase()) || name.len() >= 6,
            SymbolKind::Method => !matches!(name, "constructor" | "toString" | "valueOf"),
            _ => true,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str, lang: Language) -> FileParse {
        let mut p = Parsers::new();
        parse_one(&mut p, 0, lang, src)
    }

    #[test]
    fn ts_js_sfc_imports_symbols_and_partial() {
        let out = parse(
            "import x = require('./mod');\nimport { A } from './a';\nimport type { T } from '@/t';\nexport * from './all';\nimport './side';\ndeclare module '@acme/ui/client' { interface N { x: 1 } }\ndeclare module '*.css';\nexport function authenticateUser() {}\nclass SessionStore {}\nexport interface Credentials { id: string }\n",
            Language::Ts,
        );
        let specs: Vec<&str> = out.refs.iter().map(|r| r.specifier.as_str()).collect();
        assert_eq!(specs, vec!["./mod", "./a", "@/t", "./all", "./side", "@acme/ui/client"]);
        assert!(!out.url_segments.iter().any(|s| s == "client"));
        assert!(out.symbols.iter().find(|s| s.name == "authenticateUser").unwrap().exported);
        assert!(!out.symbols.iter().find(|s| s.name == "SessionStore").unwrap().exported);

        let js = parse("const fs = require('node:fs'); async function load() { return import('./lazy'); } notRequire('./skip');", Language::Js);
        let js_specs: Vec<&str> = js.refs.iter().map(|r| r.specifier.as_str()).collect();
        assert_eq!(js_specs, vec!["node:fs", "./lazy"]);

        let vue = parse("<template>{{ import x from './t' }}</template><script lang=\"coffee\">import './n'</script><script lang=\"ts\">import { x } from './util'</script><script>import y from './plain'</script>", Language::Vue);
        let mut vs: Vec<&str> = vue.refs.iter().map(|r| r.specifier.as_str()).collect();
        vs.sort();
        assert_eq!(vs, vec!["./plain", "./util"]);
        assert_eq!(parse("<script lang=\"ts\">import { x } from './u'</script>", Language::Svelte).refs.len(), 1);

        let broken = parse("import { A } from './a'; function ( { ", Language::Ts);
        assert!(broken.partial && broken.refs.len() == 1);
        assert!(parse("export const Card = <T,>(p: T) => <div>{String(p)}</div>;", Language::Tsx).symbols.iter().any(|s| s.name == "Card"));
    }

    #[test]
    fn python_imports_symbols_routes_and_decorators() {
        let out = parse("from __future__ import annotations\nimport os\nimport sqlalchemy.orm as sa\nfrom .model import Model\nfrom ..pkg import Thing\nfrom . import Entry\nclass Article:\n    def __init__(self): ...\n    def publish(self): ...\n", Language::Python);
        let mut specs: Vec<&str> = out.refs.iter().map(|r| r.specifier.as_str()).collect();
        specs.sort();
        assert_eq!(specs, vec![".", "..pkg", ".model", "__future__", "os", "sqlalchemy.orm"]);
        assert!(out.symbols.iter().any(|s| s.name == "publish") && !out.symbols.iter().any(|s| s.name == "__init__"));

        let inc = parse("urlpatterns = [url(r'^api/', include('conduit.apps.articles.urls'))]\nx = include(router.urls)\nz = include(r'^api/')\n", Language::Python);
        assert_eq!(inc.refs.iter().map(|r| r.specifier.as_str()).collect::<Vec<_>>(), vec!["django-include:conduit.apps.articles.urls"]);

        let routes = parse("router.register(r'tags', TagViewSet)\nurlpatterns = [re_path(r'^api/', include([re_path('^documents/', include([re_path('^bulk_edit/', BulkEditView.as_view())])), path('profile/', views.ProfileView.as_view())]))]\n", Language::Python);
        let got: Vec<(Vec<String>, String)> = routes.routes.iter().map(|r| (r.segments.clone(), r.view.clone())).collect();
        assert!(got.contains(&(vec!["tags".into()], "TagViewSet".into())));
        assert!(got.contains(&(vec!["api".into(), "documents".into(), "bulk_edit".into()], "BulkEditView".into())));
        assert!(got.contains(&(vec!["api".into(), "profile".into()], "ProfileView".into())));

        let flask = parse("@app.route('/api/users')\ndef users(): return None\n", Language::Python);
        assert_eq!(flask.urls, vec!["api/users"]);
        assert_eq!(flask.routes, vec![Route { segments: vec!["api".into(), "users".into()], view: "users".into() }]);

        let fastapi = parse("@app.get('/items/{item_id}')\ndef read_item(): return None\n", Language::Python);
        assert_eq!(fastapi.routes, vec![Route { segments: vec!["items".into()], view: "read_item".into() }]);

        for src in ["@pytest.mark.parametrize('/api/users', ['x'])\ndef c(): ...\n", "@login_required('/api/users')\ndef c(): ...\n", "@app.route(path='/api/users')\ndef u(): ...\n"] {
            assert!(parse(src, Language::Python).routes.is_empty());
        }
        assert_eq!(route_segments("^documents/(?P<pk>[^/.]+)/notes/$"), vec!["documents", "notes"]);
        assert!(route_segments("/1/x/").is_empty());
    }
}
