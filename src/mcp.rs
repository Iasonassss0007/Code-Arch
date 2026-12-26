//! `codearch mcp`: JSON-RPC 2.0 stdio server delegating lookups to `query`.

use crate::{cache, freshness, inventory, query};
use query::{CallersTarget, FileSig, ImportMap, LookupOutcome, RouteMap};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const SUPPORTED_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LATEST_VERSION: &str = "2025-11-25";

struct LoadedImports {
    reverse: Rc<ImportMap>,
    forward: Rc<ImportMap>,
    analyzed: Rc<BTreeSet<String>>,
}

struct CachedImports {
    sig: FileSig,
    manifest_sig: Option<FileSig>,
    loaded: LoadedImports,
}

struct CachedRoutes {
    sig: FileSig,
    routes: Rc<RouteMap>,
}

struct CachedSymbols {
    sig: FileSig,
    symbols: Rc<cache::SymbolIndex>,
}

#[derive(Default)]
struct IndexCache {
    imports: HashMap<PathBuf, CachedImports>,
    routes: HashMap<PathBuf, CachedRoutes>,
    symbols: HashMap<PathBuf, CachedSymbols>,
}

pub struct Server {
    pub repo: Option<PathBuf>,
    pub dir: Option<PathBuf>,
    pub cache_base: Option<PathBuf>,
    pub refresh: bool,
    session_root: RefCell<Option<PathBuf>>,
    cache: RefCell<IndexCache>,
}

impl Server {
    pub fn new(repo: PathBuf, codearch_dir: Option<PathBuf>) -> Server {
        Self::build(Some(repo), codearch_dir, false)
    }

    pub fn auto(repo: Option<PathBuf>, codearch_dir: Option<PathBuf>) -> Server {
        Self::build(repo, codearch_dir, true)
    }

    fn build(repo: Option<PathBuf>, dir: Option<PathBuf>, refresh: bool) -> Server {
        Server {
            repo,
            dir,
            cache_base: None,
            refresh,
            session_root: RefCell::new(None),
            cache: RefCell::new(IndexCache::default()),
        }
    }

    pub fn with_refresh(mut self, refresh: bool) -> Server {
        self.refresh = refresh;
        self
    }

    pub fn with_cache_base(mut self, base: PathBuf) -> Server {
        self.cache_base = Some(base);
        self
    }

    pub fn serve<R: BufRead, W: Write>(&self, reader: R, mut writer: W) {
        for line in reader.lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            if let Some(reply) = self.handle_line(&line) {
                let _ = writeln!(writer, "{reply}");
                let _ = writer.flush();
            }
        }
    }

    fn handle_line(&self, line: &str) -> Option<String> {
        let msg: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return Some(error_reply(None, -32700, "Parse error").to_string()),
        };
        self.handle(&msg).map(|v| v.to_string())
    }

    fn handle(&self, msg: &serde_json::Value) -> Option<serde_json::Value> {
        let obj = msg.as_object()?;
        let method = obj.get("method")?.as_str()?;
        if method.starts_with("notifications/") || !obj.contains_key("id") {
            return None;
        }
        let id = obj.get("id").cloned().unwrap_or(serde_json::Value::Null);
        Some(match method {
            "initialize" => result_reply(&id, self.initialize(msg)),
            "tools/list" => result_reply(&id, tools_list()),
            "tools/call" => self.tools_call(&id, msg),
            "server/discover" => result_reply(&id, discover()),
            "ping" => result_reply(&id, serde_json::json!({})),
            _ => error_reply(Some(&id), -32601, &format!("Method not found: {method}")),
        })
    }

    fn initialize(&self, msg: &serde_json::Value) -> serde_json::Value {
        let params = msg.get("params");
        if let Some(root) = params.and_then(extract_session_root) {
            *self.session_root.borrow_mut() = Some(root);
        }
        let requested = params.and_then(|p| p.get("protocolVersion")).and_then(|v| v.as_str()).unwrap_or("");
        let version = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { LATEST_VERSION };
        serde_json::json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "codearch", "version": env!("CARGO_PKG_VERSION")},
        })
    }

    fn tools_call(&self, id: &serde_json::Value, msg: &serde_json::Value) -> serde_json::Value {
        let params = msg.get("params").unwrap_or(&serde_json::Value::Null);
        let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let args = params.get("arguments").unwrap_or(&serde_json::Value::Null);
        match name {
            "importers" | "deps" => self.call_file_tool(id, name, args),
            "route_callers" => self.call_route_callers(id, args),
            "impact" => self.call_impact(id, args),
            "cycles" => self.call_cycles(id, args),
            "check" => self.call_check(id, args),
            "broken_imports" => self.call_broken_imports(id, args),
            "api_mismatches" => self.call_api_mismatches(id, args),
            _ => error_reply(Some(id), -32602, &format!("Unknown tool: {name}")),
        }
    }

    fn resolve_context(&self, args: &serde_json::Value, file_hint: Option<&str>) -> (PathBuf, PathBuf) {
        let default_repo = self
            .repo
            .clone()
            .or_else(|| self.session_root.borrow().clone())
            .unwrap_or_else(|| PathBuf::from("."));
        let repo = args
            .get("repo")
            .and_then(|r| r.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| file_hint.and_then(|h| infer_repo_for_file(h, &default_repo, self.repo.is_some())))
            .unwrap_or(default_repo);
        let dir = resolve_index_dir(&repo, self.dir.as_deref(), self.cache_base.as_deref());
        (repo, dir)
    }

    fn load_imports(&self, dir: &Path, repo: &Path) -> Result<LoadedImports, String> {
        let sig = query::file_sig(&dir.join("imports.md")).ok_or_else(|| {
            format!("no .codearch/imports.md under {}; run codearch {} first", dir.display(), repo.display())
        })?;
        let manifest_sig = query::file_sig(&dir.join("cache").join("manifest.json"));
        if let Some(hit) = self.cache.borrow().imports.get(dir)
            && hit.sig == sig
            && hit.manifest_sig == manifest_sig
        {
            return Ok(LoadedImports {
                reverse: Rc::clone(&hit.loaded.reverse),
                forward: Rc::clone(&hit.loaded.forward),
                analyzed: Rc::clone(&hit.loaded.analyzed),
            });
        }
        let text = query::index_text(dir, "imports.md", &repo.display().to_string())?;
        let reverse = Rc::new(query::parse_imports(&text));
        let forward = Rc::new(query::forward_index(&reverse));
        let analyzed = Rc::new(query::analyzed_paths(dir));
        self.cache.borrow_mut().imports.insert(
            dir.to_path_buf(),
            CachedImports {
                sig,
                manifest_sig,
                loaded: LoadedImports {
                    reverse: Rc::clone(&reverse),
                    forward: Rc::clone(&forward),
                    analyzed: Rc::clone(&analyzed),
                },
            },
        );
        Ok(LoadedImports { reverse, forward, analyzed })
    }

    fn load_routes(&self, dir: &Path, repo: &Path) -> Result<Rc<RouteMap>, String> {
        let sig = query::file_sig(&dir.join("routes.md")).ok_or_else(|| {
            format!("no .codearch/routes.md under {}; run codearch {} first", dir.display(), repo.display())
        })?;
        if let Some(hit) = self.cache.borrow().routes.get(dir)
            && hit.sig == sig
        {
            return Ok(Rc::clone(&hit.routes));
        }
        let text = query::index_text(dir, "routes.md", &repo.display().to_string())?;
        let routes = Rc::new(query::parse_routes(&text));
        self.cache.borrow_mut().routes.insert(dir.to_path_buf(), CachedRoutes { sig, routes: Rc::clone(&routes) });
        Ok(routes)
    }

    fn load_symbols(&self, dir: &Path, repo: &Path) -> Result<Rc<cache::SymbolIndex>, String> {
        let path = dir.join("cache").join("symbols.json");
        let sig = query::file_sig(&path).ok_or_else(|| {
            format!("no symbol index under {}; pass --refresh or run codearch {} first", dir.display(), repo.display())
        })?;
        if let Some(hit) = self.cache.borrow().symbols.get(dir)
            && hit.sig == sig
        {
            return Ok(Rc::clone(&hit.symbols));
        }
        let symbols = cache::SymbolIndex::load(dir).ok_or_else(|| {
            format!("stale symbol index under {}; pass --refresh or run codearch {} first", dir.display(), repo.display())
        })?;
        let symbols = Rc::new(symbols);
        self.cache
            .borrow_mut()
            .symbols
            .insert(dir.to_path_buf(), CachedSymbols { sig, symbols: Rc::clone(&symbols) });
        Ok(symbols)
    }

    fn call_file_tool(&self, id: &serde_json::Value, name: &str, args: &serde_json::Value) -> serde_json::Value {
        let Some(path) = args.get("path").and_then(|p| p.as_str()) else {
            return tool_error(id, &format!("{name} needs a 'path' string argument"));
        };
        let limit = match parse_positive_usize(args.get("limit"), &format!("{name} 'limit'")) {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let (symbol, depth) = if name == "importers" {
            let symbol = match args.get("symbol") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
                _ => return tool_error(id, "importers 'symbol' must be a non-empty string"),
            };
            let depth = match parse_positive_usize(args.get("depth"), "importers 'depth'") {
                Ok(v) => v,
                Err(msg) => return tool_error(id, &msg),
            };
            (symbol, depth)
        } else {
            (None, None)
        };
        let (repo, dir) = self.resolve_context(args, Some(path));
        let target = match query::normalize_target(&repo, path) {
            Ok(t) => t,
            Err(e) => return tool_error(id, &e),
        };
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let loaded = match self.load_imports(&dir, &repo) {
            Ok(loaded) => loaded,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let outcome = if name == "deps" {
            query::answer_deps_limited(&loaded.reverse, Some(&loaded.forward), &loaded.analyzed, &target, limit, fresh)
        } else if let Some(sym) = symbol.as_deref() {
            let symbols = match self.load_symbols(&dir, &repo) {
                Ok(s) => s,
                Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
            };
            if !query::is_indexed(&loaded.reverse, &loaded.analyzed, &target)
                && let Some((name, _)) = query::package_as_target(&symbols, path)
            {
                return tool_error(id, &query::symbol_needs_a_file(&name));
            }
            query::answer_symbol_importers(
                &query::SymbolImportersInput {
                    index: &loaded.reverse,
                    symbols: &symbols,
                    analyzed: &loaded.analyzed,
                    target: &target,
                    symbol: sym,
                    depth,
                    limit,
                },
                fresh,
            )
        } else if !query::is_indexed(&loaded.reverse, &loaded.analyzed, &target)
            && let Some(package) = self.load_symbols(&dir, &repo).ok().and_then(|s| query::package_as_target(&s, path))
        {
            query::answer_package_importers(&loaded.reverse, package, depth, limit, fresh)
        } else {
            query::answer_importers_limited(&loaded.reverse, &loaded.analyzed, &target, depth, limit, fresh)
        };
        reply_outcome(id, outcome)
    }

    fn call_route_callers(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let non_empty = |k| args.get(k).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
        let target = match (non_empty("view"), non_empty("path")) {
            (Some(_), Some(_)) => return tool_error(id, "route_callers takes either 'view' or 'path', not both"),
            (None, None) => return tool_error(id, "route_callers needs a 'view' or 'path' string argument"),
            (Some(v), None) => CallersTarget::View(v),
            (None, Some(p)) => CallersTarget::Path(p),
        };
        let limit = match parse_positive_usize(args.get("limit"), "route_callers 'limit'") {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let (repo, dir) = self.resolve_context(args, None);
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let routes = match self.load_routes(&dir, &repo) {
            Ok(r) => r,
            Err(_) if dir.join("imports.md").exists() && !dir.join("routes.md").exists() => {
                return tool_error(
                    id,
                    &format!("no backend route declarations (Django, Flask, FastAPI, Express, Hono, Fastify, Next.js, or NestJS) with frontend callers were found under {}", repo.display()),
                );
            }
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let imports = self.load_imports(&dir, &repo).ok().map(|l| l.reverse);
        reply_outcome(id, query::answer_callers_limited(&routes, imports.as_deref(), target, limit, fresh))
    }

    fn call_impact(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let raw_paths: Option<Vec<String>> = match args.get("paths") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) else {
                        return tool_error(id, "impact 'paths' items must be non-empty strings");
                    };
                    out.push(s.to_string());
                }
                (!out.is_empty()).then_some(out)
            }
            _ => return tool_error(id, "impact 'paths' must be an array of file path strings"),
        };
        let base = args.get("base").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
        if raw_paths.is_some() && base.is_some() {
            return tool_error(id, "impact takes either 'paths' or 'base', not both");
        }
        let depth = match parse_positive_usize(args.get("depth"), "impact 'depth'") {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let limit = match parse_positive_usize(args.get("limit"), "impact 'limit'") {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let tests_only = match args.get("tests_only") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            _ => return tool_error(id, "impact 'tests_only' must be a boolean"),
        };

        let file_hint = raw_paths.as_ref().and_then(|v| v.first()).map(String::as_str);
        let (repo, dir) = self.resolve_context(args, file_hint);
        let changed = match raw_paths {
            Some(paths) => {
                let mut norm = Vec::with_capacity(paths.len());
                for p in &paths {
                    match query::normalize_target(&repo, p) {
                        Ok(n) => norm.push(n),
                        Err(e) => return tool_error(id, &e),
                    }
                }
                norm
            }
            None => match crate::git::changed_files(&repo, base) {
                Ok(paths) => paths,
                Err(e) => return tool_error(id, &e),
            },
        };

        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let loaded = match self.load_imports(&dir, &repo) {
            Ok(loaded) => loaded,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let routes = self.load_routes(&dir, &repo).ok();
        let deleted = crate::deleted::links(&repo, &dir, base, &changed);
        let req = query::ImpactQuery {
            changed: &changed,
            depth,
            limit,
            tests_only,
            deleted: &deleted,
        };
        reply_outcome(id, query::answer_impact(&loaded.reverse, routes.as_deref(), &req, fresh))
    }

    fn call_cycles(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let path = match args.get("path") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
            _ => return tool_error(id, "cycles 'path' must be a non-empty string"),
        };
        let include_types = match args.get("include_types") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            _ => return tool_error(id, "cycles 'include_types' must be a boolean"),
        };
        let limit = match parse_positive_usize(args.get("limit"), "cycles 'limit'") {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let (repo, dir) = self.resolve_context(args, path);
        let target = match path {
            Some(p) => match query::normalize_target(&repo, p) {
                Ok(t) => Some(t),
                Err(e) => return tool_error(id, &e),
            },
            None => None,
        };
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let loaded = match self.load_imports(&dir, &repo) {
            Ok(loaded) => loaded,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let graph = if include_types {
            loaded.forward.as_ref().clone()
        } else if let Ok(sym) = self.load_symbols(&dir, &repo) {
            crate::check::strip_type_only_edges(&loaded.forward, &sym.type_only_edges)
        } else {
            loaded.forward.as_ref().clone()
        };
        reply_outcome(id, crate::check::answer_cycles(&graph, target.as_deref(), limit, fresh))
    }

    fn call_check(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let config_path = match args.get("config") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s.trim())),
            _ => return tool_error(id, "check 'config' must be a non-empty string"),
        };
        let include_types = match args.get("include_types") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            _ => return tool_error(id, "check 'include_types' must be a boolean"),
        };
        let limit = match parse_positive_usize(args.get("limit"), "check 'limit'") {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let (repo, dir) = self.resolve_context(args, None);
        let cfg = match crate::check::load_config(&repo, config_path.as_deref()) {
            Ok(c) => c,
            Err(e) => return tool_error(id, &e),
        };
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let loaded = match self.load_imports(&dir, &repo) {
            Ok(loaded) => loaded,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let cycle_graph = if include_types {
            loaded.forward.as_ref().clone()
        } else if let Ok(sym) = self.load_symbols(&dir, &repo) {
            crate::check::strip_type_only_edges(&loaded.forward, &sym.type_only_edges)
        } else {
            loaded.forward.as_ref().clone()
        };
        let report = crate::check::evaluate_with_cycle_graph(&loaded.forward, &cycle_graph, &cfg);
        let report = match crate::check::load_baseline(&crate::check::baseline_path(&repo, config_path.as_deref())) {
            Ok(Some(baseline)) => crate::check::apply_baseline(report, &baseline, &cycle_graph),
            Ok(None) => report,
            Err(e) => return tool_error(id, &e),
        };
        let json = crate::check::check_json_limited(&report, limit, &fresh);
        result_reply(id, serde_json::json!({"content": [{"type": "text", "text": json}]}))
    }

    fn call_broken_imports(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let path = match args.get("path") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
            _ => return tool_error(id, "broken_imports 'path' must be a non-empty string"),
        };
        let base = args.get("base").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
        let limit = match parse_positive_usize(args.get("limit"), "broken_imports 'limit'") {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let (repo, dir) = self.resolve_context(args, path);
        let target = match path.map(|p| query::normalize_target(&repo, p)).transpose() {
            Ok(t) => t,
            Err(e) => return tool_error(id, &e),
        };
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let symbols = match self.load_symbols(&dir, &repo) {
            Ok(s) => s,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let broken = match crate::deleted::broken_imports(&repo, &dir, base, &symbols.broken_imports) {
            Ok(broken) => broken,
            Err(e) => return tool_error(id, &e),
        };
        let analyzed = query::analyzed_paths(&dir);
        reply_outcome(
            id,
            crate::check::answer_broken_imports(&broken, &analyzed, target.as_deref(), limit, fresh),
        )
    }

    fn call_api_mismatches(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let limit = match parse_positive_usize(args.get("limit"), "api_mismatches 'limit'") {
            Ok(v) => v,
            Err(msg) => return tool_error(id, &msg),
        };
        let (repo, dir) = self.resolve_context(args, None);
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let symbols = match self.load_symbols(&dir, &repo) {
            Ok(s) => s,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        reply_outcome(id, crate::api_gaps::answer(&symbols.api_gaps, &query::load_routes(&dir), limit, fresh))
    }
}

fn parse_positive_usize(val: Option<&serde_json::Value>, label: &str) -> Result<Option<usize>, String> {
    match val {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => match n.as_u64().filter(|&d| d >= 1) {
            Some(d) => Ok(Some(d as usize)),
            None => Err(format!("{label} must be a positive integer (>= 1)")),
        },
        _ => Err(format!("{label} must be a positive integer (>= 1)")),
    }
}

fn reply_outcome(id: &serde_json::Value, out: LookupOutcome) -> serde_json::Value {
    tool_text(id, &query::outcome_json(&out), out.not_in_index)
}

fn missing_index_error(err: &str, fresh: &freshness::Freshness) -> String {
    match &fresh.refresh_error {
        Some(re) => format!("{err} (auto-index failed: {re})"),
        None => err.to_string(),
    }
}

fn discover() -> serde_json::Value {
    serde_json::json!({
        "resultType": "complete",
        "supportedVersions": SUPPORTED_VERSIONS,
        "capabilities": {"tools": {}},
        "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "codearch", "version": env!("CARGO_PKG_VERSION")}},
    })
}

fn tools_list() -> serde_json::Value {
    let repo_prop = serde_json::json!({"type": "string", "description": "Repo root (optional)."});
    let file_prop = serde_json::json!({"type": "string", "description": "Repo-relative or absolute file path."});
    let limit_prop = serde_json::json!({"type": "integer", "minimum": 1, "description": "Max items per result list."});
    serde_json::json!({
        "tools": [
            {
                "name": "importers",
                "description": "Direct (depth 1) and transitive (depth 2+) importers of a file or exported symbol (barrel-aware), or of a third-party package.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Repo-relative file path, or a package name such as lodash."},
                        "symbol": {"type": "string", "description": "Exported symbol name (follows re-exports and aliases)."},
                        "depth": {"type": "integer", "minimum": 1, "description": "Max hop depth."},
                        "limit": limit_prop,
                        "repo": repo_prop
                    },
                    "required": ["path"]
                }
            },
            {
                "name": "deps",
                "description": "First-party files imported by a file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": file_prop,
                        "limit": limit_prop,
                        "repo": repo_prop
                    },
                    "required": ["path"]
                }
            },
            {
                "name": "route_callers",
                "description": "Frontend callers of a backend route (Django/Flask/FastAPI/Express/Hono/Fastify/Next.js/NestJS) + direct importers. Pass view OR path.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "view": {"type": "string", "description": "Backend view/handler name."},
                        "path": {"type": "string", "description": "Route URL path (mutually exclusive with view)."},
                        "limit": limit_prop,
                        "repo": repo_prop
                    },
                    "oneOf": [
                        {"required": ["view"]},
                        {"required": ["path"]}
                    ]
                }
            },
            {
                "name": "impact",
                "description": "Blast radius (affected source, tests, cross-language routes) for explicit paths or git diff. Pass paths OR base.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "paths": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Changed file paths (defaults to git diff)."
                        },
                        "base": {"type": "string", "description": "Git ref to diff against (mutually exclusive with paths)."},
                        "depth": {"type": "integer", "minimum": 1, "description": "Max hop depth."},
                        "limit": limit_prop,
                        "tests_only": {"type": "boolean", "description": "Only return affected tests."},
                        "repo": repo_prop
                    }
                }
            },
            {
                "name": "cycles",
                "description": "Circular import chains across repo or involving path (excludes TS type-only imports by default).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Filter cycles involving this file."},
                        "include_types": {"type": "boolean", "description": "Include TypeScript type-only imports (default false)."},
                        "limit": limit_prop,
                        "repo": repo_prop
                    }
                }
            },
            {
                "name": "check",
                "description": "Verify .codearch.toml boundary deny rules and max_cycles. Reports only new problems if a baseline exists.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "config": {"type": "string", "description": "Config path (default <repo>/.codearch.toml)."},
                        "include_types": {"type": "boolean", "description": "Include TypeScript type-only imports in max_cycles (default false)."},
                        "limit": limit_prop,
                        "repo": repo_prop
                    }
                }
            },
            {
                "name": "broken_imports",
                "description": "First-party imports that point at files that do not exist. Run after moving, renaming, or deleting files.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Only imports written in this file."},
                        "base": {"type": "string", "description": "Git ref; also finds imports of Python modules deleted since then (default: the last commit)."},
                        "limit": limit_prop,
                        "repo": repo_prop
                    }
                }
            },
            {
                "name": "api_mismatches",
                "description": "Frontend HTTP calls with no matching backend route (wrong path or HTTP method), and routes with no caller found. Run after changing a route or an API call. A route with no caller found is not proof that it is unused.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "limit": limit_prop,
                        "repo": repo_prop
                    }
                }
            }
        ]
    })
}

pub fn resolve_index_dir(repo: &Path, explicit_dir: Option<&Path>, cache_base: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit_dir {
        return dir.to_path_buf();
    }
    let in_repo = repo.join(".codearch");
    if in_repo.join("imports.md").is_file() {
        return in_repo;
    }
    external_cache_dir_in(repo, cache_base)
}

pub fn external_cache_dir(repo: &Path) -> PathBuf {
    external_cache_dir_in(repo, None)
}

fn external_cache_dir_in(repo: &Path, cache_base: Option<&Path>) -> PathBuf {
    let canonical = inventory::canonical_root(repo).unwrap_or_else(|_| repo.to_path_buf());
    let hash = cache::sha_hex(canonical.to_string_lossy().as_bytes());
    let slug = canonical
        .file_name()
        .map(|n| {
            let clean: String = n
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .take(32)
                .collect();
            if clean.is_empty() { hash[..16].to_string() } else { format!("{clean}-{}", &hash[..12]) }
        })
        .unwrap_or_else(|| hash[..16].to_string());
    let base = cache_base.map(PathBuf::from).unwrap_or_else(writable_cache_base);
    base.join("codearch").join("repos").join(slug)
}

fn writable_cache_base() -> PathBuf {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("CODEARCH_CACHE_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(dir));
    } else {
        #[cfg(target_os = "windows")]
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(local));
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(home).join("Library").join("Caches"));
        }
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(xdg));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(home).join(".cache"));
        }
        candidates.push(std::env::temp_dir());
    }
    candidates
        .into_iter()
        .find(|c| {
            let p = c.join("codearch").join("repos");
            p.is_dir() || std::fs::create_dir_all(&p).is_ok()
        })
        .unwrap_or_else(std::env::temp_dir)
}

fn infer_repo_for_file(file_hint: &str, default_repo: &Path, pinned: bool) -> Option<PathBuf> {
    let raw = Path::new(file_hint);
    let canon_file = raw.is_absolute().then(|| raw.canonicalize().ok()).flatten()?;
    if pinned && default_repo.canonicalize().is_ok_and(|r| canon_file.starts_with(&r)) {
        return None;
    }
    find_repo_root(canon_file.parent()?)
}

pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    let is_manifest = |dir: &Path| {
        inventory::TRACKED_CONFIG_FILES.iter().any(|m| dir.join(m).exists())
            || dir.join(inventory::WORKSPACE_ROOT_CONFIG).exists()
            || dir.join("manage.py").exists()
    };
    let mut outermost = None;
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() || dir.join(".codearch").is_dir() {
            return Some(dir.to_path_buf());
        }
        if is_manifest(dir) {
            outermost = Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    outermost
}

fn extract_session_root(params: &serde_json::Value) -> Option<PathBuf> {
    params
        .get("rootUri")
        .and_then(|v| v.as_str())
        .and_then(file_uri_to_path)
        .or_else(|| params.get("rootPath").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(PathBuf::from))
        .or_else(|| {
            params
                .get("workspaceFolders")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|f| f.get("uri"))
                .and_then(|u| u.as_str())
                .and_then(file_uri_to_path)
        })
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode(rest.strip_prefix("localhost").unwrap_or(rest));
    let b = decoded.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        Some(PathBuf::from(&decoded[1..]))
    } else {
        (!decoded.is_empty()).then(|| PathBuf::from(decoded))
    }
}

fn percent_decode(s: &str) -> String {
    let (mut out, bytes, mut i) = (Vec::with_capacity(s.len()), s.as_bytes(), 0);
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn result_reply(id: &serde_json::Value, result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_reply(id: Option<&serde_json::Value>, code: i32, message: &str) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id.cloned().unwrap_or(serde_json::Value::Null), "error": {"code": code, "message": message}})
}

fn tool_text(id: &serde_json::Value, text: &str, is_error: bool) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": text}], "isError": is_error}})
}

fn tool_error(id: &serde_json::Value, message: &str) -> serde_json::Value {
    tool_text(id, message, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn fixture_server() -> (Server, PathBuf) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = std::env::temp_dir().join(format!("codearch-mcp-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let state = tmp.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("imports.md"), "# Imports — t (4 edges, 3 files, 100% res, 0 unres)\nsrc/a.ts ← src/b.ts, src/c.ts\nsrc/b.ts ← src/c.ts\nsrc/c.ts ← src/d.ts\n").unwrap();
        std::fs::write(state.join("routes.md"), "# Routes\nTagViewSet @ src/views.py [tags] ← ui/tag.service.ts\n").unwrap();
        (Server::new(tmp.join("repo"), Some(state)), tmp)
    }

    fn session(server: &Server, lines: &[&str]) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        server.serve(Cursor::new((lines.join("\n") + "\n").into_bytes()), &mut out);
        out.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| serde_json::from_slice(l).unwrap()).collect()
    }

    #[test]
    fn scripted_session_serves_all_three_tools() {
        let (server, tmp) = fixture_server();
        let replies = session(&server, &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts"}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"deps","arguments":{"path":"src/c.ts"}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"route_callers","arguments":{"view":"Unknown"}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"route_callers_nope"}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
            r#"not json"#,
        ]);
        assert_eq!(replies.len(), 8);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 8);
        assert_eq!(
            replies[1]["result"]["tools"][2]["inputSchema"]["oneOf"],
            serde_json::json!([{"required": ["view"]}, {"required": ["path"]}])
        );
        assert_eq!(replies[1]["result"]["tools"][3]["name"], "impact");
        assert_eq!(replies[1]["result"]["tools"][4]["name"], "cycles");
        assert_eq!(replies[1]["result"]["tools"][5]["name"], "check");
        let mut hit: serde_json::Value = serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hit.as_object_mut().unwrap().remove("freshness").unwrap()["state"], "unknown");
        assert_eq!(hit, serde_json::json!({"target": "src/a.ts", "importers": [{"path": "src/b.ts", "depth": 1}, {"path": "src/c.ts", "depth": 1}, {"path": "src/d.ts", "depth": 2}]}));
        let deps_hit: serde_json::Value = serde_json::from_str(replies[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(deps_hit["deps"], serde_json::json!(["src/a.ts", "src/b.ts"]));
        assert!(replies[4]["result"]["content"][0]["text"].as_str().unwrap().contains("no route in the index names this view"));
        assert_eq!(replies[5]["error"]["code"], -32601);
        assert_eq!(replies[6]["result"], serde_json::json!({}));
        assert_eq!(replies[7]["error"]["code"], -32700);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn route_callers_and_depth_validation() {
        let (server, tmp) = fixture_server();
        let replies = session(&server, &[
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"route_callers","arguments":{"path":"/tags/"}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"route_callers","arguments":{"view":"TagViewSet","path":"tags"}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"route_callers","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts","depth":0}}}"#,
        ]);
        let val: serde_json::Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(val["path"], "tags");
        assert_eq!(val["matches"][0]["view"], "TagViewSet");
        assert_eq!(replies[1]["result"]["isError"], true);
        assert_eq!(replies[2]["result"]["isError"], true);
        assert_eq!(replies[3]["result"]["isError"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_index_is_a_tool_error_not_a_protocol_error() {
        let tmp = std::env::temp_dir().join(format!("codearch-mcp-noindex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let server = Server::new(tmp.join("repo"), Some(tmp.join("empty")));
        let replies = session(&server, &[r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path":"a.ts"}}}"#]);
        assert_eq!(replies[0]["result"]["isError"], true);
        assert!(replies[0]["result"]["content"][0]["text"].as_str().unwrap().contains("no .codearch/imports.md"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn live_repo(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("codearch-mcp-live-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(repo.join("src/b.ts"), "import { a } from \"./a\";\nexport const b = a;\n").unwrap();
        (tmp.clone(), repo, tmp.join("state"))
    }

    fn importers_call(server: &Server) -> serde_json::Value {
        let r = session(server, &[r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts"}}}"#]);
        serde_json::from_str(r[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn refresh_rebuilds_a_stale_index_before_answering() {
        let (tmp, repo, dir) = live_repo("refresh");
        let server = Server::new(repo.clone(), Some(dir)).with_refresh(true);
        let first = importers_call(&server);
        assert_eq!(first["freshness"]["refreshed"], true);
        assert!(importers_call(&server)["freshness"].get("refreshed").is_none());
        std::fs::write(repo.join("src/c.ts"), "import { a } from \"./a\";\nexport const c = a;\n").unwrap();
        let after = importers_call(&server);
        assert_eq!(after["importers"], serde_json::json!([{"path": "src/b.ts", "depth": 1}, {"path": "src/c.ts", "depth": 1}]));
        assert_eq!(after["freshness"]["refreshed"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn without_refresh_a_stale_index_is_reported_and_left_alone() {
        let (tmp, repo, dir) = live_repo("report");
        crate::freshness::rebuild(&repo, &dir).unwrap();
        let before = std::fs::read_to_string(dir.join("imports.md")).unwrap();
        std::fs::write(repo.join("src/c.ts"), "import { a } from \"./a\";\nexport const c = a;\n").unwrap();
        let answer = importers_call(&Server::new(repo, Some(dir.clone())));
        assert_eq!(answer["freshness"]["state"], "stale");
        assert_eq!(std::fs::read_to_string(dir.join("imports.md")).unwrap(), before);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn global_auto_server_infers_repo_and_accepts_explicit_repo() {
        let (tmp, repo, _) = live_repo("global-auto");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let server = Server::auto(None, None).with_cache_base(tmp.join("cache"));
        let req1 = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path": repo.join("src/a.ts").to_string_lossy()}}}).to_string();
        let req2 = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"deps","arguments":{"path":"src/b.ts","repo": repo.to_string_lossy()}}}).to_string();
        let replies = session(&server, &[&req1, &req2]);
        let h1: serde_json::Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let h2: serde_json::Value = serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(h1["target"], "src/a.ts");
        assert_eq!(h2["deps"], serde_json::json!(["src/a.ts"]));
        assert!(!repo.join(".codearch").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn file_uri_decoding_and_version_negotiation() {
        assert_eq!(file_uri_to_path("file:///Users/me/my%20repo"), Some(PathBuf::from("/Users/me/my repo")));
        assert_eq!(file_uri_to_path("file:///C:/Users/me/Code-Arch"), Some(PathBuf::from("C:/Users/me/Code-Arch")));
        assert_eq!(file_uri_to_path("https://example.com"), None);
        let (server, tmp) = fixture_server();
        let replies = session(&server, &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1900-01-01","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"server/discover"}"#,
        ]);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
        assert!(replies[1]["result"]["supportedVersions"].as_array().unwrap().iter().any(|v| v == "2025-11-25"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn impact_tool_handles_paths_tests_only_and_validation() {
        let (server, tmp) = fixture_server();
        let state = server.dir.as_ref().unwrap();
        std::fs::write(
            state.join("imports.md"),
            "# Imports — t (3 edges, 3 files, 100% res, 0 unres)\n\
             src/a.ts ← src/b.ts\n\
             src/b.ts ← src/b.test.ts\n\
             ui/tag.service.ts ← ui/tag.spec.ts\n",
        )
        .unwrap();
        let replies = session(&server, &[
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"impact","arguments":{"paths":["src/a.ts"]}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"impact","arguments":{"paths":["src/views.py"],"tests_only":true}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"impact","arguments":{"paths":["src/a.ts"],"base":"main"}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"impact","arguments":{"paths":["src/a.ts"],"depth":0}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts","limit":1}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts","limit":0}}}"#,
        ]);
        let full: serde_json::Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(full["affected_source"], serde_json::json!([{"path": "src/b.ts", "depth": 1}]));
        assert_eq!(full["affected_tests"], serde_json::json!([{"path": "src/b.test.ts", "depth": 2}]));

        let xlang_tests: serde_json::Value = serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(xlang_tests.get("affected_source").is_none());
        assert_eq!(xlang_tests["affected_tests"], serde_json::json!([{"path": "ui/tag.spec.ts", "depth": 2}]));
        assert_eq!(replies[2]["result"]["isError"], true);
        assert_eq!(replies[3]["result"]["isError"], true);
        let limited: serde_json::Value = serde_json::from_str(replies[4]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(limited["importers"], serde_json::json!([{"path": "src/b.ts", "depth": 1}]));
        assert_eq!(limited["total"], 2);
        assert_eq!(limited["truncated"], true);
        assert_eq!(replies[5]["result"]["isError"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mcp_importers_symbol_traces_barrel_and_validates_empty_symbol() {
        let tmp = std::env::temp_dir().join(format!("codearch-mcp-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/core.ts"), "export const keep = 1;\nexport const drop = 2;\n").unwrap();
        std::fs::write(repo.join("src/index.ts"), "export { keep as kept, drop } from './core';\n").unwrap();
        std::fs::write(repo.join("src/use_keep.ts"), "import { kept } from './index';\nexport const x = kept;\n").unwrap();
        std::fs::write(repo.join("src/use_drop.ts"), "import { drop } from './index';\nexport const y = drop;\n").unwrap();

        let server = Server::new(repo, Some(tmp.join("state"))).with_refresh(true);
        let replies = session(&server, &[
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/core.ts","symbol":"keep"}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/core.ts","symbol":"   "}}}"#,
        ]);
        let ans: serde_json::Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(ans["symbol"], "keep");
        assert_eq!(
            ans["importers"],
            serde_json::json!([
                {"path": "src/index.ts", "depth": 1},
                {"path": "src/use_keep.ts", "depth": 2}
            ])
        );
        assert_eq!(replies[1]["result"]["isError"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mcp_cycles_and_check_tools_report_cycles_and_boundary_violations() {
        let tmp = std::env::temp_dir().join(format!("codearch-mcp-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        std::fs::create_dir_all(repo.join("src/ui")).unwrap();
        std::fs::create_dir_all(repo.join("src/db")).unwrap();
        std::fs::write(repo.join("src/ui/a.ts"), "import { b } from './b';\nimport { q } from '../db/pool';\nexport const a = b + q;\n").unwrap();
        std::fs::write(repo.join("src/ui/b.ts"), "import { a } from './a';\nexport const b = a;\n").unwrap();
        std::fs::write(repo.join("src/db/pool.ts"), "export const q = 1;\n").unwrap();
        std::fs::write(
            repo.join(".codearch.toml"),
            "max_cycles = 0\n\n[[deny]]\nfrom = \"src/ui/**\"\nto = \"src/db/**\"\nreason = \"no direct DB\"\n",
        )
        .unwrap();

        let server = Server::new(repo, Some(tmp.join("state"))).with_refresh(true);
        let replies = session(&server, &[
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"cycles","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"cycles","arguments":{"path":"src/db/pool.ts"}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"check","arguments":{}}}"#,
        ]);
        let cyc: serde_json::Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(cyc["count"], 1);
        assert_eq!(cyc["cycles"], serde_json::json!([["src/ui/a.ts", "src/ui/b.ts", "src/ui/a.ts"]]));
        // MCP misses must always be valid JSON with both "message" and "freshness".
        let clean: serde_json::Value = serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(clean["count"], 0);
        assert!(clean["message"].as_str().unwrap().contains("no import cycles involving 'src/db/pool.ts'"));
        assert!(clean.get("freshness").is_some());
        let chk: serde_json::Value = serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(chk["ok"], false);
        assert_eq!(chk["violations"].as_array().unwrap().len(), 1);
        assert_eq!(chk["cycle_limit_exceeded"], true);

        let more = session(&server, &[
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"deps","arguments":{"path":"src/ui/a.ts","limit":1}}}"#,
        ]);
        let deps_lim: serde_json::Value = serde_json::from_str(more[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(deps_lim["deps"].as_array().unwrap().len(), 1);
        assert_eq!(deps_lim["total"], 2);
        assert_eq!(deps_lim["truncated"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
