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
const HTTP_MARKERS: &[&str] = &[
    "HttpClient", "this.http.", "fetch(", "$fetch(", "ofetch", "axios.", "axios(", "axios<",
    "import axios", "ky.", "useFetch(", "__request(", "OpenAPI",
];
const HTTP_GET_RECEIVERS: &[&str] = &["http", "axios", "api", "client", "fetch", "ky", "request"];
const ROUTER_PATH_KEYS: &[&str] = &["path", "redirectTo", "routerLink", "queryKey", "mutationKey"];
const NON_REQUEST_METHODS: &[&str] = &[
    "navigate", "navigateByUrl", "getElementById", "querySelector",
    "addControl", "removeControl", "setControl", "replace",
    "invalidateQueries", "setQueryData", "getQueryData", "cancelQueries",
    "refetchQueries", "removeQueries", "resetQueries",
];
const COMMON_CALL_NAMES: &[&str] = &[
    "useState", "useEffect", "useMemo", "useCallback", "useRef", "useContext", "useReducer",
    "useQuery", "useMutation", "useQueryClient", "useForm", "useNavigate", "useParams", "useSearch",
    "forEach", "filter", "reduce", "includes", "indexOf", "slice", "splice", "concat", "push", "join",
    "split", "trim", "replace", "match", "toString", "valueOf", "entries", "values", "keys", "assign",
    "stringify", "parse", "resolve", "reject", "then", "catch", "finally", "preventDefault", "stopPropagation",
    "invalidateQueries", "setQueryData", "getQueryData", "register", "handleSubmit", "reset", "watch",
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

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ImportBinding {
    pub specifier: String,
    /// Imported symbol name, `"default"`, or `"*"` (namespace / wildcard).
    pub imported: String,
    /// Present when this binding re-exports the symbol (under `exported` name, or `"*"` for passthrough).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct FrontendCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub segments: Vec<String>,
    /// Enclosing method/function name when called inside an SDK/service wrapper (e.g. `ItemsService.readItems`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    /// True for OpenAPI/SDK request-config object calls (`__request(OpenAPI, { method, url })`, `client.get({ url })`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub sdk_style: bool,
    /// Normalized path shape preserving parameter slots as `"*"` (e.g. `["api","v1","items","*"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shape: Vec<String>,
    pub raw: String,
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
}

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_prefixes: Vec<OpenPrefix>,
    #[serde(default)]
    pub bindings: Vec<ImportBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_export: Option<String>,
    /// Specifiers imported/re-exported exclusively via TypeScript `import type` / `export type`
    /// (erased at compile time; excluded from runtime cycle checks by default).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_only_specs: Vec<String>,
    /// Structured frontend HTTP requests (`fetch`, `axios`, OpenAPI SDK `__request`, etc.).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frontend_calls: Vec<FrontendCall>,
    /// Function/method names called in JS/TS files (used to attribute OpenAPI SDK methods to callers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub called_names: Vec<String>,
    /// Python uppercase path constants (e.g. `API_V1_STR: str = "/api/v1"`) for resolving router prefixes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub py_path_consts: Vec<(String, Vec<String>)>,
    /// Go `package <name>` identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_package: Option<String>,
    /// Go `(local_alias, import_path)` pairs for symbol-accurate package resolution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub go_imports: Vec<(String, String)>,
    /// Go `(pkg_alias, ExportedSymbol)` selector references used in this file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub go_selectors: Vec<(String, String)>,
    pub partial: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Route {
    pub segments: Vec<String>,
    pub view: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Normalized path shape preserving parameter slots as `"*"` (e.g. `["api","v1","items","*"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shape: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub open: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RouteInclude {
    pub prefix: Vec<String>,
    pub module: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub external: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OpenPrefix {
    pub prefix: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub external: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RouterMount {
    pub prefix: Vec<String>,
    pub target: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub external: bool,
    /// Constant identifier when prefix is e.g. `prefix=settings.API_V1_STR` instead of a string literal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_const: Option<String>,
}

pub struct Parsers {
    ts: Parser,
    js: Parser,
    py: Parser,
    go: Parser,
    rust: Parser,
}

impl Parsers {
    pub fn new() -> Parsers {
        let (mut ts, mut js, mut py, mut go, mut rust) =
            (Parser::new(), Parser::new(), Parser::new(), Parser::new(), Parser::new());
        let _ = ts.set_language(&tree_sitter_typescript::LANGUAGE_TSX.into());
        let _ = js.set_language(&tree_sitter_javascript::LANGUAGE.into());
        let _ = py.set_language(&tree_sitter_python::LANGUAGE.into());
        let _ = go.set_language(&tree_sitter_go::LANGUAGE.into());
        let _ = rust.set_language(&tree_sitter_rust::LANGUAGE.into());
        Parsers { ts, js, py, go, rust }
    }

    fn for_language(&mut self, l: Language) -> &mut Parser {
        match l {
            Language::Ts | Language::Tsx | Language::Vue | Language::Svelte => &mut self.ts,
            Language::Js | Language::Jsx => &mut self.js,
            Language::Python => &mut self.py,
            Language::Go => &mut self.go,
            Language::Rust => &mut self.rust,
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
    let mut value_specs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut type_specs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (lang, body) in script_blocks(src) {
        let one = parse_one(parsers, id, lang, &body);
        let one_type: std::collections::HashSet<&str> = one.type_only_specs.iter().map(String::as_str).collect();
        for r in &one.refs {
            if one_type.contains(r.specifier.as_str()) {
                type_specs.insert(r.specifier.clone());
            } else {
                value_specs.insert(r.specifier.clone());
            }
        }
        out.refs.extend(one.refs);
        out.symbols.extend(one.symbols);
        out.urls.extend(one.urls);
        out.url_segments.extend(one.url_segments);
        out.url_segment_seqs.extend(one.url_segment_seqs);
        out.extends.extend(one.extends);
        out.bindings.extend(one.bindings);
        out.frontend_calls.extend(one.frontend_calls);
        out.called_names.extend(one.called_names);
        if out.default_export.is_none() {
            out.default_export = one.default_export;
        }
        out.http |= one.http;
        out.partial |= one.partial;
    }
    out.type_only_specs = type_specs.into_iter().filter(|s| !value_specs.contains(s)).collect();
    sort_dedup(&mut out.urls);
    sort_dedup(&mut out.url_segments);
    sort_dedup(&mut out.url_segment_seqs);
    sort_dedup(&mut out.bindings);
    sort_dedup(&mut out.type_only_specs);
    sort_dedup(&mut out.frontend_calls);
    sort_dedup(&mut out.called_names);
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
    if lang.is_go() {
        crate::parse_go::extract(root, src, &mut out);
        return out;
    }
    if lang.is_rust() {
        crate::parse_rust::extract(root, src, &mut out);
        return out;
    }
    let py_router_prefixes = if lang.is_python() && (src.contains("APIRouter") || src.contains("Blueprint")) {
        python_router_prefixes(root, src)
    } else {
        HashMap::new()
    };
    let ts_has_backend_fw = !lang.is_python() && ts_has_backend_framework(src);
    let ts_router_prefixes = if !lang.is_python() && src.contains("basePath") {
        ts_router_prefixes(root, src)
    } else {
        HashMap::new()
    };
    let ts_created = if ts_has_backend_fw || (!lang.is_python() && [".create", ".extend("].iter().any(|m| src.contains(m))) {
        ts_created_values(root, src)
    } else {
        HashMap::new()
    };
    let mut local_imports: Vec<(String, String, String)> = Vec::new();
    let mut local_exports: Vec<(String, String)> = Vec::new();
    let mut type_specs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut value_specs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let visit_ctx = VisitCtx {
        src,
        py: lang.is_python(),
        py_router_prefixes: &py_router_prefixes,
        ts_has_backend_fw,
        ts_router_prefixes: &ts_router_prefixes,
        ts_created: &ts_created,
    };
    let mut ts_bindings = TsBindingsAcc {
        local_imports: &mut local_imports,
        local_exports: &mut local_exports,
        type_specs: &mut type_specs,
        value_specs: &mut value_specs,
    };
    visit(root, &visit_ctx, &mut ts_bindings, false, false, 0, &mut out);
    if !lang.is_python() {
        out.type_only_specs = type_specs.into_iter().filter(|s| !value_specs.contains(s)).collect();
        sort_dedup(&mut out.type_only_specs);
    }
    if !lang.is_python() && !local_exports.is_empty() && !local_imports.is_empty() {
        for (local_name, exported_name) in &local_exports {
            for (imp_local, spec, imported) in &local_imports {
                if imp_local == local_name {
                    out.bindings.push(ImportBinding {
                        specifier: spec.clone(),
                        imported: imported.clone(),
                        exported: Some(exported_name.clone()),
                    });
                }
            }
        }
    }
    sort_dedup(&mut out.urls);
    sort_dedup(&mut out.bindings);
    if lang.is_python() {
        if src.contains("path(") || src.contains("re_path(") || src.contains("url(") || src.contains("register(") {
            python_routes(root, src, &[], &mut out.routes, &mut out.includes, 0);
        }
        sort_dedup(&mut out.py_path_consts);
    } else {
        if src.contains("@Controller") {
            ts_nest_routes(root, src, &mut out.routes);
        }
        out.http = HTTP_MARKERS.iter().any(|m| src.contains(m)) || !out.frontend_calls.is_empty();
        sort_dedup(&mut out.url_segments);
        sort_dedup(&mut out.url_segment_seqs);
        sort_dedup(&mut out.frontend_calls);
        sort_dedup(&mut out.called_names);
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

fn is_js_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}

fn parse_ts_named_list(inner: &str, is_reexport: bool) -> Option<Vec<(&str, &str)>> {
    let mut out = Vec::new();
    for raw in inner.split(',') {
        let item = raw.trim();
        if item.is_empty() {
            continue;
        }
        let parts: Vec<&str> = item.split_whitespace().collect();
        let (orig, alias) = match parts.as_slice() {
            [name] if *name != "type" && is_js_identifier(name) => (*name, *name),
            [name, "as", alias] if *name != "type" && is_js_identifier(name) && is_js_identifier(alias) => (*name, *alias),
            _ => return None,
        };
        if !is_reexport && orig == "default" && parts.len() == 1 {
            return None;
        }
        out.push((orig, alias));
    }
    Some(out)
}

fn parse_ts_import_bindings(clause: &str, spec: &str, out: &mut Vec<ImportBinding>) -> Option<()> {
    let c = clause.trim();
    if c.is_empty() || c.contains(['\'', '"', ';', '=']) {
        return None;
    }
    if let Some(inner) = c.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        for (orig, _) in parse_ts_named_list(inner, false)? {
            out.push(ImportBinding { specifier: spec.to_string(), imported: orig.to_string(), exported: None });
        }
        return Some(());
    }
    if let Some(after) = c.strip_prefix('*') {
        let rest = after.trim().strip_prefix("as ")?.trim();
        if !is_js_identifier(rest) {
            return None;
        }
        out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: None });
        return Some(());
    }
    if is_js_identifier(c) {
        out.push(ImportBinding { specifier: spec.to_string(), imported: "default".into(), exported: None });
        return Some(());
    }
    if let Some((first, rest)) = c.split_once(',') {
        let def = first.trim();
        if !is_js_identifier(def) {
            return None;
        }
        out.push(ImportBinding { specifier: spec.to_string(), imported: "default".into(), exported: None });
        return parse_ts_import_bindings(rest, spec, out);
    }
    None
}

fn parse_ts_reexport_bindings(clause: &str, spec: &str, out: &mut Vec<ImportBinding>) -> Option<()> {
    let c = clause.trim();
    if c.is_empty() || c.contains(['\'', '"', ';', '=']) {
        return None;
    }
    if c == "*" {
        out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: Some("*".into()) });
        return Some(());
    }
    if let Some(after) = c.strip_prefix("* as ") {
        let alias = after.trim();
        if !is_js_identifier(alias) {
            return None;
        }
        out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: Some(alias.to_string()) });
        return Some(());
    }
    if let Some(inner) = c.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        for (orig, alias) in parse_ts_named_list(inner, true)? {
            out.push(ImportBinding {
                specifier: spec.to_string(),
                imported: orig.to_string(),
                exported: Some(alias.to_string()),
            });
        }
        return Some(());
    }
    None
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
        || src.contains(".post(")
        || src.contains(".put(")
        || src.contains(".patch(")
        || src.contains(".delete(")
        || src.contains(".all(")
        || src.contains(".route(")
        || src.contains(".use(")
        || src.contains(".basePath(")
        || src.contains("@Controller")
        || src.contains("path:")
        || src.contains("redirectTo:")
        || src.contains("routerLink:")
        || src.contains("queryKey")
        || src.contains("mutationKey")
        || src.contains("url:")
        || src.contains("\"url\":")
        || src.contains("fetch(")
        || src.contains("__request(")
        || src.contains("OpenAPI")
        || src.contains("invalidateQueries")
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
                let s = unquote_exact(after_from.trim())?;
                parse_ts_import_bindings(before_from, s, &mut out.bindings)?;
                s
            } else {
                return None;
            };
            out.refs.push(RawRef { specifier: spec.to_string(), line: line_no });
            continue;
        }
        if let Some(rest) = body.strip_prefix("export ") {
            if let Some((before_from, after_from)) = rest.rsplit_once(" from ") {
                let spec = unquote_exact(after_from.trim())?;
                parse_ts_reexport_bindings(before_from, spec, &mut out.bindings)?;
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
    sort_dedup(&mut out.bindings);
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
    if body.contains(['{', '}', '(', '.'])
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
        || rhs.contains(['{', '}', ',', '(', '.'])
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

fn parse_py_import_pair(part: &str, allow_dotted: bool) -> Option<(&str, &str)> {
    let mut it = part.split_whitespace();
    let name = it.next()?;
    let alias = if let Some(kw) = it.next() {
        if kw != "as" {
            return None;
        }
        let a = it.next()?;
        if !is_identifier(a) || it.next().is_some() {
            return None;
        }
        a
    } else {
        name
    };
    let valid = if allow_dotted { is_dotted_path(name) } else { name == "*" || is_identifier(name) };
    valid.then_some((name, alias))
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
    let mut pending_decs: Vec<(Option<String>, String)> = Vec::new();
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
                    parse_py_import_pair(part, false)?;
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
                let (name, alias) = parse_py_import_pair(part, false)?;
                if name != "*" {
                    out.py_members.push(RawRef { specifier: format!("{module}{sep}{name}"), line: line_no });
                    out.bindings.push(ImportBinding {
                        specifier: module.to_string(),
                        imported: name.to_string(),
                        exported: Some(alias.to_string()),
                    });
                } else {
                    out.bindings.push(ImportBinding {
                        specifier: module.to_string(),
                        imported: "*".into(),
                        exported: Some("*".into()),
                    });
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
                let (name, _) = parse_py_import_pair(part, true)?;
                names.push(name.to_string());
            }
            sort_dedup(&mut names);
            for spec in names {
                out.bindings.push(ImportBinding {
                    specifier: spec.clone(),
                    imported: "*".into(),
                    exported: None,
                });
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
                pending_decs.push((normalize_http_method(method), pattern.to_string()));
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
            for (http_method, pattern) in pending_decs.drain(..) {
                let segments = route_segments(&pattern);
                let shape = route_shape(&pattern);
                if !segments.is_empty() || pattern.starts_with('/') {
                    out.routes.push(Route { segments, view: name.to_string(), method: http_method, shape, open: is_open_route(&pattern) });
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
    sort_dedup(&mut out.bindings);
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
        } else if c == ':' && cur.is_empty() && (i == 0 || chars[i - 1] == '/') {
            // Skip Express / Hono / Fastify / NestJS path parameters (`:id`, `:userId`).
            while i + 1 < chars.len()
                && (chars[i + 1].is_ascii_alphanumeric() || chars[i + 1] == '_' || chars[i + 1] == '-')
            {
                i += 1;
            }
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

pub fn is_open_route(raw: &str) -> bool {
    raw.contains("<path:") || raw.contains(":path}") || raw.contains(".*") || raw.contains(".+") || (raw.contains('*') && !raw.contains("(?P<"))
}

pub fn literal_segments(shape: &[String]) -> Vec<String> {
    shape.iter().filter(|s| *s != "*").cloned().collect()
}

pub fn prefix_shape(raw: &str) -> Vec<String> {
    route_variants(raw).first().map(|p| route_shape(p)).unwrap_or_default()
}

pub fn routes_for(prefix: &[String], pattern: &str, view: &str, method: Option<String>, open: bool) -> Vec<Route> {
    let mut routes: Vec<Route> = Vec::new();
    for variant in route_variants(pattern) {
        let mut shape = prefix.to_vec();
        shape.extend(route_shape(&variant));
        let route = Route { segments: literal_segments(&shape), view: view.to_string(), method: method.clone(), shape, open };
        if !routes.contains(&route) {
            routes.push(route);
        }
    }
    routes
}

fn route_variants(raw: &str) -> Vec<String> {
    let mut text = if raw.contains("(?") || raw.contains("([^") { collapse_regex_groups(raw) } else { raw.to_string() };
    while let Some(start) = text.find("{/")
        && let Some(len) = text[start..].find('}')
    {
        text = format!("{}/{}?{}", &text[..start], &text[start + 2..start + len], &text[start + len + 1..]);
    }
    let mut segments: Vec<(&str, bool)> = text
        .split('/')
        .map(|seg| {
            let seg = seg.trim_end_matches('$');
            seg.strip_suffix('?').map_or((seg, false), |kept| (kept, true))
        })
        .collect();
    let mut variants = vec![segments.iter().map(|(seg, _)| *seg).collect::<Vec<_>>().join("/")];
    while let Some(last) = segments.iter().rposition(|(_, optional)| *optional) {
        segments.remove(last);
        variants.push(segments.iter().map(|(seg, _)| *seg).collect::<Vec<_>>().join("/"));
    }
    variants
}

fn collapse_regex_groups(raw: &str) -> String {
    let (mut out, mut depth, mut in_class) = (String::new(), 0usize, false);
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let escaped = chars.next();
                if depth == 0 {
                    out.push(c);
                    out.extend(escaped);
                }
                continue;
            }
            '[' => in_class = true,
            ']' => in_class = false,
            '(' if !in_class => {
                depth += 1;
                continue;
            }
            ')' if !in_class && depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    out.push_str("{x}");
                    while chars.next_if(|c| matches!(c, '*' | '+')).is_some() {}
                }
                continue;
            }
            _ => {}
        }
        if depth == 0 {
            out.push(c);
        }
    }
    out
}

pub fn route_shape(raw: &str) -> Vec<String> {
    let trimmed = raw.trim().trim_matches('`');
    let no_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let path = no_query
        .strip_prefix("http://")
        .or_else(|| no_query.strip_prefix("https://"))
        .and_then(|rest| rest.find('/').map(|idx| &rest[idx..]))
        .unwrap_or(no_query);
    let mut out = Vec::new();
    for raw_seg in path.split('/') {
        let seg = raw_seg.trim_matches(|c| matches!(c, '^' | '$' | '\\'));
        if seg.is_empty() {
            continue;
        }
        let seg = if let Some(rest) = seg.strip_prefix("${")
            && let Some(end) = rest.find('}')
            && end + 1 < rest.len()
        {
            &rest[end + 1..]
        } else {
            seg
        };
        let is_param = (seg.starts_with('{') && seg.ends_with('}'))
            || (seg.starts_with("${") && seg.ends_with('}'))
            || (seg.starts_with('<') && seg.ends_with('>'))
            || (seg.starts_with('(') && seg.ends_with(')'))
            || (seg.starts_with(':') && seg.len() >= 2)
            || seg.bytes().all(|b| b.is_ascii_digit());
        if is_param {
            out.push("*".to_string());
        } else {
            let lits = route_segments(seg);
            if !lits.is_empty() {
                out.extend(lits);
            }
        }
    }
    out
}

fn python_routes(node: Node, src: &str, prefix: &[String], out: &mut Vec<Route>, includes: &mut Vec<RouteInclude>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    if node.kind() == "call"
        && let Some((pattern, target)) = route_call(node, src)
    {
        if let Some(view) = view_name(target, src) {
            let open = is_registered_router(node, src) || is_open_route(&pattern);
            out.extend(routes_for(prefix, &pattern, &view, None, open));
        } else {
            let mut nested = prefix.to_vec();
            nested.extend(prefix_shape(&pattern));
            if let Some(module) = django_include_specifier(target, src).and_then(|s| s.strip_prefix(DJANGO_INCLUDE_MARKER).map(str::to_string)) {
                includes.push(RouteInclude { prefix: nested.clone(), module, external: false });
            }
            python_routes(target, src, &nested, out, includes, depth + 1);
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

fn is_registered_router(call: Node, src: &str) -> bool {
    call.child_by_field_name("function").and_then(|f| node_text(f, src)).is_some_and(|f| f.ends_with(".register"))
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
    ts_has_backend_fw: bool,
    ts_router_prefixes: &'a HashMap<String, Vec<String>>,
    ts_created: &'a HashMap<String, Node<'a>>,
}

struct TsBindingsAcc<'a> {
    local_imports: &'a mut Vec<(String, String, String)>,
    local_exports: &'a mut Vec<(String, String)>,
    type_specs: &'a mut std::collections::HashSet<String>,
    value_specs: &'a mut std::collections::HashSet<String>,
}

fn visit(
    node: Node,
    ctx: &VisitCtx<'_>,
    ts_bindings: &mut TsBindingsAcc<'_>,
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
    let in_type_literal = kind == "literal_type" || (!py && kind == "decorator");
    let augmented = (!py && kind == "module")
        .then(|| node.child_by_field_name("name"))
        .flatten()
        .filter(|n| n.kind() == "string");
    let mut skip_first_arg_id: Option<usize> = None;

    if py {
        visit_python(node, src, line, py_router_prefixes, out);
    } else {
        let exported = in_export || kind == EXPORT_NODE;
        if IMPORT_NODES.contains(&kind) {
            if let Some(spec) = node.child_by_field_name("source").and_then(|s| string_value(s, src)) {
                let is_type_only = if kind == "import_statement" {
                    extract_ts_import_bindings(node, src, &spec, ts_bindings.local_imports, &mut out.bindings);
                    ts_import_is_type_only(node, src)
                } else {
                    extract_ts_reexport_bindings(node, src, &spec, &mut out.bindings);
                    ts_export_is_type_only(node, src)
                };
                if is_type_only {
                    ts_bindings.type_specs.insert(spec.clone());
                } else {
                    ts_bindings.value_specs.insert(spec.clone());
                }
                out.refs.push(RawRef { specifier: spec, line });
            } else if kind == EXPORT_NODE {
                extract_ts_local_exports(node, src, ts_bindings.local_exports, &mut out.default_export);
            }
        }
        if kind == "import_require_clause" {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if let Some(spec) = string_value(child, src) {
                    ts_bindings.value_specs.insert(spec.clone());
                    out.bindings.push(ImportBinding { specifier: spec.clone(), imported: "*".into(), exported: None });
                    out.refs.push(RawRef { specifier: spec, line });
                }
            }
        }
        if let Some(spec) = augmented.and_then(|n| string_value(n, src)).filter(|s| !s.contains('*')) {
            ts_bindings.type_specs.insert(spec.clone());
            out.refs.push(RawRef { specifier: spec, line });
        }
        if kind == "call_expression" {
            if let Some(spec) = import_call_specifier(node, src) {
                ts_bindings.value_specs.insert(spec.clone());
                extract_ts_require_bindings(node, src, &spec, ts_bindings.local_imports, &mut out.bindings);
                out.refs.push(RawRef { specifier: spec, line });
            }
            let mut is_route_decl = ts_is_mock_handler(node, src, ts_bindings.local_imports);
            if let Some(mount) = ts_router_mount(node, ctx, ts_bindings.local_imports) {
                out.router_mounts.push(mount);
                is_route_decl = true;
            } else if let Some(prefix) = ts_middleware_prefix(node, ctx, ts_bindings.local_imports) {
                out.open_prefixes.push(prefix);
                is_route_decl = true;
            }
            if !is_route_decl
                && let Some(routes) = ts_routes_from_call(node, src, ctx.ts_has_backend_fw, ctx.ts_router_prefixes)
            {
                out.routes.extend(routes);
                is_route_decl = true;
            }
            if is_route_decl {
                skip_first_arg_id = ts_first_arg_node(node).map(|n| n.id());
            } else {
                if let Some(name) = ts_called_name(node, src, ts_bindings.local_imports) {
                    out.called_names.push(name);
                }
                if let Some(fc) = extract_ts_frontend_call(node, src, ctx.ts_created) {
                    out.frontend_calls.push(fc);
                }
                if let Some(u) = ts_first_string_arg(node, src).filter(|r| r.starts_with('/')).and_then(|r| normalize_url(&r)) {
                    out.urls.push(u);
                }
            }
        }
        if kind == "member_expression"
            && let Some(qual) = ts_imported_member_ref(node, src, ts_bindings.local_imports)
        {
            out.called_names.push(qual);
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
            || skip_first_arg_id.is_some_and(|id| id == child.id())
            || augmented.is_some_and(|n| n.id() == child.id())
            || subscript_index.is_some_and(|ix| ix.id() == child.id())
            || router_value.is_some_and(|v| v.id() == child.id())
            || in_type_literal;
        if skip_first_arg_id.is_some() && arguments.is_some_and(|a| a.id() == child.id()) {
            let mut arg_cur = child.walk();
            for arg in child.children(&mut arg_cur) {
                let arg_spec = child_spec || skip_first_arg_id.is_some_and(|id| id == arg.id());
                visit(arg, ctx, ts_bindings, in_export || kind == EXPORT_NODE, arg_spec, depth + 2, out);
            }
            continue;
        }
        visit(child, ctx, ts_bindings, in_export || kind == EXPORT_NODE, child_spec, depth + 1, out);
    }
}

fn ts_has_type_keyword(node: Node, src: &str) -> bool {
    let mut cur = node.walk();
    node.children(&mut cur)
        .any(|c| !c.is_named() && node_text(c, src) == Some("type"))
}

fn ts_import_is_type_only(node: Node, src: &str) -> bool {
    if ts_has_type_keyword(node, src) {
        return true;
    }
    let mut cur = node.walk();
    let Some(clause) = node.children(&mut cur).find(|c| c.kind() == "import_clause") else {
        return false;
    };
    let mut c2 = clause.walk();
    let mut saw_named = false;
    for child in clause.children(&mut c2) {
        match child.kind() {
            "identifier" | "namespace_import" => return false,
            "named_imports" => {
                saw_named = true;
                let mut nc = child.walk();
                let mut count = 0usize;
                for spec in child.children(&mut nc).filter(|n| n.kind() == "import_specifier") {
                    count += 1;
                    if !ts_has_type_keyword(spec, src) {
                        return false;
                    }
                }
                if count == 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    saw_named
}

fn ts_export_is_type_only(node: Node, src: &str) -> bool {
    if ts_has_type_keyword(node, src) {
        return true;
    }
    let mut cur = node.walk();
    let Some(clause) = node.children(&mut cur).find(|c| c.kind() == "export_clause") else {
        return false;
    };
    let mut ec = clause.walk();
    let mut count = 0usize;
    for spec in clause.children(&mut ec).filter(|n| n.kind() == "export_specifier") {
        count += 1;
        if !ts_has_type_keyword(spec, src) {
            return false;
        }
    }
    count > 0
}

fn ts_ident_text<'a>(node: Node, src: &'a str) -> Option<&'a str> {
    if node.kind() == "string" {
        return node_text(node, src).and_then(unquote_exact);
    }
    node_text(node, src)
}

fn extract_ts_import_bindings(
    node: Node,
    src: &str,
    spec: &str,
    local_imports: &mut Vec<(String, String, String)>,
    out: &mut Vec<ImportBinding>,
) {
    let mut cur = node.walk();
    let Some(clause) = node.children(&mut cur).find(|c| c.kind() == "import_clause") else {
        return;
    };
    let mut c2 = clause.walk();
    for child in clause.children(&mut c2) {
        match child.kind() {
            "identifier" => {
                if let Some(local) = node_text(child, src) {
                    local_imports.push((local.to_string(), spec.to_string(), "default".into()));
                }
                out.push(ImportBinding { specifier: spec.to_string(), imported: "default".into(), exported: None });
            }
            "namespace_import" => {
                let mut nc = child.walk();
                if let Some(local) = child.children(&mut nc).find(|n| n.kind() == "identifier").and_then(|n| node_text(n, src)) {
                    local_imports.push((local.to_string(), spec.to_string(), "*".into()));
                }
                out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: None });
            }
            "named_imports" => {
                let mut nc = child.walk();
                for item in child.children(&mut nc).filter(|n| n.kind() == "import_specifier") {
                    if let Some(orig) = item.child_by_field_name("name").and_then(|n| ts_ident_text(n, src)) {
                        let local = item.child_by_field_name("alias").and_then(|n| node_text(n, src)).unwrap_or(orig);
                        local_imports.push((local.to_string(), spec.to_string(), orig.to_string()));
                        out.push(ImportBinding { specifier: spec.to_string(), imported: orig.to_string(), exported: None });
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_ts_reexport_bindings(node: Node, src: &str, spec: &str, out: &mut Vec<ImportBinding>) {
    let mut cur = node.walk();
    let mut found_clause = false;
    let mut saw_star = false;
    for child in node.children(&mut cur) {
        match child.kind() {
            "export_clause" => {
                found_clause = true;
                let mut ec = child.walk();
                for item in child.children(&mut ec).filter(|n| n.kind() == "export_specifier") {
                    if let Some(orig) = item.child_by_field_name("name").and_then(|n| ts_ident_text(n, src)) {
                        let alias = item.child_by_field_name("alias").and_then(|n| ts_ident_text(n, src)).unwrap_or(orig);
                        out.push(ImportBinding {
                            specifier: spec.to_string(),
                            imported: orig.to_string(),
                            exported: Some(alias.to_string()),
                        });
                    }
                }
            }
            "namespace_export" => {
                found_clause = true;
                let mut nc = child.walk();
                let alias = child
                    .children(&mut nc)
                    .find(|n| n.kind() == "identifier")
                    .and_then(|n| node_text(n, src))
                    .unwrap_or("*");
                out.push(ImportBinding {
                    specifier: spec.to_string(),
                    imported: "*".into(),
                    exported: Some(alias.to_string()),
                });
            }
            "*" => saw_star = true,
            _ => {}
        }
    }
    if !found_clause && saw_star {
        out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: Some("*".into()) });
    }
}

fn extract_ts_local_exports(
    node: Node,
    src: &str,
    local_exports: &mut Vec<(String, String)>,
    default_export: &mut Option<String>,
) {
    let mut cur = node.walk();
    let mut saw_default = false;
    for child in node.children(&mut cur) {
        if !child.is_named() {
            if node_text(child, src) == Some("default") {
                saw_default = true;
            }
            continue;
        }
        if child.kind() == "export_clause" {
            let mut ec = child.walk();
            for item in child.children(&mut ec).filter(|n| n.kind() == "export_specifier") {
                if let Some(local) = item.child_by_field_name("name").and_then(|n| node_text(n, src)) {
                    let exported = item.child_by_field_name("alias").and_then(|n| ts_ident_text(n, src)).unwrap_or(local);
                    local_exports.push((local.to_string(), exported.to_string()));
                }
            }
        } else if saw_default {
            match child.kind() {
                "identifier" => {
                    if let Some(name) = node_text(child, src) {
                        local_exports.push((name.to_string(), "default".into()));
                        if default_export.is_none() {
                            *default_export = Some(name.to_string());
                        }
                    }
                }
                "function_declaration" | "generator_function_declaration" | "class_declaration" | "abstract_class_declaration" => {
                    if default_export.is_none()
                        && let Some(name) = child.child_by_field_name("name").and_then(|n| node_text(n, src))
                    {
                        *default_export = Some(name.to_string());
                    }
                }
                _ => {}
            }
            break;
        }
    }
}

fn extract_ts_require_bindings(
    call: Node,
    src: &str,
    spec: &str,
    local_imports: &mut Vec<(String, String, String)>,
    out: &mut Vec<ImportBinding>,
) {
    if let Some(parent) = call.parent().filter(|p| p.kind() == "variable_declarator")
        && let Some(lhs) = parent.child_by_field_name("name")
    {
        if lhs.kind() == "identifier"
            && let Some(local) = node_text(lhs, src)
        {
            local_imports.push((local.to_string(), spec.to_string(), "*".into()));
            out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: None });
            return;
        }
        if lhs.kind() == "object_pattern" {
            let mut cur = lhs.walk();
            let mut matched = false;
            for child in lhs.children(&mut cur) {
                match child.kind() {
                    "shorthand_property_identifier_pattern" => {
                        if let Some(name) = node_text(child, src) {
                            matched = true;
                            local_imports.push((name.to_string(), spec.to_string(), name.to_string()));
                            out.push(ImportBinding { specifier: spec.to_string(), imported: name.to_string(), exported: None });
                        }
                    }
                    "pair_pattern" => {
                        if let Some(orig) = child.child_by_field_name("key").and_then(|n| ts_ident_text(n, src)) {
                            matched = true;
                            let local = child
                                .child_by_field_name("value")
                                .filter(|v| v.kind() == "identifier")
                                .and_then(|v| node_text(v, src))
                                .unwrap_or(orig);
                            local_imports.push((local.to_string(), spec.to_string(), orig.to_string()));
                            out.push(ImportBinding { specifier: spec.to_string(), imported: orig.to_string(), exported: None });
                        }
                    }
                    "rest_pattern" => {
                        matched = true;
                        out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: None });
                    }
                    _ => {}
                }
            }
            if matched {
                return;
            }
        }
    }
    out.push(ImportBinding { specifier: spec.to_string(), imported: "*".into(), exported: None });
}

fn call_args_are_non_request(node: Node, src: &str) -> bool {
    let Some(callee) = node.child_by_field_name("function") else {
        return false;
    };
    if callee.kind() == "identifier" {
        return matches!(
            node_text(callee, src),
            Some("createFileRoute" | "createLazyFileRoute" | "createRootRoute")
        );
    }
    if callee.kind() != "member_expression" {
        return false;
    }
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

fn python_mount_prefix(call: Node, src: &str) -> Option<OpenPrefix> {
    let callee = node_text(call.child_by_field_name("function")?, src)?;
    let args = positional_py_args(call.child_by_field_name("arguments")?);
    if !callee.ends_with(".mount") || args.len() < 2 {
        return None;
    }
    let prefix = prefix_shape(&string_value(args[0], src).filter(|p| p.starts_with('/'))?);
    (!prefix.is_empty()).then_some(OpenPrefix { prefix, external: true })
}

fn python_routes_from_call(call: Node, src: &str, router_prefixes: &HashMap<String, Vec<String>>) -> Option<Vec<Route>> {
    let callee = call.child_by_field_name("function").filter(|c| c.kind() == "attribute")?;
    let name = node_text(callee.child_by_field_name("attribute")?, src)?;
    if !matches!(name, "add_url_rule" | "add_api_route") {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let positional = positional_py_args(args);
    let pattern = string_value(*positional.first()?, src)?;
    let handler = python_kwarg_node(args, src, &["view_func", "endpoint"])
        .or_else(|| positional.iter().skip(1).copied().find(|a| a.kind() != "string"));
    let view = handler.and_then(|h| view_name(h, src)).unwrap_or_else(|| pattern.clone());
    let prefix = callee.child_by_field_name("object").and_then(|o| node_text(o, src)).and_then(|o| router_prefixes.get(o));
    Some(routes_for(prefix.map_or(&[], Vec::as_slice), &pattern, &view, python_methods_kwarg(args, src), is_open_route(&pattern)))
}

fn visit_python(node: Node, src: &str, line: usize, router_prefixes: &HashMap<String, Vec<String>>, out: &mut FileParse) {
    match node.kind() {
        "import_statement" => {
            for spec in python_import_names(node, src) {
                out.bindings.push(ImportBinding {
                    specifier: spec.clone(),
                    imported: "*".into(),
                    exported: None,
                });
                out.refs.push(RawRef { specifier: spec, line });
            }
        }
        "import_from_statement" => {
            if let Some(spec) = python_from_module(node, src) {
                let sep = if spec.ends_with('.') { "" } else { "." };
                for (name, alias) in python_from_bindings(node, src) {
                    if name == "*" {
                        out.bindings.push(ImportBinding {
                            specifier: spec.clone(),
                            imported: "*".into(),
                            exported: Some("*".into()),
                        });
                    } else {
                        out.py_members.push(RawRef { specifier: format!("{spec}{sep}{name}"), line });
                        out.bindings.push(ImportBinding {
                            specifier: spec.clone(),
                            imported: name,
                            exported: Some(alias),
                        });
                    }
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
            out.open_prefixes.extend(python_mount_prefix(node, src));
            out.routes.extend(python_routes_from_call(node, src, router_prefixes).unwrap_or_default());
            if let Some(u) = path_call_string(node, src).and_then(|r| normalize_url(&r)) {
                out.urls.push(u);
            }
        }
        "decorator" => {
            if let Some(u) = first_string_descendant(node, src).and_then(|r| normalize_url(&r)) {
                out.urls.push(u);
            }
        }
        "assignment" => {
            if let (Some(left), Some(right)) = (node.child_by_field_name("left"), node.child_by_field_name("right"))
                && left.kind() == "identifier"
                && let Some(name) = node_text(left, src)
                && name.len() >= 3
                && name.bytes().any(|b| b.is_ascii_uppercase())
                && let Some(val) = string_value(right, src).filter(|s| s.starts_with('/'))
            {
                let segs = route_segments(&val);
                if !segs.is_empty() {
                    out.py_path_consts.push((name.to_string(), segs));
                }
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

fn python_from_bindings(node: Node, src: &str) -> Vec<(String, String)> {
    let (mut out, mut after_import, mut cursor) = (Vec::new(), false, node.walk());
    for child in node.children(&mut cursor) {
        if !child.is_named() {
            after_import |= node_text(child, src) == Some("import");
            continue;
        }
        if !after_import { continue; }
        match child.kind() {
            "wildcard_import" => out.push(("*".into(), "*".into())),
            "dotted_name" => {
                if let Some(t) = node_text(child, src).filter(|t| is_identifier(t)) {
                    out.push((t.to_string(), t.to_string()));
                }
            }
            "aliased_import" => {
                if let Some(orig) = child.child_by_field_name("name").and_then(|n| node_text(n, src)).filter(|t| is_identifier(t)) {
                    let alias = child
                        .child_by_field_name("alias")
                        .and_then(|n| node_text(n, src))
                        .filter(|t| is_identifier(t))
                        .unwrap_or(orig);
                    out.push((orig.to_string(), alias.to_string()));
                }
            }
            _ => {}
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
                let shape = prefix_shape(&prefix);
                if !shape.is_empty() {
                    map.insert(var.to_string(), shape);
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor).filter(|c| c.is_named()));
    }
    map
}

pub(crate) fn normalize_http_method(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => Some("GET".into()),
        "POST" => Some("POST".into()),
        "PUT" => Some("PUT".into()),
        "PATCH" => Some("PATCH".into()),
        "DELETE" => Some("DELETE".into()),
        "HEAD" => Some("HEAD".into()),
        "OPTIONS" => Some("OPTIONS".into()),
        _ => None,
    }
}

fn python_kwarg_node<'a>(args: Node<'a>, src: &str, keys: &[&str]) -> Option<Node<'a>> {
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor).filter(|c| c.kind() == "keyword_argument") {
        let name = child.child_by_field_name("name").and_then(|n| node_text(n, src))?;
        if keys.contains(&name) {
            return child.child_by_field_name("value");
        }
    }
    None
}

fn python_router_mount(node: Node, src: &str) -> Option<RouterMount> {
    let callee = node.child_by_field_name("function").filter(|c| c.kind() == "attribute")?;
    let method = node_text(callee.child_by_field_name("attribute")?, src)?;
    if !matches!(method, "include_router" | "register_blueprint") {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let router = node_text(*positional_py_args(args).first()?, src)?;
    let external = router.contains('(');
    let target = router.split('.').next()?.trim();
    if !is_identifier(target) {
        return None;
    }
    let Some(prefix_node) = python_kwarg_node(args, src, &["prefix", "url_prefix"]) else {
        return Some(RouterMount { prefix: Vec::new(), target: target.to_string(), external, prefix_const: None });
    };
    if let Some(lit) = string_value(prefix_node, src) {
        return Some(RouterMount { prefix: prefix_shape(&lit), target: target.to_string(), external, prefix_const: None });
    }
    // Support runtime/config constant prefixes like `prefix=settings.API_V1_STR` or `prefix=API_V1_STR`.
    let const_name = match prefix_node.kind() {
        "identifier" => node_text(prefix_node, src),
        "attribute" => prefix_node.child_by_field_name("attribute").and_then(|a| node_text(a, src)),
        _ => None,
    }?;
    (is_identifier(const_name) && const_name.len() >= 3).then(|| RouterMount {
        prefix: Vec::new(),
        target: target.to_string(),
        external,
        prefix_const: Some(const_name.to_string()),
    })
}

fn python_methods_kwarg(args: Node, src: &str) -> Option<String> {
    let methods = python_kwarg_node(args, src, &["methods"])?;
    let mut cursor = methods.walk();
    let mut verbs = methods.named_children(&mut cursor).filter_map(|c| string_value(c, src).and_then(|s| normalize_http_method(&s)));
    verbs.next().filter(|_| verbs.next().is_none())
}

fn decorator_route_info(decorator: Node, src: &str) -> Option<(Option<String>, Option<String>, String)> {
    let mut cursor = decorator.walk();
    let call = decorator.children(&mut cursor).find(|c| c.kind() == "call")?;
    let callee = call.child_by_field_name("function").filter(|c| c.kind() == "attribute")?;
    let name = node_text(callee.child_by_field_name("attribute")?, src)?;
    if !matches!(name, "route" | "get" | "post" | "put" | "patch" | "delete" | "head" | "options" | "trace" | "api_route") {
        return None;
    }
    let receiver = callee.child_by_field_name("object").and_then(|o| node_text(o, src)).map(str::to_string);
    let args = call.child_by_field_name("arguments")?;
    let http_method = normalize_http_method(name).or_else(|| python_methods_kwarg(args, src));
    Some((receiver, http_method, string_value(*positional_py_args(args).first()?, src)?))
}

fn push_decorator_routes(func: Node, src: &str, router_prefixes: &HashMap<String, Vec<String>>, out: &mut FileParse) {
    let Some(parent) = func.parent().filter(|p| p.kind() == "decorated_definition") else { return };
    let Some(view) = func.child_by_field_name("name").and_then(|n| node_text(n, src)).map(str::to_string) else { return };
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor).filter(|c| c.kind() == "decorator") {
        let Some((receiver, http_method, pattern)) = decorator_route_info(child, src) else { continue };
        let prefix = receiver.as_deref().and_then(|r| router_prefixes.get(r)).map_or(&[][..], Vec::as_slice);
        if prefix.is_empty() && !pattern.contains('/') {
            continue;
        }
        let routes = routes_for(prefix, &pattern, &view, http_method, is_open_route(&pattern));
        if routes[0].segments.is_empty() && !pattern.starts_with('/') {
            continue;
        }
        if !prefix.is_empty()
            && let Some(u) = normalize_url(&format!("{}/{}", prefix.join("/").replace('*', "{}"), pattern.trim_start_matches('/')))
        {
            out.urls.push(u);
        }
        out.routes.extend(routes);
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

const TS_BACKEND_MARKERS: &[&str] = &[
    "express", "hono", "fastify", "koa", "polka", "restify", "Router(", "new Hono",
];
const TS_SAME_ORIGIN_CLIENTS: &[&str] = &["axios", "http", "httpclient", "fetch", "got", "ky", "superagent", "request", "$http", "$axios"];
const TS_CLIENT_RECEIVERS: &[&str] = &[
    "axios", "http", "httpclient", "fetch", "got", "ky", "superagent", "request",
    "client", "apiclient", "$http", "$axios",
];
const TS_PASS_THROUGH_MIDDLEWARE: &[&str] = &[
    "cors", "helmet", "ratelimit", "ratelimiter", "slowdown", "json", "urlencoded", "text", "raw", "compression", "compress",
    "morgan", "logger", "session", "cookiesession", "cookieparser", "bodyparser", "csrf", "csurf", "authenticate", "requireauth",
    "clerkmiddleware", "jwt", "bearerauth", "basicauth", "prettyjson", "secureheaders", "etag", "timeout", "multer",
];
const TS_OWN_ROUTERS: &[&str] = &["router", "koarouter", "express", "hono", "openapihono", "fastify"];
const TS_ROUTE_METHODS: &[&str] = &["get", "post", "put", "patch", "delete", "all"];

fn ts_has_backend_framework(src: &str) -> bool {
    TS_BACKEND_MARKERS.iter().any(|m| src.contains(m))
}

fn ts_first_arg_node(call: Node) -> Option<Node> {
    let args = call.child_by_field_name("arguments")?;
    let mut cur = args.walk();
    args.named_children(&mut cur).next()
}

fn ts_call_args<'a>(call: Node<'a>) -> Vec<Node<'a>> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut cur = args.walk();
    args.named_children(&mut cur).collect()
}

fn ts_is_router_receiver(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    matches!(low.as_str(), "app" | "router" | "server" | "fastify" | "hono" | "r" | "v1" | "v2")
        || low.ends_with("router")
        || low.ends_with("routes")
        || low.ends_with("app")
        || low.ends_with("server")
}

fn ts_receiver_leaf<'a>(obj: Node<'a>, src: &'a str) -> Option<&'a str> {
    let text = node_text(obj, src)?.trim();
    text.rsplit('.').next().map(str::trim)
}

fn ts_router_prefixes(root: Node, src: &str) -> HashMap<String, Vec<String>> {
    let (mut map, mut stack) = (HashMap::new(), vec![root]);
    while let Some(node) = stack.pop() {
        if node.kind() == "variable_declarator" {
            if let (Some(name_node), Some(val)) = (node.child_by_field_name("name"), node.child_by_field_name("value"))
                && name_node.kind() == "identifier"
                && val.kind() == "call_expression"
                && let Some(callee) = val.child_by_field_name("function").filter(|c| c.kind() == "member_expression")
                && callee.child_by_field_name("property").and_then(|p| node_text(p, src)) == Some("basePath")
                && let Some(var) = node_text(name_node, src)
                && let Some(prefix) = ts_first_string_arg(val, src)
            {
                let shape = prefix_shape(&prefix);
                if !shape.is_empty() {
                    map.insert(var.to_string(), shape);
                }
            }
            continue;
        }
        let mut cur = node.walk();
        stack.extend(node.children(&mut cur).filter(|c| c.is_named()));
    }
    map
}

fn ts_created_values<'t>(root: Node<'t>, src: &str) -> HashMap<String, Node<'t>> {
    let (mut created, mut stack) = (HashMap::new(), vec![root]);
    while let Some(node) = stack.pop() {
        let fields = match node.kind() {
            "variable_declarator" | "public_field_definition" => Some(("name", "value")),
            "field_definition" => Some(("property", "value")),
            "assignment_expression" => Some(("left", "right")),
            _ => None,
        };
        if let Some((name, value)) = fields
            && let Some(name) = node.child_by_field_name(name).and_then(|n| ts_receiver_leaf(n, src))
            && let Some(value) = node.child_by_field_name(value).filter(|v| matches!(v.kind(), "call_expression" | "new_expression"))
        {
            created.entry(name.to_string()).or_insert(value);
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    created
}

fn leading_identifier(text: &str) -> &str {
    let end = text.find(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').unwrap_or(text.len());
    &text[..end]
}

fn ts_may_serve_unread_routes(handler: Node, ctx: &VisitCtx<'_>, local_imports: &[(String, String, String)], hops: usize) -> bool {
    let callee = match handler.kind() {
        "arrow_function" | "function_expression" => return !ts_passes_requests_on(handler, ctx.src),
        "call_expression" => handler.child_by_field_name("function"),
        "new_expression" => handler.child_by_field_name("constructor"),
        _ => Some(handler),
    };
    let Some(text) = callee.and_then(|c| node_text(c, ctx.src)) else { return false };
    let leaf = text.rsplit('.').next().unwrap_or(text).to_ascii_lowercase();
    if TS_PASS_THROUGH_MIDDLEWARE.contains(&leaf.as_str()) || TS_OWN_ROUTERS.contains(&leaf.as_str()) {
        return false;
    }
    let root = leading_identifier(text);
    if let Some((_, spec, _)) = local_imports.iter().find(|(local, _, _)| local == root) {
        return !spec.starts_with(['.', '/', '#', '~']) && !spec.starts_with("@/");
    }
    hops > 0 && ctx.ts_created.get(root).is_some_and(|made| ts_may_serve_unread_routes(*made, ctx, local_imports, hops - 1))
}

fn ts_passes_requests_on(function: Node, src: &str) -> bool {
    let Some(params) = function.child_by_field_name("parameters") else { return false };
    params.named_child_count() > 2 || node_text(params, src).is_some_and(|p| p.contains("next"))
}

fn ts_mount_call<'a>(call: Node<'a>, ctx: &VisitCtx<'_>, methods: &[&str]) -> Option<(Vec<String>, Node<'a>)> {
    let callee = call.child_by_field_name("function").filter(|c| c.kind() == "member_expression")?;
    let method = node_text(callee.child_by_field_name("property")?, ctx.src)?;
    let recv = ts_receiver_leaf(callee.child_by_field_name("object")?, ctx.src)?;
    if !methods.contains(&method) || (!ctx.ts_has_backend_fw && !ts_is_router_receiver(recv)) {
        return None;
    }
    let args = ts_call_args(call);
    if args.len() < 2 {
        return None;
    }
    let prefix = prefix_shape(&string_value(args[0], ctx.src).filter(|p| p.starts_with('/'))?);
    (!prefix.is_empty()).then_some((prefix, *args.last()?))
}

fn ts_router_mount(call: Node, ctx: &VisitCtx<'_>, local_imports: &[(String, String, String)]) -> Option<RouterMount> {
    let (prefix, last) = ts_mount_call(call, ctx, &["use", "route"])?;
    let target = match last.kind() {
        "identifier" => node_text(last, ctx.src)?,
        "member_expression" => node_text(last, ctx.src)?.split('.').next()?.trim(),
        _ => return None,
    };
    let external = ts_may_serve_unread_routes(last, ctx, local_imports, 2);
    is_identifier(target).then(|| RouterMount { prefix, target: target.to_string(), external, prefix_const: None })
}

fn ts_middleware_prefix(call: Node, ctx: &VisitCtx<'_>, local_imports: &[(String, String, String)]) -> Option<OpenPrefix> {
    let (prefix, last) = ts_mount_call(call, ctx, &["use"])?;
    let is_inline = matches!(last.kind(), "arrow_function" | "function_expression");
    if !ctx.ts_has_backend_fw || (is_inline && ts_passes_requests_on(last, ctx.src)) {
        return None;
    }
    Some(OpenPrefix { prefix, external: ts_may_serve_unread_routes(last, ctx, local_imports, 2) })
}

fn ts_is_mock_handler(call: Node, src: &str, local_imports: &[(String, String, String)]) -> bool {
    call.child_by_field_name("function")
        .filter(|c| c.kind() == "member_expression")
        .and_then(|c| node_text(c.child_by_field_name("object")?, src))
        .is_some_and(|object| local_imports.iter().any(|(local, spec, _)| local == object && spec.split('/').next() == Some("msw")))
}

fn resolve_local_import_orig<'a>(local: &'a str, local_imports: &'a [(String, String, String)]) -> &'a str {
    local_imports
        .iter()
        .find(|(loc, _, orig)| loc == local && orig != "*" && orig != "default")
        .map_or(local, |(_, _, orig)| orig.as_str())
}

fn ts_imported_member_ref(member: Node, src: &str, local_imports: &[(String, String, String)]) -> Option<String> {
    let obj = member.child_by_field_name("object").filter(|n| n.kind() == "identifier")?;
    let obj_name = node_text(obj, src)?;
    let (_, _, orig) = local_imports.iter().find(|(loc, _, _)| loc == obj_name)?;
    let prop = member.child_by_field_name("property").and_then(|p| node_text(p, src))?;
    if prop.len() < 4 || !is_js_identifier(prop) || COMMON_CALL_NAMES.contains(&prop) {
        return None;
    }
    let owner = if orig != "*" && orig != "default" { orig.as_str() } else { obj_name };
    Some(format!("{owner}.{prop}"))
}

fn ts_called_name(call: Node, src: &str, local_imports: &[(String, String, String)]) -> Option<String> {
    let func = call.child_by_field_name("function")?;
    match func.kind() {
        "identifier" => {
            let raw = node_text(func, src)?;
            let name = resolve_local_import_orig(raw, local_imports);
            (name.len() >= 4 && is_js_identifier(name) && !COMMON_CALL_NAMES.contains(&name)).then(|| name.to_string())
        }
        "member_expression" => {
            let prop = func.child_by_field_name("property").and_then(|p| node_text(p, src))?;
            if prop.len() < 4 || !is_js_identifier(prop) || COMMON_CALL_NAMES.contains(&prop) {
                return None;
            }
            if let Some(obj) = func.child_by_field_name("object").filter(|n| n.kind() == "identifier")
                && let Some(obj_raw) = node_text(obj, src)
                && is_js_identifier(obj_raw)
            {
                let owner = resolve_local_import_orig(obj_raw, local_imports);
                return Some(format!("{owner}.{prop}"));
            }
            Some(prop.to_string())
        }
        _ => None,
    }
}

fn ts_string_or_template(node: Node, src: &str) -> Option<String> {
    match node.kind() {
        "string" => string_value(node, src),
        "template_string" => node_text(node, src).map(str::to_string),
        _ => None,
    }
}

fn ts_object_string_prop(obj: Node, src: &str, keys: &[&str]) -> Option<String> {
    if obj.kind() != "object" {
        return None;
    }
    let mut cur = obj.walk();
    for child in obj.named_children(&mut cur).filter(|c| c.kind() == "pair") {
        let key = child
            .child_by_field_name("key")
            .and_then(|k| node_text(k, src))
            .map(|s| s.trim_matches(|c| c == '\'' || c == '"'))?;
        if keys.contains(&key)
            && let Some(val) = child.child_by_field_name("value")
            && let Some(s) = ts_string_or_template(val, src)
        {
            return Some(s);
        }
    }
    None
}

fn ts_object_value<'a>(obj: Node<'a>, src: &str, keys: &[&str]) -> Option<Node<'a>> {
    let mut cursor = obj.walk();
    obj.named_children(&mut cursor)
        .filter(|c| c.kind() == "pair")
        .find(|c| ts_property_name(*c, src).is_some_and(|k| keys.contains(&k)))
        .and_then(|c| c.child_by_field_name("value"))
}

fn ts_property_name<'a>(pair: Node, src: &'a str) -> Option<&'a str> {
    Some(node_text(pair.child_by_field_name("key")?, src)?.trim_matches(['\'', '"']))
}

fn ts_fetch_method(init: Node, src: &str) -> Option<String> {
    let mut cursor = init.walk();
    let entries: Vec<Node> = init.named_children(&mut cursor).collect();
    for entry in entries.into_iter().rev() {
        match entry.kind() {
            "spread_element" => return None,
            "shorthand_property_identifier" if node_text(entry, src) == Some("method") => return None,
            "pair" if ts_property_name(entry, src) == Some("method") => {
                let value = entry.child_by_field_name("value")?;
                return ts_string_or_template(value, src).and_then(|m| normalize_http_method(m.trim_matches('`')));
            }
            _ => {}
        }
    }
    Some("GET".into())
}

fn ts_base_url(options: Node, src: &str) -> Option<String> {
    let value = ts_object_value(options, src, &["baseURL", "baseUrl", "prefixUrl"])?;
    let text = ts_string_or_template(value, src).or_else(|| node_text(value, src).map(str::to_string))?;
    let text = text.trim_matches('`').to_string();
    (!text.starts_with('/') && !text.is_empty()).then_some(text)
}

fn ts_client_of(receiver: &str, src: &str, created: &HashMap<String, Node<'_>>) -> Option<String> {
    if let Some(options) = created.get(receiver).map(|made| ts_call_args(*made)).and_then(|args| args.first().copied()).filter(|a| a.kind() == "object")
        && ts_object_value(options, src, &["baseURL", "baseUrl", "prefixUrl"]).is_some()
    {
        return ts_base_url(options, src).map(|base| if base.contains("://") { base } else { receiver.to_string() });
    }
    (!TS_SAME_ORIGIN_CLIENTS.contains(&receiver.to_ascii_lowercase().as_str())).then(|| receiver.to_string())
}

fn ts_enclosing_handler(node: Node, src: &str) -> Option<String> {
    let mut method_name: Option<String> = None;
    let mut cur = node.parent();
    while let Some(n) = cur {
        match n.kind() {
            "method_definition" if method_name.is_none() => {
                if let Some(name) = n.child_by_field_name("name").and_then(|x| node_text(x, src))
                    && is_js_identifier(name)
                    && name.len() >= 3
                {
                    method_name = Some(name.to_string());
                }
            }
            "class_declaration" | "class" | "abstract_class_declaration" => {
                if let Some(m) = method_name.take() {
                    if let Some(cls) = n.child_by_field_name("name").and_then(|x| node_text(x, src))
                        && is_js_identifier(cls)
                    {
                        return Some(format!("{cls}.{m}"));
                    }
                    return Some(m);
                }
            }
            "function_declaration" | "generator_function_declaration" | "variable_declarator"
                if method_name.is_none() =>
            {
                if let Some(name) = n.child_by_field_name("name").and_then(|x| node_text(x, src))
                    && is_js_identifier(name)
                    && name.len() >= 3
                {
                    return Some(name.to_string());
                }
            }
            _ => {}
        }
        cur = n.parent();
    }
    method_name
}

fn call_shape(raw_url: &str) -> Vec<String> {
    let after_base = raw_url
        .trim_start_matches('`')
        .strip_prefix("${")
        .and_then(|rest| rest.split_once('}'))
        .map(|(_, rest)| rest)
        .filter(|rest| rest.starts_with('/') && !rest.trim_matches(['/', '`']).is_empty());
    route_shape(after_base.unwrap_or(raw_url))
}

fn extract_ts_frontend_call(call: Node, src: &str, created: &HashMap<String, Node<'_>>) -> Option<FrontendCall> {
    let line = call.start_position().row + 1;
    let func = call.child_by_field_name("function")?;
    let args = ts_call_args(call);
    if args.is_empty() {
        return None;
    }

    // Pattern 1: Request-config object (`__request(OpenAPI, { method: 'GET', url: '/api/v1/items/' })`,
    // `axios({ method: 'POST', url: '...' })`, `client.get({ url: '/api/v1/items/' })`).
    let callee_verb = match func.kind() {
        "member_expression" => func
            .child_by_field_name("property")
            .and_then(|p| node_text(p, src))
            .and_then(normalize_http_method),
        _ => None,
    };
    let receiver = func.child_by_field_name("object").and_then(|o| ts_receiver_leaf(o, src));
    let client = || receiver.and_then(|r| ts_client_of(r, src, created));
    for &arg in &args {
        if arg.kind() == "object"
            && let Some(url_raw) = ts_object_string_prop(arg, src, &["url"])
        {
            let segments = route_segments(&url_raw);
            if !segments.is_empty() {
                let method = ts_object_string_prop(arg, src, &["method"])
                    .and_then(|m| normalize_http_method(&m))
                    .or_else(|| callee_verb.clone());
                let handler = ts_enclosing_handler(call, src);
                let shape = call_shape(&url_raw);
                return Some(FrontendCall { method, segments, handler, sdk_style: true, shape, raw: url_raw, line, client: ts_base_url(arg, src).or_else(client) });
            }
        }
    }

    // Pattern 2: `fetch(url, init?)`, `$fetch(url, init?)`, `useFetch(url, init?)`
    let callee_leaf = match func.kind() {
        "identifier" => node_text(func, src)?,
        "member_expression" => func.child_by_field_name("property").and_then(|p| node_text(p, src))?,
        _ => return None,
    };
    if matches!(callee_leaf, "fetch" | "$fetch" | "useFetch" | "ofetch") {
        let raw_url = ts_string_or_template(args[0], src)?;
        let segments = route_segments(&raw_url);
        if segments.is_empty() {
            return None;
        }
        let method = match args.get(1) {
            None => Some("GET".into()),
            Some(&init) if init.kind() == "object" => ts_fetch_method(init, src),
            Some(_) => None,
        };
        let shape = call_shape(&raw_url);
        let client = args.get(1).filter(|init| init.kind() == "object").and_then(|init| ts_base_url(*init, src));
        return Some(FrontendCall { method, segments, handler: ts_enclosing_handler(call, src), sdk_style: false, shape, raw: raw_url, line, client });
    }

    // Pattern 3: `http.get(url)`, `axios.post(url)`, `api.delete(url)`, `this.http.put(url)`, `ky.patch(url)`
    if func.kind() == "member_expression"
        && let Some(verb) = callee_verb
        && let Some(recv) = receiver
    {
        let recv_low = recv.to_ascii_lowercase();
        if HTTP_GET_RECEIVERS.iter().any(|r| recv_low.contains(r))
            && let Some(raw_url) = ts_string_or_template(args[0], src)
        {
            let segments = route_segments(&raw_url);
            if !segments.is_empty() {
                return Some(FrontendCall {
                    method: Some(verb),
                    segments,
                    handler: ts_enclosing_handler(call, src),
                    sdk_style: false,
                    shape: call_shape(&raw_url),
                    raw: raw_url,
                    line,
                    client: client(),
                });
            }
        }
    }
    None
}

fn ts_strings(node: Node, src: &str) -> Vec<String> {
    if node.kind() != "array" {
        return string_value(node, src).into_iter().collect();
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor).filter_map(|c| string_value(c, src)).collect()
}

fn ts_chained_route_path<'a>(call: Node<'a>, src: &'a str) -> Option<(&'a str, String)> {
    let callee = call.child_by_field_name("function").filter(|c| c.kind() == "member_expression")?;
    let method = node_text(callee.child_by_field_name("property")?, src)?;
    let object = callee.child_by_field_name("object")?;
    if method == "route" {
        let args = ts_call_args(call);
        let path = string_value(*args.first()?, src).filter(|p| args.len() == 1 && p.starts_with('/'))?;
        return Some((ts_receiver_leaf(object, src)?, path));
    }
    TS_ROUTE_METHODS.contains(&method).then(|| ts_chained_route_path(object, src)).flatten()
}

fn ts_routes_from_call(
    call: Node,
    src: &str,
    has_backend_fw: bool,
    router_prefixes: &HashMap<String, Vec<String>>,
) -> Option<Vec<Route>> {
    let callee = call.child_by_field_name("function").filter(|c| c.kind() == "member_expression")?;
    let method = node_text(callee.child_by_field_name("property")?, src)?;
    let object = callee.child_by_field_name("object")?;
    let args = ts_call_args(call);
    let last = *args.last()?;
    let build = |recv: &str, methods: &[Option<String>], paths: &[String], handler: Option<Node>| {
        let prefix = router_prefixes.get(recv).map_or(&[][..], Vec::as_slice);
        let named = handler.and_then(|h| ts_handler_name(h, src));
        let mut routes = Vec::new();
        for path in paths {
            for verb in methods {
                let view = named.map_or_else(|| ts_route_label(verb.as_deref().unwrap_or("ALL"), prefix, path), str::to_string);
                routes.extend(routes_for(prefix, path, &view, verb.clone(), is_open_route(path)));
            }
        }
        routes
    };

    if has_backend_fw && let Some((recv, path)) = ts_chained_route_path(call, src) {
        let methods = [normalize_http_method(method)];
        return Some(if method == "route" { Vec::new() } else { build(recv, &methods, &[path], Some(last)) });
    }
    let recv = ts_receiver_leaf(object, src)?;
    let is_router = has_backend_fw || ts_is_router_receiver(recv);
    if method == "route" && is_router && args.len() == 1 && last.kind() == "object" {
        let paths = ts_strings(ts_object_value(last, src, &["url", "path"])?, src);
        let verbs = ts_strings(ts_object_value(last, src, &["method"])?, src);
        let methods: Vec<Option<String>> = verbs.iter().map(|v| normalize_http_method(v)).collect();
        return Some(build(recv, &methods, &paths, ts_object_value(last, src, &["handler"]))).filter(|routes| !routes.is_empty());
    }
    if method == "on" && has_backend_fw && args.len() > 2 {
        let methods: Vec<Option<String>> = ts_strings(args[0], src).iter().map(|v| normalize_http_method(v)).collect();
        let paths: Vec<String> = ts_strings(args[1], src).into_iter().filter(|p| p.starts_with('/')).collect();
        return Some(build(recv, &methods, &paths, Some(last))).filter(|routes| !routes.is_empty());
    }
    if !TS_ROUTE_METHODS.contains(&method) {
        return None;
    }
    let recv_low = recv.to_ascii_lowercase();
    if TS_CLIENT_RECEIVERS.contains(&recv_low.as_str()) || (!has_backend_fw && recv_low == "api") {
        return None;
    }
    if args.len() < 2 {
        return None;
    }
    let raw_path = string_value(args[0], src)?;
    let has_prefix = router_prefixes.contains_key(recv);
    if !raw_path.starts_with('/') && !(raw_path.is_empty() && (has_prefix || has_backend_fw)) {
        return None;
    }
    let is_handler = match last.kind() {
        "arrow_function" | "function_expression" => true,
        "call_expression" => has_backend_fw && (recv_low == "api" || ts_is_router_receiver(recv) || !HTTP_GET_RECEIVERS.iter().any(|r| recv_low.contains(r))),
        _ => is_router && ts_handler_name(last, src).is_some(),
    };
    is_handler.then(|| build(recv, &[normalize_http_method(method)], &[raw_path], Some(last)))
}

fn ts_handler_name<'a>(handler: Node, src: &'a str) -> Option<&'a str> {
    let text = match handler.kind() {
        "identifier" => node_text(handler, src),
        "member_expression" => node_text(handler, src).and_then(|t| t.rsplit('.').next()),
        _ => None,
    };
    text.filter(|t| is_identifier(t))
}

fn ts_route_label(verb: &str, prefix: &[String], path: &str) -> String {
    let mut segments = literal_segments(prefix);
    segments.extend(route_segments(path));
    let label = if segments.is_empty() { path.to_string() } else { format!("/{}", segments.join("/")) };
    format!("{verb} {label}")
}

fn ts_decorator_call<'a>(dec: Node<'a>, src: &'a str) -> Option<(&'a str, Option<String>)> {
    let mut cur = dec.walk();
    let call = dec.named_children(&mut cur).find(|c| c.kind() == "call_expression")?;
    let name = call.child_by_field_name("function").and_then(|f| node_text(f, src))?.rsplit('.').next()?;
    let arg = ts_first_string_arg(call, src);
    Some((name, arg))
}

fn ts_nest_routes(root: Node, src: &str, out: &mut Vec<Route>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "class_declaration" {
            let mut decs = Vec::new();
            let mut cur = node.walk();
            for c in node.children(&mut cur) {
                if c.kind() == "decorator" {
                    decs.push(c);
                }
            }
            if let Some(parent) = node.parent().filter(|p| p.kind() == "export_statement") {
                let mut pcur = parent.walk();
                for c in parent.children(&mut pcur) {
                    if c.kind() == "decorator" {
                        decs.push(c);
                    }
                }
            }
            let ctrl_prefix = decs
                .into_iter()
                .find_map(|d| ts_decorator_call(d, src).filter(|(n, _)| *n == "Controller").map(|(_, a)| a));
            if let Some(prefix_opt) = ctrl_prefix
                && let Some(class_name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && let Some(body) = node.child_by_field_name("body")
            {
                let base_shape = prefix_opt.as_deref().map(prefix_shape).unwrap_or_default();
                let mut bcur = body.walk();
                let mut pending: Vec<Node> = Vec::new();
                for member in body.named_children(&mut bcur) {
                    if member.kind() == "decorator" {
                        pending.push(member);
                        continue;
                    }
                    if member.kind() == "method_definition" {
                        let mut mcur = member.walk();
                        for child in member.children(&mut mcur) {
                            if child.kind() == "decorator" {
                                pending.push(child);
                            }
                        }
                        if let Some(mname) = member.child_by_field_name("name").and_then(|n| node_text(n, src)) {
                            for dec in pending.drain(..) {
                                if let Some((dname, path_opt)) = ts_decorator_call(dec, src)
                                    && matches!(dname, "Get" | "Post" | "Put" | "Patch" | "Delete" | "All")
                                {
                                    let path = path_opt.unwrap_or_default();
                                    let view = format!("{class_name}.{mname}");
                                    let routes = routes_for(&base_shape, &path, &view, normalize_http_method(dname), is_open_route(&path));
                                    out.extend(routes.into_iter().filter(|r| !r.segments.is_empty()));
                                }
                            }
                        } else {
                            pending.clear();
                        }
                    } else {
                        pending.clear();
                    }
                }
            }
            continue;
        }
        let mut cur = node.walk();
        stack.extend(node.children(&mut cur).filter(|c| c.is_named()));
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
        assert_eq!(flask.routes, vec![Route { segments: vec!["api".into(), "users".into()], view: "users".into(), method: None, shape: vec!["api".into(), "users".into()], open: false }]);

        let fastapi = parse("@app.get('/items/{item_id}')\ndef read_item(): return None\n", Language::Python);
        assert_eq!(fastapi.routes, vec![Route { segments: vec!["items".into()], view: "read_item".into(), method: Some("GET".into()), shape: vec!["items".into(), "*".into()], open: false }]);

        for src in ["@pytest.mark.parametrize('/api/users', ['x'])\ndef c(): ...\n", "@login_required('/api/users')\ndef c(): ...\n", "@app.route(path='/api/users')\ndef u(): ...\n"] {
            assert!(parse(src, Language::Python).routes.is_empty());
        }
        assert_eq!(route_segments("^documents/(?P<pk>[^/.]+)/notes/$"), vec!["documents", "notes"]);
        assert!(route_segments("/1/x/").is_empty());
    }

    #[test]
    fn ts_backend_routes_and_client_exclusion() {
        let express = parse(
            "import express from 'express';\n\
             const app = express();\n\
             app.use('/api/v1', usersRouter);\n\
             app.get('/api/health', healthCheck);\n\
             app.post('/api/items/:id', (req, res) => res.json({}));\n",
            Language::Ts,
        );
        assert_eq!(
            express.router_mounts,
            vec![RouterMount { prefix: vec!["api".into(), "v1".into()], target: "usersRouter".into(), external: false, prefix_const: None }]
        );
        assert!(express.routes.contains(&Route { segments: vec!["api".into(), "health".into()], view: "healthCheck".into(), method: Some("GET".into()), shape: vec!["api".into(), "health".into()], open: false }));
        assert!(express.routes.contains(&Route { segments: vec!["api".into(), "items".into()], view: "POST /api/items".into(), method: Some("POST".into()), shape: vec!["api".into(), "items".into(), "*".into()], open: false }));
        assert!(express.url_segments.is_empty(), "route declaration paths must not leak into caller url_segments: {:?}", express.url_segments);

        let hono = parse(
            "import { Hono } from 'hono';\n\
             const api = new Hono().basePath('/api/v2');\n\
             api.get('/orders', listOrders);\n",
            Language::Ts,
        );
        assert!(hono.routes.contains(&Route { segments: vec!["api".into(), "v2".into(), "orders".into()], view: "listOrders".into(), method: Some("GET".into()), shape: vec!["api".into(), "v2".into(), "orders".into()], open: false }));

        let nest = parse(
            "import { Controller, Get, Post } from '@nestjs/common';\n\
             @Controller('api/billing')\n\
             export class BillingController {\n\
               @Get('invoices/:id')\n\
               getInvoice() { return null; }\n\
               @Post('charge')\n\
               charge() { return null; }\n\
             }\n",
            Language::Ts,
        );
        assert!(nest.routes.contains(&Route { segments: vec!["api".into(), "billing".into(), "invoices".into()], view: "BillingController.getInvoice".into(), method: Some("GET".into()), shape: vec!["api".into(), "billing".into(), "invoices".into(), "*".into()], open: false }));
        assert!(nest.routes.contains(&Route { segments: vec!["api".into(), "billing".into(), "charge".into()], view: "BillingController.charge".into(), method: Some("POST".into()), shape: vec!["api".into(), "billing".into(), "charge".into()], open: false }));

        // Frontend HTTP clients must never be misclassified as backend route declarations.
        for client_src in [
            "import axios from 'axios';\nexport const load = () => axios.get('/api/users', { headers: {} });\n",
            "export const save = (body: any) => api.post('/api/users', body);\n",
            "export class Svc { ask() { return this.http.post('/api/chat', {}); } }\n",
        ] {
            let out = parse(client_src, Language::Ts);
            assert!(out.routes.is_empty(), "client call misclassified as route: {:?} for {client_src}", out.routes);
        }

        // OpenAPI hey-api parenthesized & optional-chain SDK calls attribute to `Class.method` with shape.
        let sdk = parse(
            "export class ItemsService {\n\
               public static readItems(options?: any) {\n\
                 return (options?.client ?? client).get<Res, Err>({ responseType: 'json', url: '/api/v1/items/', ...options });\n\
               }\n\
               public static deleteItem(options?: any) {\n\
                 return (options?.client ?? client)?.delete<Res>({ url: '/api/v1/items/{id}', ...options });\n\
               }\n\
               public static patchItem(options?: any) {\n\
                 return client?.patch({ url: '/api/v1/items/{id}' });\n\
               }\n\
             }\n",
            Language::Ts,
        );
        assert!(sdk.http, "SDK calls must mark file as http");
        assert_eq!(sdk.frontend_calls.len(), 3);
        assert!(sdk.frontend_calls.iter().any(|c| {
            c.method.as_deref() == Some("GET")
                && c.handler.as_deref() == Some("ItemsService.readItems")
                && c.shape == vec!["api", "v1", "items"]
        }));
        assert!(sdk.frontend_calls.iter().any(|c| {
            c.method.as_deref() == Some("DELETE")
                && c.handler.as_deref() == Some("ItemsService.deleteItem")
                && c.shape == vec!["api", "v1", "items", "*"]
        }));
        assert!(sdk.frontend_calls.iter().any(|c| {
            c.method.as_deref() == Some("PATCH")
                && c.handler.as_deref() == Some("ItemsService.patchItem")
                && c.shape == vec!["api", "v1", "items", "*"]
        }));
    }
}
