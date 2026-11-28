//! `codearch mcp`: code-graph lookups as MCP tools over stdio.
//!
//! Job    Serve `query.rs` over newline-delimited JSON-RPC 2.0 on
//!        stdin/stdout, reusing the CLI's parsing, walks and answer shapes
//!        unchanged. Nothing but protocol messages goes to stdout;
//!        diagnostics go to stderr.
//! In     One JSON-RPC message per stdin line; optional `--repo` / `--codearch-dir`.
//! Out    One JSON-RPC response per request line to stdout.
//! Fails  Never on a bad message (protocol error reply instead). When refresh
//!        is enabled (the CLI default), missing or stale indexes are built
//!        automatically into a per-repo cache dir so target repos stay clean.
//!
//! Spec notes (checked against modelcontextprotocol.io, 2026-09-16):
//! - Implements legacy lifecycle (`initialize`, `tools/list`, `tools/call`,
//!   `ping`) plus `server/discover` for dual-era clients.

use crate::{cache, freshness, inventory, query};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Legacy protocol versions this server handshakes, oldest first.
const SUPPORTED_VERSIONS: &[&str] = &[
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
];

/// Latest legacy version: offered when the client asks for anything else.
const LATEST_VERSION: &str = "2025-11-25";

const IMPORTERS_DESCRIPTION: &str = "Returns every file that imports a given file, directly (depth 1) or transitively (depth 2+), from a static code graph. Use before changing or refactoring a file to see its full impact. May miss runtime or string-based coupling.";
const DEPS_DESCRIPTION: &str = "Returns every first-party file imported by a given file, from a static code graph. Use to inspect a file's direct dependencies without reading imports manually.";
const ROUTE_CALLERS_DESCRIPTION: &str = "Returns frontend TypeScript/JavaScript files whose request URLs match a Python backend route (Django, Flask, or FastAPI), along with each caller's direct importers. Look up by backend `view` name or route `path`.";

type FileSig = (u64, u64);

struct CachedImports {
    sig: FileSig,
    manifest_sig: Option<FileSig>,
    reverse: Rc<BTreeMap<String, Vec<String>>>,
    forward: Rc<BTreeMap<String, Vec<String>>>,
    analyzed: Rc<BTreeSet<String>>,
}

struct CachedRoutes {
    sig: FileSig,
    routes: Rc<BTreeMap<String, Vec<query::RouteEntry>>>,
}

#[derive(Default)]
struct IndexCache {
    imports: HashMap<PathBuf, CachedImports>,
    routes: HashMap<PathBuf, CachedRoutes>,
}

fn file_sig(path: &Path) -> Option<FileSig> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((mtime, meta.len()))
}

pub struct Server {
    /// Explicit repository root from `--repo` (or `Server::new`). When `None`,
    /// the server resolves the repo per call from `repo`, an absolute `path`,
    /// the client's `initialize` workspace root, or the process cwd.
    pub repo: Option<PathBuf>,
    /// Explicit index directory from `--codearch-dir`. When `None`, reuses
    /// `<repo>/.codearch` if an index already exists there, otherwise stores
    /// the index in the OS user cache directory so target repos stay clean.
    pub dir: Option<PathBuf>,
    /// Optional override for the external cache root (used in tests).
    pub cache_base: Option<PathBuf>,
    pub refresh: bool,
    session_root: RefCell<Option<PathBuf>>,
    cache: RefCell<IndexCache>,
}

impl Server {
    pub fn new(repo: PathBuf, codearch_dir: Option<PathBuf>) -> Server {
        Server {
            repo: Some(repo),
            dir: codearch_dir,
            cache_base: None,
            refresh: false,
            session_root: RefCell::new(None),
            cache: RefCell::new(IndexCache::default()),
        }
    }

    pub fn auto(repo: Option<PathBuf>, codearch_dir: Option<PathBuf>) -> Server {
        Server {
            repo,
            dir: codearch_dir,
            cache_base: None,
            refresh: true,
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

    /// Serve one JSON-RPC message per stdin line until EOF. Bad lines get a
    /// protocol error reply; nothing here exits the process early.
    pub fn serve<R: BufRead, W: Write>(&self, reader: R, mut writer: W) {
        for line in reader.lines() {
            let Ok(line) = line else {
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            if let Some(reply) = self.handle_line(&line) {
                let _ = writer.write_all(reply.as_bytes());
                let _ = writer.write_all(b"\n");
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
        // A notification (no id) never gets a reply; `notifications/*`
        // never gets one even with an id — silence is the safe answer.
        if method.starts_with("notifications/") || !obj.contains_key("id") {
            return None;
        }
        let id = obj.get("id").cloned().unwrap_or(serde_json::Value::Null);
        Some(match method {
            "initialize" => result_reply(&id, self.initialize(msg)),
            "tools/list" => result_reply(&id, self.tools_list()),
            "tools/call" => self.tools_call(&id, msg),
            "server/discover" => result_reply(&id, self.discover()),
            "ping" => result_reply(&id, serde_json::json!({})),
            _ => error_reply(Some(&id), -32601, &format!("Method not found: {method}")),
        })
    }

    fn initialize(&self, msg: &serde_json::Value) -> serde_json::Value {
        let params = msg.get("params");
        if let Some(root) = params.and_then(extract_session_root) {
            *self.session_root.borrow_mut() = Some(root);
        }
        let requested = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Same version back when supported, else the latest we speak —
        // the lifecycle's version-negotiation rule verbatim.
        let version = if SUPPORTED_VERSIONS.contains(&requested) {
            requested
        } else {
            LATEST_VERSION
        };
        serde_json::json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "codearch", "version": env!("CARGO_PKG_VERSION")},
        })
    }

    fn discover(&self) -> serde_json::Value {
        serde_json::json!({
            "resultType": "complete",
            "supportedVersions": SUPPORTED_VERSIONS,
            "capabilities": {"tools": {}},
            "_meta": {"io.modelcontextprotocol/serverInfo":
                {"name": "codearch", "version": env!("CARGO_PKG_VERSION")}},
        })
    }

    fn tools_list(&self) -> serde_json::Value {
        serde_json::json!({
            "tools": [
                {
                    "name": "importers",
                    "description": IMPORTERS_DESCRIPTION,
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "File path to look up, repo-relative (e.g. src/a.ts) or absolute."
                            },
                            "depth": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "Deepest import hop to report (default: no limit)."
                            },
                            "repo": {
                                "type": "string",
                                "description": "Optional repository root path. Inferred automatically from an absolute `path` or workspace root when omitted."
                            }
                        },
                        "required": ["path"]
                    }
                },
                {
                    "name": "deps",
                    "description": DEPS_DESCRIPTION,
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "File path to look up, repo-relative (e.g. src/a.ts) or absolute."
                            },
                            "repo": {
                                "type": "string",
                                "description": "Optional repository root path. Inferred automatically from an absolute `path` or workspace root when omitted."
                            }
                        },
                        "required": ["path"]
                    }
                },
                {
                    "name": "route_callers",
                    "description": ROUTE_CALLERS_DESCRIPTION,
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "view": {
                                "type": "string",
                                "description": "Backend view or handler name (e.g. TagViewSet). Provide either `view` or `path`."
                            },
                            "path": {
                                "type": "string",
                                "description": "Route path to look up instead of a view name (e.g. `/api/tags/` or `tags`). Provide either `view` or `path`."
                            },
                            "repo": {
                                "type": "string",
                                "description": "Optional repository root path. Defaults to the current workspace root."
                            }
                        }
                    }
                }
            ]
        })
    }

    fn tools_call(&self, id: &serde_json::Value, msg: &serde_json::Value) -> serde_json::Value {
        let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
        let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or(serde_json::Value::Null);
        match name {
            "importers" => self.call_importers(id, &args),
            "deps" => self.call_deps(id, &args),
            "route_callers" => self.call_route_callers(id, &args),
            _ => error_reply(Some(id), -32602, &format!("Unknown tool: {name}")),
        }
    }

    fn resolve_context(&self, args: &serde_json::Value, file_hint: Option<&str>) -> (PathBuf, PathBuf) {
        let arg_repo = args
            .get("repo")
            .and_then(|r| r.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        let default_repo = self
            .repo
            .clone()
            .or_else(|| self.session_root.borrow().clone())
            .unwrap_or_else(|| PathBuf::from("."));

        let repo = if let Some(explicit) = arg_repo {
            explicit
        } else if let Some(inferred) = file_hint.and_then(|hint| infer_repo_for_file(hint, &default_repo, self.repo.is_some())) {
            inferred
        } else {
            default_repo
        };

        let dir = resolve_index_dir(&repo, self.dir.as_deref(), self.cache_base.as_deref());
        (repo, dir)
    }

    #[allow(clippy::type_complexity)]
    fn load_imports(
        &self,
        dir: &Path,
        repo: &Path,
    ) -> Result<
        (
            Rc<BTreeMap<String, Vec<String>>>,
            Rc<BTreeMap<String, Vec<String>>>,
            Rc<BTreeSet<String>>,
        ),
        String,
    > {
        let imports_path = dir.join("imports.md");
        let sig = file_sig(&imports_path).ok_or_else(|| {
            format!(
                "no .codearch/imports.md under {}; run codearch {} first",
                dir.display(),
                repo.display()
            )
        })?;
        let manifest_sig = file_sig(&dir.join("cache").join("manifest.json"));
        {
            let cache = self.cache.borrow();
            if let Some(hit) = cache.imports.get(dir)
                && hit.sig == sig
                && hit.manifest_sig == manifest_sig
            {
                return Ok((
                    Rc::clone(&hit.reverse),
                    Rc::clone(&hit.forward),
                    Rc::clone(&hit.analyzed),
                ));
            }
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
                reverse: Rc::clone(&reverse),
                forward: Rc::clone(&forward),
                analyzed: Rc::clone(&analyzed),
            },
        );
        Ok((reverse, forward, analyzed))
    }

    fn load_routes(
        &self,
        dir: &Path,
        repo: &Path,
    ) -> Result<Rc<BTreeMap<String, Vec<query::RouteEntry>>>, String> {
        let routes_path = dir.join("routes.md");
        let sig = file_sig(&routes_path).ok_or_else(|| {
            format!(
                "no .codearch/routes.md under {}; run codearch {} first",
                dir.display(),
                repo.display()
            )
        })?;
        {
            let cache = self.cache.borrow();
            if let Some(hit) = cache.routes.get(dir)
                && hit.sig == sig
            {
                return Ok(Rc::clone(&hit.routes));
            }
        }
        let text = query::index_text(dir, "routes.md", &repo.display().to_string())?;
        let routes = Rc::new(query::parse_routes(&text));
        self.cache.borrow_mut().routes.insert(
            dir.to_path_buf(),
            CachedRoutes {
                sig,
                routes: Rc::clone(&routes),
            },
        );
        Ok(routes)
    }

    fn call_importers(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let Some(path) = args.get("path").and_then(|p| p.as_str()) else {
            return tool_error(id, "importers needs a 'path' string argument");
        };
        let depth = match args.get("depth") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Number(n)) => {
                let Some(d) = n.as_u64() else {
                    return tool_error(id, "importers 'depth' must be a positive integer (>= 1)");
                };
                if d == 0 {
                    return tool_error(id, "importers 'depth' must be a positive integer (>= 1)");
                }
                Some(d as usize)
            }
            _ => return tool_error(id, "importers 'depth' must be a positive integer (>= 1)"),
        };
        let (repo, dir) = self.resolve_context(args, Some(path));
        let target = match query::normalize_target(&repo, path) {
            Ok(t) => t,
            Err(e) => return tool_error(id, &e),
        };
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let (index, _, analyzed) = match self.load_imports(&dir, &repo) {
            Ok(loaded) => loaded,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let hits = query::importers(&index, &target, depth);
        if hits.is_empty() {
            let reason = query::importers_miss_with(&index, &analyzed, &target, fresh.is_stale());
            return tool_text(id, &format!("{reason}\n{}", fresh.summary_line()), false);
        }
        tool_text(id, &query::importers_json_with(&target, &hits, &fresh.to_json()), false)
    }

    fn call_deps(&self, id: &serde_json::Value, args: &serde_json::Value) -> serde_json::Value {
        let Some(path) = args.get("path").and_then(|p| p.as_str()) else {
            return tool_error(id, "deps needs a 'path' string argument");
        };
        let (repo, dir) = self.resolve_context(args, Some(path));
        let target = match query::normalize_target(&repo, path) {
            Ok(t) => t,
            Err(e) => return tool_error(id, &e),
        };
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let (index, forward, analyzed) = match self.load_imports(&dir, &repo) {
            Ok(loaded) => loaded,
            Err(e) => return tool_error(id, &missing_index_error(&e, &fresh)),
        };
        let hits = forward.get(&target).cloned().unwrap_or_default();
        if hits.is_empty() {
            let reason = query::deps_miss_with(&index, &analyzed, &target);
            return tool_text(id, &format!("{reason}\n{}", fresh.summary_line()), false);
        }
        tool_text(id, &query::deps_json_with(&target, &hits, &fresh.to_json()), false)
    }

    fn call_route_callers(
        &self,
        id: &serde_json::Value,
        args: &serde_json::Value,
    ) -> serde_json::Value {
        let view = args.get("view").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
        let path = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
        if view.is_some() && path.is_some() {
            return tool_error(id, "route_callers takes either 'view' or 'path', not both");
        }
        if view.is_none() && path.is_none() {
            return tool_error(id, "route_callers needs a 'view' or 'path' string argument");
        }
        let (repo, dir) = self.resolve_context(args, None);
        let fresh = freshness::resolve(&repo, &dir, self.refresh);
        let index = match self.load_routes(&dir, &repo) {
            Ok(r) => r,
            Err(e) => {
                if dir.join("imports.md").exists() && !dir.join("routes.md").exists() {
                    return tool_error(
                        id,
                        &format!(
                            "no Python route declarations (Django, Flask, or FastAPI) with frontend callers were found under {}",
                            repo.display()
                        ),
                    );
                }
                return tool_error(id, &missing_index_error(&e, &fresh));
            }
        };
        let imports = self.load_imports(&dir, &repo).ok().map(|(rev, _, _)| rev);

        if let Some(raw_path) = path {
            let normalized = query::normalize_route_path(raw_path);
            let matches = query::callers_for_path(&index, raw_path);
            if matches.is_empty() {
                let reason = query::callers_path_miss(&index, raw_path, fresh.is_stale());
                return tool_text(id, &format!("{reason}\n{}", fresh.summary_line()), false);
            }
            return tool_text(
                id,
                &query::callers_path_json_with(
                    &normalized,
                    &matches,
                    imports.as_deref(),
                    &fresh.to_json(),
                ),
                false,
            );
        }

        let view = view.expect("checked above");
        let matches = index.get(view).cloned().unwrap_or_default();
        if matches.is_empty() {
            let reason = query::callers_miss(&index, view, fresh.is_stale());
            return tool_text(id, &format!("{reason}\n{}", fresh.summary_line()), false);
        }
        tool_text(
            id,
            &query::callers_json_with(view, &matches, imports.as_deref(), &fresh.to_json()),
            false,
        )
    }
}

fn missing_index_error(err: &str, fresh: &freshness::Freshness) -> String {
    if let Some(rebuild_err) = &fresh.refresh_error {
        format!("{err} (auto-index failed: {rebuild_err})")
    } else {
        err.to_string()
    }
}

/// Choose where the MCP server reads/writes the index for `repo`.
/// Explicit `--codearch-dir` always wins. Otherwise, an existing
/// `<repo>/.codearch/imports.md` is reused; if none exists, the index lives
/// in the user cache dir so querying a repo never dirties `git status`.
pub fn resolve_index_dir(
    repo: &Path,
    explicit_dir: Option<&Path>,
    cache_base: Option<&Path>,
) -> PathBuf {
    if let Some(dir) = explicit_dir {
        return dir.to_path_buf();
    }
    let in_repo = repo.join(".codearch");
    if in_repo.join("imports.md").is_file() {
        return in_repo;
    }
    external_cache_dir_in(repo, cache_base)
}

/// Machine-local cache directory for a repository, keyed by its canonical path.
pub fn external_cache_dir(repo: &Path) -> PathBuf {
    external_cache_dir_in(repo, None)
}

fn external_cache_dir_in(repo: &Path, cache_base: Option<&Path>) -> PathBuf {
    let canonical = inventory::canonical_root(repo).unwrap_or_else(|_| repo.to_path_buf());
    let key_input = canonical.to_string_lossy();
    let hash = cache::sha_hex(key_input.as_bytes());
    let slug = canonical
        .file_name()
        .map(|n| {
            let clean: String = n
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .take(32)
                .collect();
            if clean.is_empty() {
                hash[..16].to_string()
            } else {
                format!("{clean}-{}", &hash[..12])
            }
        })
        .unwrap_or_else(|| hash[..16].to_string());
    let base = cache_base
        .map(PathBuf::from)
        .unwrap_or_else(writable_cache_base);
    base.join("codearch").join("repos").join(slug)
}

fn writable_cache_base() -> PathBuf {
    for candidate in cache_base_candidates() {
        let probe = candidate.join("codearch").join("repos");
        if probe.is_dir() || std::fs::create_dir_all(&probe).is_ok() {
            return candidate;
        }
    }
    std::env::temp_dir()
}

fn cache_base_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("CODEARCH_CACHE_DIR").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(dir));
        return out;
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            out.push(PathBuf::from(local));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            out.push(PathBuf::from(home).join("Library").join("Caches"));
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(xdg));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(home).join(".cache"));
    }
    out.push(std::env::temp_dir());
    out
}

/// If the agent passed an absolute file path, infer the enclosing repository
/// root unless the file already lives inside a pinned `--repo`.
fn infer_repo_for_file(file_hint: &str, default_repo: &Path, pinned: bool) -> Option<PathBuf> {
    let raw = Path::new(file_hint);
    if !raw.is_absolute() {
        return None;
    }
    let canon_file = raw.canonicalize().ok()?;
    if pinned
        && let Ok(canon_repo) = default_repo.canonicalize()
        && canon_file.starts_with(&canon_repo)
    {
        return None;
    }
    find_repo_root(canon_file.parent()?)
}

/// Walk up from `start` to find the repository root: nearest `.git` or
/// `.codearch`, otherwise the outermost ancestor with a project manifest.
pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    const MANIFESTS: &[&str] = &[
        "pnpm-workspace.yaml",
        "package.json",
        "tsconfig.json",
        "jsconfig.json",
        "pyproject.toml",
        "manage.py",
    ];
    let mut outermost_manifest: Option<PathBuf> = None;
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() || dir.join(".codearch").is_dir() {
            return Some(dir.to_path_buf());
        }
        if MANIFESTS.iter().any(|m| dir.join(m).exists()) {
            outermost_manifest = Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    outermost_manifest
}

fn extract_session_root(params: &serde_json::Value) -> Option<PathBuf> {
    if let Some(uri) = params.get("rootUri").and_then(|v| v.as_str())
        && let Some(p) = file_uri_to_path(uri)
    {
        return Some(p);
    }
    if let Some(path) = params.get("rootPath").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(path));
    }
    params
        .get("workspaceFolders")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|f| f.get("uri"))
        .and_then(|u| u.as_str())
        .and_then(file_uri_to_path)
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let stripped = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(stripped);
    // Windows file URIs look like `file:///C:/Users/...` -> `/C:/Users/...`.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        return Some(PathBuf::from(&decoded[1..]));
    }
    if decoded.is_empty() {
        None
    } else {
        Some(PathBuf::from(decoded))
    }
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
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

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn result_reply(id: &serde_json::Value, result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_reply(id: Option<&serde_json::Value>, code: i32, message: &str) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0",
        "id": id.cloned().unwrap_or(serde_json::Value::Null),
        "error": {"code": code, "message": message}})
}

fn tool_text(id: &serde_json::Value, text: &str, is_error: bool) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id,
        "result": {"content": [{"type": "text", "text": text}], "isError": is_error}})
}

fn tool_error(id: &serde_json::Value, message: &str) -> serde_json::Value {
    tool_text(id, message, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn fixture_server() -> (Server, PathBuf) {
        // Unique per call: cargo runs tests in one process on threads, so
        // the pid alone collides between tests sharing this fixture.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = std::env::temp_dir().join(format!("codearch-mcp-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let state = tmp.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("imports.md"),
            "# Reverse Import Index — t\n\nsrc/a.ts ← src/b.ts, src/c.ts\nsrc/b.ts ← src/c.ts\nsrc/c.ts ← src/d.ts\n",
        )
        .unwrap();
        std::fs::write(
            state.join("routes.md"),
            "# Route callers\n\n## `TagViewSet` — `src/views.py`\n\nRoutes: `tags`\n\n- `ui/tag.service.ts`\n",
        )
        .unwrap();
        (Server::new(tmp.join("repo"), Some(state)), tmp)
    }

    fn session(server: &Server, lines: &[&str]) -> Vec<serde_json::Value> {
        let input = lines.join("\n") + "\n";
        let mut out: Vec<u8> = Vec::new();
        server.serve(Cursor::new(input.into_bytes()), &mut out);
        out.split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect()
    }

    #[test]
    fn scripted_session_serves_all_three_tools() {
        let (server, tmp) = fixture_server();
        let replies = session(
            &server,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts"}}}"#,
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"deps","arguments":{"path":"src/c.ts"}}}"#,
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"route_callers","arguments":{"view":"Unknown"}}}"#,
                r#"{"jsonrpc":"2.0","id":6,"method":"route_callers_nope"}"#,
                r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
                r#"not json"#,
            ],
        );
        assert_eq!(replies.len(), 8, "{replies:?}");
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(replies[0]["result"]["capabilities"], serde_json::json!({"tools": {}}));
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "codearch");

        let tools = replies[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[0]["name"], "importers");
        assert_eq!(tools[1]["name"], "deps");
        assert_eq!(tools[2]["name"], "route_callers");
        assert!(tools[0]["inputSchema"]["properties"].get("depth").is_some());
        assert!(tools[0]["inputSchema"]["properties"].get("repo").is_some());
        assert!(tools[2]["inputSchema"]["properties"].get("path").is_some());

        let text = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
        let mut hit: serde_json::Value = serde_json::from_str(text).unwrap();
        let freshness = hit.as_object_mut().unwrap().remove("freshness").unwrap();
        assert_eq!(freshness["state"], "unknown");
        assert_eq!(
            hit,
            serde_json::json!({"target": "src/a.ts", "importers": [
                {"path": "src/b.ts", "depth": 1}, {"path": "src/c.ts", "depth": 1},
                {"path": "src/d.ts", "depth": 2}]}),
        );
        assert_eq!(replies[2]["result"]["isError"], false);

        let deps_text = replies[3]["result"]["content"][0]["text"].as_str().unwrap();
        let deps_hit: serde_json::Value = serde_json::from_str(deps_text).unwrap();
        assert_eq!(deps_hit["file"], "src/c.ts");
        assert_eq!(deps_hit["deps"], serde_json::json!(["src/a.ts", "src/b.ts"]));
        assert_eq!(replies[3]["result"]["isError"], false);

        assert!(replies[4]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("no route in the index names this view"));
        assert_eq!(replies[4]["result"]["isError"], false);

        assert_eq!(replies[5]["error"]["code"], -32601);
        assert_eq!(replies[6]["result"], serde_json::json!({}));
        assert_eq!(replies[7]["error"]["code"], -32700);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn route_callers_supports_path_and_rejects_ambiguous_args() {
        let (server, tmp) = fixture_server();
        let replies = session(
            &server,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"route_callers","arguments":{"path":"/tags/"}}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"route_callers","arguments":{"view":"TagViewSet","path":"tags"}}}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"route_callers","arguments":{}}}"#,
            ],
        );
        assert_eq!(replies[0]["result"]["isError"], false);
        let text = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
        let val: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(val["path"], "tags");
        assert_eq!(val["matches"][0]["view"], "TagViewSet");
        assert_eq!(val["matches"][0]["callers"], serde_json::json!(["ui/tag.service.ts"]));

        assert_eq!(replies[1]["result"]["isError"], true);
        assert_eq!(replies[2]["result"]["isError"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn importers_rejects_zero_depth() {
        let (server, tmp) = fixture_server();
        let replies = session(
            &server,
            &[r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts","depth":0}}}"#],
        );
        assert_eq!(replies[0]["result"]["isError"], true);
        assert!(replies[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(">= 1"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_index_is_a_tool_error_not_a_protocol_error() {
        let tmp =
            std::env::temp_dir().join(format!("codearch-mcp-noindex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let server = Server::new(tmp.join("repo"), Some(tmp.join("empty")));
        let replies = session(
            &server,
            &[r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path":"a.ts"}}}"#],
        );
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["result"]["isError"], true);
        assert!(replies[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("no .codearch/imports.md"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn live_repo(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("codearch-mcp-live-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(repo.join("src/b.ts"), "import { a } from \"./a\";\nexport const b = a;\n").unwrap();
        let dir = tmp.join("state");
        (tmp, repo, dir)
    }

    fn importers_call(server: &Server) -> serde_json::Value {
        let replies = session(
            server,
            &[r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/a.ts"}}}"#],
        );
        let text = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn refresh_rebuilds_a_stale_index_before_answering() {
        let (tmp, repo, dir) = live_repo("refresh");
        let server = Server::new(repo.clone(), Some(dir.clone())).with_refresh(true);
        let first = importers_call(&server);
        assert_eq!(first["importers"], serde_json::json!([{"path": "src/b.ts", "depth": 1}]));
        assert_eq!(first["freshness"]["state"], "fresh");
        assert_eq!(first["freshness"]["refreshed"], true);
        let again = importers_call(&server);
        assert!(again["freshness"].get("refreshed").is_none());
        std::fs::write(repo.join("src/c.ts"), "import { a } from \"./a\";\nexport const c = a;\n").unwrap();
        let after = importers_call(&server);
        assert_eq!(
            after["importers"],
            serde_json::json!([{"path": "src/b.ts", "depth": 1}, {"path": "src/c.ts", "depth": 1}])
        );
        assert_eq!(after["freshness"]["refreshed"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn without_refresh_a_stale_index_is_reported_and_left_alone() {
        let (tmp, repo, dir) = live_repo("report");
        crate::freshness::rebuild(&repo, &dir).unwrap();
        let before = std::fs::read_to_string(dir.join("imports.md")).unwrap();
        std::fs::write(repo.join("src/c.ts"), "import { a } from \"./a\";\nexport const c = a;\n").unwrap();
        let server = Server::new(repo, Some(dir.clone()));
        let answer = importers_call(&server);
        assert_eq!(answer["importers"], serde_json::json!([{"path": "src/b.ts", "depth": 1}]));
        assert_eq!(answer["freshness"]["state"], "stale");
        assert_eq!(answer["freshness"]["changed"], serde_json::json!(["src/c.ts"]));
        assert_eq!(std::fs::read_to_string(dir.join("imports.md")).unwrap(), before);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn global_auto_server_infers_repo_from_absolute_path_without_dirtying_repo() {
        let (tmp, repo, _) = live_repo("global-auto");
        // Mark as a repo with a `.git` directory so `find_repo_root` stops here.
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let server = Server::auto(None, None).with_cache_base(tmp.join("cache"));
        let abs = repo.join("src/a.ts");
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "importers",
                "arguments": { "path": abs.to_string_lossy() }
            }
        })
        .to_string();
        let replies = session(&server, &[&req]);
        assert_eq!(replies[0]["result"]["isError"], false, "{replies:?}");
        let text = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
        let hit: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(hit["target"], "src/a.ts");
        assert_eq!(hit["importers"], serde_json::json!([{"path": "src/b.ts", "depth": 1}]));
        assert_eq!(hit["freshness"]["state"], "fresh");
        assert!(!repo.join(".codearch").exists(), "must not dirty the target repo");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn global_auto_server_accepts_explicit_repo_argument() {
        let (tmp, repo, _) = live_repo("global-repo-arg");
        let server = Server::auto(None, None).with_cache_base(tmp.join("cache"));
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "deps",
                "arguments": { "path": "src/b.ts", "repo": repo.to_string_lossy() }
            }
        })
        .to_string();
        let replies = session(&server, &[&req]);
        assert_eq!(replies[0]["result"]["isError"], false, "{replies:?}");
        let text = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
        let hit: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(hit["file"], "src/b.ts");
        assert_eq!(hit["deps"], serde_json::json!(["src/a.ts"]));
        assert!(!repo.join(".codearch").exists(), "must not dirty the target repo");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn file_uri_decoding_handles_unix_and_windows_uris() {
        assert_eq!(
            file_uri_to_path("file:///Users/me/my%20repo"),
            Some(PathBuf::from("/Users/me/my repo"))
        );
        assert_eq!(
            file_uri_to_path("file:///C:/Users/me/Code-Arch"),
            Some(PathBuf::from("C:/Users/me/Code-Arch"))
        );
        assert_eq!(file_uri_to_path("https://example.com"), None);
    }

    #[test]
    fn initialize_negotiates_a_supported_version() {
        let (server, tmp) = fixture_server();
        let replies = session(
            &server,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1900-01-01","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"server/discover"}"#,
            ],
        );
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
        assert!(replies[1]["result"]["supportedVersions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "2025-11-25"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
