//! Stage 1 — Profile: manifest, workspace, tsconfig, and framework detection.

use crate::inventory::Inventory;
use crate::types::{FileRecord, RouteHint};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

const FRAMEWORKS: &[(&str, &str)] = &[
    ("next", "Next.js"), ("nuxt", "Nuxt"), ("@angular/core", "Angular"), ("@nestjs/core", "NestJS"),
    ("react", "React"), ("vue", "Vue"), ("svelte", "Svelte"), ("solid-js", "Solid"),
    ("express", "Express"), ("fastify", "Fastify"), ("koa", "Koa"), ("hono", "Hono"),
    ("@trpc/server", "tRPC"), ("graphql", "GraphQL"), ("@prisma/client", "Prisma"),
    ("drizzle-orm", "Drizzle"), ("typeorm", "TypeORM"), ("mongoose", "Mongoose"),
    ("kysely", "Kysely"), ("next-auth", "Auth.js"), ("@auth/core", "Auth.js"),
    ("passport", "Passport"), ("stripe", "Stripe"), ("@supabase/supabase-js", "Supabase"),
    ("firebase", "Firebase"), ("redis", "Redis"), ("ioredis", "Redis"), ("bullmq", "BullMQ"),
    ("socket.io", "Socket.IO"), ("electron", "Electron"), ("react-native", "React Native"),
    ("tailwindcss", "Tailwind CSS"), ("vite", "Vite"), ("webpack", "webpack"),
    ("vitest", "Vitest"), ("jest", "Jest"), ("@playwright/test", "Playwright"), ("zod", "Zod"),
    ("django", "Django"), ("fastapi", "FastAPI"), ("flask", "Flask"),
    ("sqlalchemy", "SQLAlchemy"), ("djangorestframework", "DRF"),
    ("github.com/gin-gonic/gin", "Gin"), ("github.com/labstack/echo", "Echo"),
    ("github.com/go-chi/chi", "Chi"), ("github.com/gofiber/fiber", "Fiber"),
    ("axum", "Axum"), ("actix-web", "Actix-web"), ("rocket", "Rocket"),
    ("tokio", "Tokio"), ("sqlx", "SQLx"), ("diesel", "Diesel"),
];
const EXPORT_CONDITIONS: &[&str] = &["source", "import", "module", "default", "require", "node"];

#[derive(Debug, Clone)]
pub struct PathScope {
    pub dir: String,
    pub paths: Vec<(String, Vec<String>)>,
    pub base_url: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct PathMappings {
    pub base_url: Option<String>,
    pub paths: Vec<(String, Vec<String>)>,
    pub extra_base_urls: Vec<String>,
    pub scopes: Vec<PathScope>,
    pub workspace_packages: Vec<WorkspacePackage>,
    pub local_packages: BTreeSet<String>,
    pub root_imports: Vec<(String, Vec<String>)>,
    /// `(module_path, repo_relative_dir)` from `go.mod` files (longest module path first).
    pub go_modules: Vec<(String, String)>,
    /// `(normalized_crate_name, repo_relative_src_dir)` from `Cargo.toml` files.
    pub rust_crates: Vec<(String, String)>,
}

#[derive(Debug, Default, Clone)]
pub struct WorkspacePackage {
    pub name: String,
    pub dir: String,
    pub entries: Vec<String>,
    pub subpaths: Vec<(String, Vec<String>)>,
    pub imports: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Default, Clone)]
pub struct Profile {
    pub project_name: Option<String>,
    pub description: Option<String>,
    pub frameworks: Vec<String>,
    pub deps: BTreeSet<String>,
    pub mappings: PathMappings,
    pub has_package_json: bool,
    pub has_tsconfig: bool,
    pub manifest_entries: Vec<String>,
    pub package_dirs: Vec<String>,
    pub package_frameworks: Vec<(String, Vec<String>)>,
}

impl Profile {
    fn scope_of<'a>(&'a self, rel: &'a str) -> (&'a str, &'a [String]) {
        let mut best: Option<(&str, &[String])> = None;
        for dir in &self.package_dirs {
            if let Some(rest) = rel.strip_prefix(&format!("{dir}/"))
                && best.is_none_or(|(r, _)| rest.len() < r.len())
            {
                let fw = self.package_frameworks.iter().find(|(d, _)| d == dir).map_or(&[][..], |(_, f)| f.as_slice());
                best = Some((rest, fw));
            }
        }
        best.unwrap_or((rel, &self.frameworks))
    }
}

pub fn detect(inv: &Inventory) -> Profile {
    let mut p = Profile::default();
    if let Some(raw) = read_json(&inv.root.join("package.json")) {
        read_package_json(&raw, "", &mut p);
        p.mappings.root_imports = manifest_map(&raw, "imports", "");
    }
    read_pyproject(&inv.root, &mut p);
    read_requirements(&inv.root, &mut p);
    let local_dirs: HashMap<String, String> = inv
        .manifests
        .iter()
        .filter_map(|m| {
            let name = read_json(&inv.root.join(m))?.get("name")?.as_str()?.to_string();
            Some((name, m.rsplit_once('/').map_or(String::new(), |(d, _)| d.to_string())))
        })
        .collect();
    p.mappings.local_packages = local_dirs.keys().cloned().collect();
    read_tsconfig(&inv.root, "", &local_dirs, &mut p);

    p.package_dirs = discover_packages(&inv.root);
    for pkg in p.package_dirs.clone() {
        let dir = inv.root.join(&pkg);
        let before = p.deps.clone();
        if let Some(raw) = read_json(&dir.join("package.json")) {
            read_package_json(&raw, &pkg, &mut p);
            if let Some(ws) = workspace_package(&raw, &pkg) {
                p.mappings.workspace_packages.push(ws);
            }
        }
        read_pyproject(&dir, &mut p);
        read_requirements(&dir, &mut p);
        read_tsconfig(&inv.root, &pkg, &local_dirs, &mut p);
        let pkg_deps: BTreeSet<String> = p.deps.difference(&before).cloned().collect();
        p.package_frameworks.push((pkg.clone(), detect_frameworks(inv, &pkg_deps, Some(&format!("{pkg}/")))));
    }
    for app in nested_ts_apps(&inv.root, &inv.manifests, &p.package_dirs) {
        read_tsconfig(&inv.root, &app, &local_dirs, &mut p);
    }
    read_go_modules(inv, &mut p);
    read_rust_crates(inv, &mut p);
    p.frameworks = detect_frameworks(inv, &p.deps, None);
    p
}

fn detect_frameworks(inv: &Inventory, deps: &BTreeSet<String>, scope: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    for &(dep, display) in FRAMEWORKS {
        if deps.contains(dep) && !out.iter().any(|f| f == display) {
            out.push(display.to_string());
        }
    }
    if !out.iter().any(|f| f == "Django")
        && (deps.contains("django") || has_django_manage(inv.files.iter().chain(inv.skipped.iter()), scope))
    {
        out.push("Django".to_string());
    }
    out
}

fn read_package_json(raw: &serde_json::Value, prefix: &str, p: &mut Profile) {
    p.has_package_json = true;
    if p.project_name.is_none() {
        p.project_name = raw.get("name").and_then(|v| v.as_str()).map(str::to_string);
    }
    if p.description.is_none() {
        p.description = raw.get("description").and_then(|v| v.as_str()).map(str::to_string);
    }
    for key in ["dependencies", "devDependencies", "peerDependencies"] {
        if let Some(obj) = raw.get(key).and_then(|v| v.as_object()) {
            p.deps.extend(obj.keys().cloned());
        }
    }
    if let Some(main) = raw.get("main").and_then(|v| v.as_str()) {
        p.manifest_entries.push(rebase(prefix, main));
    }
    match raw.get("bin") {
        Some(serde_json::Value::String(s)) => p.manifest_entries.push(rebase(prefix, s)),
        Some(serde_json::Value::Object(o)) => {
            p.manifest_entries.extend(o.values().filter_map(|v| v.as_str()).map(|s| rebase(prefix, s)));
        }
        _ => {}
    }
}

fn manifest_target(value: &serde_json::Value, max_depth: usize) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(arr) if max_depth > 0 => arr.iter().find_map(|v| manifest_target(v, max_depth - 1)),
        serde_json::Value::Object(o) if max_depth > 0 => {
            EXPORT_CONDITIONS.iter().find_map(|k| o.get(*k).and_then(|v| manifest_target(v, max_depth - 1)))
        }
        _ => None,
    }
}

fn manifest_map(raw: &serde_json::Value, field: &str, dir: &str) -> Vec<(String, Vec<String>)> {
    let Some(obj) = raw.get(field).and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let depth = if field == "exports" { 8 } else { 1 };
    obj.iter()
        .filter(|(k, _)| (field != "exports" || *k != ".") && (field != "imports" || k.starts_with('#')))
        .map(|(k, v)| (k.clone(), manifest_target(v, depth).map(|t| vec![rebase(dir, &t)]).unwrap_or_default()))
        .collect()
}

fn workspace_package(raw: &serde_json::Value, dir: &str) -> Option<WorkspacePackage> {
    let name = raw.get("name")?.as_str()?.to_string();
    let mut entries = Vec::new();
    let dot = match raw.get("exports") {
        Some(serde_json::Value::Object(o)) => o.get("."),
        other => other,
    };
    let export = dot.and_then(|v| manifest_target(v, 8));
    let fields = ["module", "main"].map(|k| raw.get(k).and_then(|v| v.as_str()).map(str::to_string));
    for e in std::iter::once(export).chain(fields).flatten() {
        let e = rebase(dir, &e);
        if !entries.contains(&e) {
            entries.push(e);
        }
    }
    Some(WorkspacePackage {
        name,
        dir: dir.to_string(),
        entries,
        subpaths: manifest_map(raw, "exports", dir),
        imports: manifest_map(raw, "imports", dir),
    })
}

fn read_tsconfig(root: &Path, prefix: &str, local: &HashMap<String, String>, p: &mut Profile) {
    let dir = root.join(prefix);
    for candidate in crate::inventory::TS_CONFIG_FILES {
        let path = dir.join(candidate);
        if !path.exists() {
            continue;
        }
        let Some(ts) = load_tsconfig(root, &path, local, 0) else {
            continue;
        };
        p.has_tsconfig = true;
        if ts.base_url.is_none() && ts.paths.is_none() {
            continue;
        }
        let base_url = ts.base_url.map(|(b, decl)| if decl.is_empty() { normalize_rel(&b) } else { rebase(&decl, &b) });
        if let Some(rebased) = base_url.clone() {
            if prefix.is_empty() {
                p.mappings.base_url = Some(rebased);
            } else if Some(&rebased) != p.mappings.base_url.as_ref() && !p.mappings.extra_base_urls.contains(&rebased) {
                p.mappings.extra_base_urls.push(rebased);
            }
        }
        let mut scope_paths = Vec::new();
        if let Some((paths, decl)) = &ts.paths {
            let anchor = base_url.as_deref().unwrap_or(decl);
            for (alias, targets) in paths {
                let list: Vec<String> = targets
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t.as_str())
                    .map(|t| rebase(anchor, t))
                    .collect();
                if list.is_empty() {
                    continue;
                }
                scope_paths.push((alias.clone(), list.clone()));
                if !p.mappings.paths.iter().any(|(a, _)| a == alias) {
                    p.mappings.paths.push((alias.clone(), list));
                }
            }
        }
        p.mappings.scopes.push(PathScope { dir: prefix.to_string(), paths: scope_paths, base_url });
        break;
    }
}

struct TsConfig {
    base_url: Option<(String, String)>,
    paths: Option<(serde_json::Map<String, serde_json::Value>, String)>,
}

fn read_jsonc(file: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(file).ok()?;
    serde_json::from_str(&strip_jsonc(&text)).ok()
}

fn tsconfig_extends_list(v: &serde_json::Value) -> Vec<String> {
    match v.get("extends") {
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        _ => Vec::new(),
    }
}

fn tsconfig_refs_list(v: &serde_json::Value) -> Vec<String> {
    v.get("references")
        .and_then(|r| r.as_array())
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("path").and_then(|p| p.as_str()).map(str::to_string))
        .collect()
}

fn load_tsconfig(root: &Path, file: &Path, local: &HashMap<String, String>, depth: usize) -> Option<TsConfig> {
    if depth > 16 {
        return None;
    }
    let v = read_jsonc(file)?;
    let dir = file.parent()?;
    let rel_dir = normalize_rel(&rel_of(root, dir));
    let mut out = TsConfig { base_url: None, paths: None };
    for spec in tsconfig_extends_list(&v) {
        if let Some(parent) = extends_target(root, dir, &spec, local).and_then(|f| load_tsconfig(root, &f, local, depth + 1)) {
            out.base_url = parent.base_url.or(out.base_url);
            out.paths = parent.paths.or(out.paths);
        }
    }
    if let Some(co) = v.get("compilerOptions") {
        if let Some(b) = co.get("baseUrl").and_then(|b| b.as_str()) {
            out.base_url = Some((b.to_string(), rel_dir.clone()));
        }
        if let Some(paths) = co.get("paths").and_then(|x| x.as_object()) {
            out.paths = Some((paths.clone(), rel_dir));
        }
    }
    for ref_spec in tsconfig_refs_list(&v) {
        let Some(target) = extends_target(root, dir, &ref_spec, local).filter(|t| t.parent() == Some(dir) && t != file) else {
            continue;
        };
        let Some(child) = load_tsconfig(root, &target, local, depth + 1) else {
            continue;
        };
        if out.base_url.is_none() {
            out.base_url = child.base_url;
        }
        if let Some((child_paths, child_decl)) = child.paths {
            match &mut out.paths {
                Some((existing, _)) => {
                    for (k, val) in child_paths {
                        existing.entry(k).or_insert(val);
                    }
                }
                None => out.paths = Some((child_paths, child_decl)),
            }
        }
    }
    Some(out)
}

pub fn in_repo_extends(root: &Path, file: &Path, local: &HashMap<String, String>) -> Vec<PathBuf> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    collect_extends(root, file, local, 0, &mut seen, &mut out);
    out
}

fn collect_extends(
    root: &Path,
    file: &Path,
    local: &HashMap<String, String>,
    depth: usize,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if depth > 16 || !seen.insert(file.to_path_buf()) {
        return;
    }
    let Some(v) = read_jsonc(file) else { return };
    let dir = file.parent().unwrap_or(root);
    for spec in tsconfig_extends_list(&v).into_iter().chain(tsconfig_refs_list(&v)) {
        let Some(target) = extends_target(root, dir, &spec, local) else { continue };
        let Ok(rel) = target.strip_prefix(root) else { continue };
        if rel.components().any(|c| c.as_os_str() == "node_modules") {
            continue;
        }
        if !seen.contains(&target) {
            out.push(target.clone());
        }
        collect_extends(root, &target, local, depth + 1, seen, out);
    }
}

fn extends_target(root: &Path, dir: &Path, spec: &str, local: &HashMap<String, String>) -> Option<PathBuf> {
    let config_at = |p: PathBuf| -> Option<PathBuf> {
        if p.is_file() {
            return Some(p);
        }
        let json = PathBuf::from(format!("{}.json", p.display()));
        if json.is_file() {
            return Some(json);
        }
        let nested = p.join("tsconfig.json");
        nested.is_file().then_some(nested)
    };
    if spec.starts_with('.') || Path::new(spec).is_absolute() {
        return config_at(dir.join(spec));
    }
    let segs = if spec.starts_with('@') { 2 } else { 1 };
    let name: String = spec.split('/').take(segs).collect::<Vec<_>>().join("/");
    let sub: String = spec.split('/').skip(segs).collect::<Vec<_>>().join("/");
    let pkg = dir
        .ancestors()
        .take_while(|a| a.starts_with(root))
        .map(|a| a.join("node_modules").join(&name))
        .find(|p| p.is_dir())
        .or_else(|| local.get(&name).map(|d| root.join(d)))?;
    if !sub.is_empty() {
        return config_at(pkg.join(sub));
    }
    read_json(&pkg.join("package.json"))
        .and_then(|raw| raw.get("tsconfig")?.as_str().map(|t| pkg.join(t)))
        .filter(|t| t.is_file())
        .or_else(|| config_at(pkg.join("tsconfig.json")))
}

/// Join a base dir and relative target, collapsing `.` and `..` lexically.
pub fn rebase(pkg: &str, target: &str) -> String {
    let mut parts = Vec::new();
    for seg in pkg.split('/').chain(target.split('/')) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    normalize_rel(&parts.join("/"))
}

pub fn workspace_patterns(root: &Path) -> Vec<String> {
    let mut patterns = Vec::new();
    if let Some(r) = read_json(&root.join("package.json")) {
        let list = match r.get("workspaces") {
            Some(serde_json::Value::Array(a)) => Some(a),
            Some(serde_json::Value::Object(o)) => o.get("packages").and_then(|v| v.as_array()),
            _ => None,
        };
        patterns.extend(list.into_iter().flatten().filter_map(|v| v.as_str()).map(str::to_string));
    }
    patterns.extend(read_pnpm_workspaces(root));
    patterns
}

pub fn glob_covers(pattern: &str, rel: &str) -> bool {
    let pattern = normalize_rel(pattern);
    let mut pat = pattern.split('/');
    for seg in rel.split('/') {
        match pat.next() {
            Some("**") => return true,
            Some(p) if seg_match(p, seg) => {}
            _ => return false,
        }
    }
    true
}

fn seg_match(pat: &str, name: &str) -> bool {
    match pat.split_once('*') {
        None => pat == name,
        Some((pre, rest)) => name.strip_prefix(pre).is_some_and(|n| {
            (0..=n.len()).any(|i| n.is_char_boundary(i) && seg_match(rest, &n[i..]))
        }),
    }
}

fn discover_packages(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = workspace_patterns(root)
        .iter()
        .filter(|p| !p.starts_with('!'))
        .flat_map(|p| expand_glob(root, &normalize_rel(p)))
        .filter(|d| has_manifest(&root.join(d)))
        .collect();
    out.sort();
    out.dedup();
    out
}

fn expand_glob(root: &Path, pattern: &str) -> Vec<String> {
    let mut dirs = vec![String::new()];
    for seg in pattern.split('/').filter(|s| !s.is_empty() && *s != ".") {
        let mut next = Vec::new();
        for d in &dirs {
            if seg == "**" {
                next.push(d.clone());
                sub_dirs(root, d, &mut next);
            } else if seg.contains('*') {
                next.extend(child_dirs(root, d).into_iter().filter(|c| seg_match(seg, c.rsplit('/').next().unwrap_or(c))));
            } else {
                let c = join_rel(d, seg);
                if root.join(&c).is_dir() {
                    next.push(c);
                }
            }
        }
        dirs = next;
    }
    dirs
}

fn child_dirs(root: &Path, dir: &str) -> Vec<String> {
    std::fs::read_dir(root.join(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| !n.starts_with('.') && n != "node_modules")
        .map(|n| join_rel(dir, &n))
        .collect()
}

fn sub_dirs(root: &Path, dir: &str, out: &mut Vec<String>) {
    for c in child_dirs(root, dir) {
        out.push(c.clone());
        sub_dirs(root, &c, out);
    }
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

fn nested_ts_apps(root: &Path, manifests: &[String], packages: &[String]) -> Vec<String> {
    let has_ts_cfg = |rel: &str| crate::inventory::TS_CONFIG_FILES.iter().any(|f| root.join(rel).join(f).is_file());
    let mut out: Vec<String> = child_dirs(root, "")
        .into_iter()
        .filter(|n| !packages.contains(n) && has_ts_cfg(n))
        .collect();
    for m in manifests {
        if let Some((dir, _)) = m.rsplit_once('/')
            && !dir.is_empty()
            && !packages.iter().any(|p| p == dir)
            && has_ts_cfg(dir)
        {
            out.push(dir.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

fn read_pnpm_workspaces(root: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(root.join(crate::inventory::WORKSPACE_ROOT_CONFIG)) else { return Vec::new() };
    let (mut out, mut in_section) = (Vec::new(), false);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with([' ', '\t', '-']) {
            in_section = trimmed == "packages:";
        } else if in_section
            && let Some(pat) = trimmed.strip_prefix("- ")
        {
            out.push(pat.trim_matches(|c| c == '"' || c == '\'').to_string());
        }
    }
    out
}

fn has_manifest(dir: &Path) -> bool {
    crate::inventory::TRACKED_CONFIG_FILES.iter().any(|f| dir.join(f).is_file())
        || std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("requirements") && n.ends_with(".txt")))
        })
}

fn rel_of(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

fn read_pyproject(root: &Path, p: &mut Profile) {
    let Ok(text) = std::fs::read_to_string(root.join("pyproject.toml")) else { return };
    let (mut section, mut in_deps, mut buf) = (String::new(), false, String::new());
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            flush_py_deps(&buf, &mut p.deps);
            buf.clear();
            in_deps = false;
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if in_deps {
            buf.push_str(line);
            buf.push('\n');
            if line.contains(']') {
                flush_py_deps(&buf, &mut p.deps);
                buf.clear();
                in_deps = false;
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        match (section.as_str(), key.trim()) {
            ("project" | "tool.poetry", "name") if p.project_name.is_none() => p.project_name = quoted(value),
            ("project", "description") if p.description.is_none() => p.description = quoted(value),
            ("project", "dependencies") => {
                buf.push_str(value.trim());
                buf.push('\n');
                if value.contains(']') {
                    flush_py_deps(&buf, &mut p.deps);
                    buf.clear();
                } else {
                    in_deps = true;
                }
            }
            ("tool.poetry.dependencies", dep) if dep != "python" && dep != "source" => {
                p.deps.insert(normalize_py_dep(dep));
            }
            _ => {}
        }
    }
    flush_py_deps(&buf, &mut p.deps);
}

fn flush_py_deps(buf: &str, deps: &mut BTreeSet<String>) {
    let (mut cur, mut quote) = (String::new(), None);
    for c in buf.chars() {
        match quote {
            Some(qc) if c == qc => {
                deps.insert(normalize_py_dep(&cur));
                cur.clear();
                quote = None;
            }
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None => {}
        }
    }
}

fn quoted(value: &str) -> Option<String> {
    let v = value.trim().trim_end_matches(',');
    v.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .map(str::to_string)
}

fn normalize_py_dep(spec: &str) -> String {
    let end = spec.find(['<', '>', '=', '!', '~', '[', ';', ' ', '\t']).unwrap_or(spec.len());
    spec[..end].trim().to_ascii_lowercase()
}

const PYTHON_STDLIB: &[&str] = &[
    "abc", "aifc", "annotationlib", "argparse", "array", "ast", "asynchat", "asyncio", "asyncore", "atexit", "audioop", "base64",
    "bdb", "binascii", "binhex", "bisect", "builtins", "bz2", "cProfile", "calendar", "cgi", "cgitb", "chunk", "cmath", "cmd",
    "code", "codecs", "codeop", "collections", "colorsys", "compileall", "compression", "concurrent", "configparser",
    "contextlib", "contextvars", "copy", "copyreg", "crypt", "csv", "ctypes", "curses", "dataclasses", "datetime", "dbm",
    "decimal", "difflib", "dis", "distutils", "doctest", "dummy_threading", "email", "encodings", "ensurepip", "enum", "errno",
    "faulthandler", "fcntl", "filecmp", "fileinput", "fnmatch", "formatter", "fractions", "ftplib", "functools", "gc",
    "genericpath", "getopt", "getpass", "gettext", "glob", "graphlib", "grp", "gzip", "hashlib", "heapq", "hmac", "html", "http",
    "imaplib", "imghdr", "imp", "importlib", "inspect", "io", "ipaddress", "itertools", "json", "keyword", "linecache", "locale",
    "logging", "lzma", "macpath", "mailbox", "mailcap", "marshal", "math", "mimetypes", "mmap", "modulefinder", "msilib",
    "msvcrt", "multiprocessing", "netrc", "nis", "nntplib", "nt", "ntpath", "nturl2path", "numbers", "opcode", "operator",
    "optparse", "os", "ossaudiodev", "parser", "pathlib", "pdb", "pickle", "pickletools", "pipes", "pkgutil", "platform",
    "plistlib", "poplib", "posix", "posixpath", "pprint", "profile", "pstats", "pty", "pwd", "py_compile", "pyclbr", "pydoc",
    "pydoc_data", "pyexpat", "queue", "quopri", "random", "re", "readline", "reprlib", "resource", "rlcompleter", "runpy",
    "sched", "secrets", "select", "selectors", "shelve", "shlex", "shutil", "signal", "site", "smtpd", "smtplib", "sndhdr",
    "socket", "socketserver", "spwd", "sqlite3", "sre_compile", "sre_constants", "sre_parse", "ssl", "stat", "statistics",
    "string", "stringprep", "struct", "subprocess", "sunau", "symbol", "symtable", "sys", "sysconfig", "syslog", "tabnanny",
    "tarfile", "telnetlib", "tempfile", "termios", "textwrap", "threading", "time", "timeit", "tkinter", "token", "tokenize",
    "tomllib", "trace", "traceback", "tracemalloc", "tty", "turtle", "turtledemo", "types", "typing", "unicodedata", "unittest",
    "urllib", "uu", "uuid", "venv", "warnings", "wave", "weakref", "webbrowser", "winreg", "winsound", "wsgiref", "xdrlib", "xml",
    "xmlrpc", "zipapp", "zipfile", "zipimport", "zlib", "zoneinfo",
];

const PYTHON_STDLIB_PACKAGES: &[&str] = &[
    "asyncio", "collections", "compression", "concurrent", "ctypes", "curses", "dbm", "distutils", "email", "encodings", "html",
    "http", "importlib", "json", "logging", "multiprocessing", "os", "pathlib", "sqlite3", "string", "sysconfig", "tkinter",
    "unittest", "urllib", "wsgiref", "xml", "xmlrpc", "zoneinfo",
];

const PYTHON_MODULES_WITH_ANOTHER_PACKAGE_NAME: &[(&str, &str)] = &[
    ("attr", "attrs"),
    ("bs4", "beautifulsoup4"),
    ("cv2", "opencv_python"),
    ("pil", "pillow"),
    ("pkg_resources", "setuptools"),
    ("rest_framework", "djangorestframework"),
    ("sklearn", "scikit_learn"),
];

pub struct InstalledPython {
    packages: BTreeSet<String>,
}

impl InstalledPython {
    pub fn read(root: &Path, package_dirs: &[String]) -> Self {
        let mut names = BTreeSet::new();
        for dir in package_dirs.iter().map(|d| root.join(d)).chain([root.to_path_buf()]) {
            let text = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
            let mut listed = Profile::default();
            read_requirements(&dir, &mut listed);
            names.extend(listed.deps);
            for entry in std::fs::read_dir(dir.join("requirements")).into_iter().flatten().flatten() {
                names.extend(requirement_names(&std::fs::read_to_string(entry.path()).unwrap_or_default()));
            }
            read_dependency_sections(&text("pyproject.toml"), &mut names);
            read_dependency_sections(&text("Pipfile"), &mut names);
            if let Some((_, list)) = text("setup.py").split_once("install_requires") {
                flush_py_deps(list.split(']').next().unwrap_or_default(), &mut names);
            }
            if let Some((_, list)) = text("setup.cfg").split_once("install_requires") {
                let list: Vec<&str> = list.trim_start_matches([' ', '=']).lines().take_while(|l| l.is_empty() || l.starts_with([' ', '\t'])).collect();
                names.extend(requirement_names(&list.join("\n")));
            }
        }
        Self { packages: names.into_iter().map(|name| name.replace(['-', '.'], "_")).collect() }
    }

    pub fn provides(&self, module: &str) -> bool {
        let top = module.split('.').next().unwrap_or(module);
        if PYTHON_STDLIB.contains(&top) && (top == module || PYTHON_STDLIB_PACKAGES.contains(&top)) {
            return true;
        }
        let top = top.to_ascii_lowercase();
        let other_name = PYTHON_MODULES_WITH_ANOTHER_PACKAGE_NAME.iter().find(|(name, _)| *name == top).map(|(_, package)| *package);
        self.packages.iter().any(|package| {
            Some(package.as_str()) == other_name || ["", "py", "python_", "django_"].iter().any(|prefix| package.strip_prefix(prefix) == Some(&top))
        })
    }
}

fn read_dependency_sections(text: &str, names: &mut BTreeSet<String>) {
    let (mut section, mut in_list) = ("", false);
    for line in text.lines().map(str::trim) {
        if !in_list && line.starts_with('[') && line.ends_with(']') {
            section = line.trim_matches(['[', ']']).trim();
            continue;
        }
        let (key, value) = line.split_once('=').map_or((line, ""), |(key, value)| (key.trim(), value.trim()));
        let is_dependency_list = matches!((section, key), ("project", "dependencies") | ("tool.uv", "dev-dependencies"))
            || matches!(section, "project.optional-dependencies" | "dependency-groups");
        if in_list {
            flush_py_deps(line, names);
        } else if is_dependency_list {
            flush_py_deps(value, names);
            in_list = value.starts_with('[');
        } else if matches!(section, "packages" | "dev-packages") || (section.starts_with("tool.poetry") && section.ends_with("dependencies")) {
            names.insert(normalize_py_dep(key.trim_matches('"')));
        }
        in_list &= !line.trim_end_matches(',').ends_with(']');
    }
}

fn requirement_names(text: &str) -> impl Iterator<Item = String> {
    text.lines()
        .map(|raw| raw.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.starts_with('-') && !line.contains("://"))
        .map(normalize_py_dep)
        .filter(|dep| !dep.is_empty())
}

fn read_requirements(root: &Path, p: &mut Profile) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !(name.starts_with("requirements") && name.ends_with(".txt")) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        p.deps.extend(requirement_names(&text));
    }
}

fn has_django_manage<'a>(mut files: impl Iterator<Item = &'a FileRecord>, scope: Option<&str>) -> bool {
    files
        .find(|f| scope.is_none_or(|p| f.rel.starts_with(p)) && f.rel.rsplit('/').next().unwrap_or(&f.rel) == "manage.py")
        .is_some_and(|m| std::fs::read_to_string(&m.abs).is_ok_and(|t| t.contains("DJANGO_SETTINGS_MODULE")))
}

pub fn route_hints(profile: &Profile, inv: &Inventory) -> Vec<RouteHint> {
    let mut hints = Vec::new();
    for f in &inv.files {
        let rel = f.rel.as_str();
        let (scope_rel, scope_fw) = profile.scope_of(rel);
        let uses = |fw: &str| scope_fw.iter().any(|x| x == fw);
        let trimmed = scope_rel.strip_prefix("src/").unwrap_or(scope_rel);

        if uses("Next.js") {
            if let Some(rest) = trimmed.strip_prefix("app/")
                && let Some(kind) = next_app_kind(rest)
            {
                hints.push(RouteHint { file: f.id, label: format!("{kind} {}", next_app_route(rest)) });
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("pages/")
                && !rest.starts_with('_')
            {
                let kind = if rest.starts_with("api/") { "API" } else { "page" };
                hints.push(RouteHint { file: f.id, label: format!("{kind} {}", pages_route(rest)) });
                continue;
            }
        }
        if is_generic_entry(trimmed) {
            hints.push(RouteHint { file: f.id, label: format!("entry: {rel}") });
        }
        if uses("Django") {
            let base = rel.rsplit('/').next().unwrap_or(rel);
            let app = rel.rfind('/').map_or("project", |i| rel[..i].rsplit('/').next().unwrap_or("project"));
            let label = match base {
                "urls.py" => Some(format!("urls {app}")),
                "manage.py" => Some("manage".into()),
                "wsgi.py" => Some("wsgi".into()),
                "asgi.py" => Some("asgi".into()),
                _ => None,
            };
            if let Some(label) = label {
                hints.push(RouteHint { file: f.id, label });
            }
        }
    }
    for entry in &profile.manifest_entries {
        if let Some(f) = inv.files.iter().find(|f| f.rel == *entry) {
            hints.push(RouteHint { file: f.id, label: format!("manifest entry: {}", f.rel) });
        }
    }
    hints
}

fn next_app_kind(rest: &str) -> Option<&'static str> {
    let base = rest.rsplit('/').next().unwrap_or(rest);
    match base.split('.').next().unwrap_or(base) {
        "page" => Some("page"), "route" => Some("API"), "layout" => Some("layout"),
        "loading" => Some("loading"), "error" => Some("error"), "not-found" => Some("not-found"),
        "opengraph-image" => Some("opengraph-image"), "twitter-image" => Some("twitter-image"),
        "sitemap" => Some("sitemap"), "robots" => Some("robots"), "manifest" => Some("manifest"),
        "favicon" => Some("favicon"), "icon" => Some("icon"), "apple-icon" => Some("apple-icon"),
        _ => None,
    }
}

fn next_app_route(rest: &str) -> String {
    let parts: Vec<&str> = rest.split('/').collect();
    let segs: Vec<String> = parts[..parts.len().saturating_sub(1)]
        .iter()
        .filter(|s| !(s.starts_with('(') && s.ends_with(')')) && !s.starts_with('@'))
        .map(|s| dynamic_segment(s))
        .collect();
    format!("/{}", segs.join("/"))
}

fn pages_route(rest: &str) -> String {
    let no_ext = rest.rsplit_once('.').map_or(rest, |(a, _)| a);
    let no_idx = no_ext.strip_suffix("/index").unwrap_or(if no_ext == "index" { "" } else { no_ext });
    let segs: Vec<String> = no_idx.split('/').filter(|s| !s.is_empty()).map(dynamic_segment).collect();
    format!("/{}", segs.join("/"))
}

fn dynamic_segment(seg: &str) -> String {
    if seg.starts_with('[') && seg.ends_with(']') {
        format!(":{}", seg[1..seg.len() - 1].trim_start_matches("..."))
    } else {
        seg.to_string()
    }
}

fn is_generic_entry(trimmed: &str) -> bool {
    matches!(
        trimmed,
        "index.ts" | "index.js" | "main.ts" | "main.js" | "server.ts" | "server.js"
            | "app.ts" | "app.js" | "cli.ts" | "cli.js" | "middleware.ts" | "middleware.js"
            | "__main__.py" | "app.py" | "main.py" | "cli.py"
            | "main.go" | "main.rs" | "lib.rs"
    ) || trimmed.ends_with("/__main__.py")
        || trimmed.ends_with("/app.py")
        || trimmed.ends_with("/main.py")
        || trimmed.ends_with("/main.go")
        || trimmed.ends_with("/main.rs")
        || trimmed.ends_with("/lib.rs")
}

fn ancestor_dirs_for(inv: &Inventory, pred: fn(crate::types::Language) -> bool) -> Vec<String> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    dirs.insert(String::new());
    for f in &inv.files {
        if !pred(f.language) {
            continue;
        }
        let mut cur = f.dir();
        loop {
            dirs.insert(cur.to_string());
            match cur.rsplit_once('/') {
                Some((parent, _)) => cur = parent,
                None => break,
            }
        }
    }
    dirs.into_iter().collect()
}

fn join_rel_dir(base: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    let norm = rel.replace('\\', "/");
    for seg in norm.split('/') {
        match seg {
            "" | "." => {}
            ".." => { parts.pop()?; }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn strip_go_major_suffix(mod_path: &str) -> &str {
    if let Some((head, tail)) = mod_path.rsplit_once('/')
        && let Some(num) = tail.strip_prefix('v')
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
    {
        return head;
    }
    mod_path
}

fn read_go_modules(inv: &Inventory, p: &mut Profile) {
    let has_go = inv.files.iter().any(|f| f.language.is_go());
    if !has_go && !inv.root.join("go.mod").is_file() {
        return;
    }
    for dir in ancestor_dirs_for(inv, |l| l.is_go()) {
        let path = if dir.is_empty() { inv.root.join("go.mod") } else { inv.root.join(&dir).join("go.mod") };
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let mut in_require = false;
        let mut in_replace = false;
        for raw in text.lines() {
            let line = raw.split("//").next().unwrap_or(raw).trim();
            if line.is_empty() {
                continue;
            }
            if line == ")" {
                in_require = false;
                in_replace = false;
                continue;
            }
            if let Some(rest) = line.strip_prefix("module ") {
                let m = rest.trim().trim_matches('"');
                if !m.is_empty() {
                    if p.project_name.is_none() && dir.is_empty() {
                        p.project_name = m.rsplit('/').next().map(str::to_string);
                    }
                    p.mappings.go_modules.push((m.to_string(), dir.clone()));
                }
                continue;
            }
            if line.starts_with("require (") || line == "require(" {
                in_require = true;
                continue;
            }
            if line.starts_with("replace (") || line == "replace(" {
                in_replace = true;
                continue;
            }
            let req_line = if in_require { Some(line) } else { line.strip_prefix("require ").map(str::trim) };
            if let Some(rl) = req_line
                && let Some(dep) = rl.split_whitespace().next()
            {
                let dep = dep.trim_matches('"');
                if !dep.is_empty() {
                    p.deps.insert(dep.to_string());
                    p.deps.insert(strip_go_major_suffix(dep).to_string());
                }
                continue;
            }
            let rep_line = if in_replace { Some(line) } else { line.strip_prefix("replace ").map(str::trim) };
            if let Some(rl) = rep_line
                && let Some((lhs, rhs)) = rl.split_once("=>")
                && let Some(from_mod) = lhs.split_whitespace().next().map(|s| s.trim_matches('"'))
                && let Some(target) = rhs.split_whitespace().next().map(|s| s.trim_matches('"'))
                && (target.starts_with("./") || target.starts_with("../"))
                && let Some(resolved_dir) = join_rel_dir(&dir, target)
            {
                p.mappings.go_modules.push((from_mod.to_string(), resolved_dir));
            }
        }
    }
    p.mappings.go_modules.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.cmp(b)));
    p.mappings.go_modules.dedup();
}

fn parse_toml_string_val(raw: &str) -> Option<String> {
    let s = raw.split('#').next().unwrap_or(raw).trim();
    if s.len() >= 2 && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) {
        Some(s[1..s.len() - 1].to_string())
    } else {
        None
    }
}

fn read_rust_crates(inv: &Inventory, p: &mut Profile) {
    let has_rs = inv.files.iter().any(|f| f.language.is_rust());
    if !has_rs && !inv.root.join("Cargo.toml").is_file() {
        return;
    }
    for dir in ancestor_dirs_for(inv, |l| l.is_rust()) {
        let path = if dir.is_empty() { inv.root.join("Cargo.toml") } else { inv.root.join(&dir).join("Cargo.toml") };
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let mut section = String::new();
        let mut pkg_name: Option<String> = None;
        let mut pkg_desc: Option<String> = None;
        let mut lib_name: Option<String> = None;
        let mut lib_path: Option<String> = None;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line.trim_matches(|c| c == '[' || c == ']').trim().to_string();
                if let Some(sub) = section
                    .strip_prefix("dependencies.")
                    .or_else(|| section.strip_prefix("dev-dependencies."))
                    .or_else(|| section.strip_prefix("build-dependencies."))
                    .or_else(|| section.strip_prefix("workspace.dependencies."))
                {
                    let dep = sub.split('.').next().unwrap_or(sub).trim_matches('"');
                    if !dep.is_empty() {
                        p.deps.insert(dep.to_string());
                    }
                }
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let key = k.trim().trim_matches('"');
            match section.as_str() {
                "package" => match key {
                    "name" => pkg_name = parse_toml_string_val(v),
                    "description" => pkg_desc = parse_toml_string_val(v),
                    _ => {}
                },
                "lib" => match key {
                    "name" => lib_name = parse_toml_string_val(v),
                    "path" => lib_path = parse_toml_string_val(v),
                    _ => {}
                },
                "dependencies" | "dev-dependencies" | "build-dependencies" | "workspace.dependencies"
                    if !key.is_empty() =>
                {
                    p.deps.insert(key.to_string());
                }
                _ => {}
            }
        }
        if let Some(raw_name) = lib_name.or_else(|| pkg_name.clone()) {
            if dir.is_empty() {
                if p.project_name.is_none() {
                    p.project_name = pkg_name.clone().or_else(|| Some(raw_name.clone()));
                }
                if p.description.is_none() {
                    p.description = pkg_desc;
                }
            }
            let crate_ident = raw_name.replace('-', "_");
            let src_dir = if let Some(lp) = lib_path {
                let norm_lp = normalize_rel(&lp);
                let lp_dir = norm_lp.rsplit_once('/').map_or("", |(d, _)| d);
                rebase(&dir, lp_dir)
            } else {
                let candidate = rebase(&dir, "src");
                if inv.root.join(&candidate).is_dir() { candidate } else { dir.clone() }
            };
            p.mappings.rust_crates.push((crate_ident, src_dir));
        }
    }
    p.mappings.rust_crates.sort();
    p.mappings.rust_crates.dedup();
}

fn normalize_rel(s: &str) -> String {
    s.replace('\\', "/").trim_start_matches("./").trim_end_matches('/').to_string()
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

pub fn strip_jsonc(input: &str) -> String {
    let (mut no_comments, mut chars, mut in_str, mut esc) = (String::with_capacity(input.len()), input.chars().peekable(), false, false);
    while let Some(c) = chars.next() {
        if in_str {
            no_comments.push(c);
            if esc { esc = false; } else if c == '\\' { esc = true; } else if c == '"' { in_str = false; }
            continue;
        }
        match c {
            '"' => { in_str = true; no_comments.push(c); }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' { no_comments.push('\n'); break; }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' { break; }
                    prev = n;
                }
                no_comments.push(' ');
            }
            _ => no_comments.push(c),
        }
    }
    let chars: Vec<char> = no_comments.chars().collect();
    let (mut out, mut in_str, mut esc) = (String::with_capacity(chars.len()), false, false);
    for (i, &c) in chars.iter().enumerate() {
        if in_str {
            out.push(c);
            if esc { esc = false; } else if c == '\\' { esc = true; } else if c == '"' { in_str = false; }
            continue;
        }
        if c == '"' { in_str = true; }
        if c == ',' && matches!(chars[i + 1..].iter().find(|ch| !ch.is_whitespace()), Some('}' | ']')) {
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inv_at(root: PathBuf, rels: &[&str]) -> Inventory {
        use crate::types::{FileClass, FileRecord, Language};
        Inventory {
            files: rels
                .iter()
                .enumerate()
                .map(|(id, rel)| FileRecord {
                    id,
                    rel: (*rel).into(),
                    abs: root.join(rel),
                    language: Language::from_path(Path::new(rel)).unwrap_or(Language::Ts),
                    bytes: 10,
                    loc: 1,
                    class: FileClass::Source,
                })
                .collect(),
            root,
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        }
    }

    fn write_tree(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("codearch-prof-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn jsonc_routes_and_py_dep_helpers() {
        let v: serde_json::Value = serde_json::from_str(&strip_jsonc(
            r#"{// c
"compilerOptions":{/* b */"baseUrl":".","paths":{"@/*":["src/*"],},},"url":"https://a/b","note":"not // c"}"#,
        )).unwrap();
        assert_eq!(v["compilerOptions"]["baseUrl"], ".");
        assert_eq!(v["url"], "https://a/b");
        assert_eq!(next_app_route("dashboard/(admin)/[id]/page.tsx"), "/dashboard/:id");
        assert_eq!(next_app_route("page.tsx"), "/");
        assert_eq!(pages_route("api/users/[id].ts"), "/api/users/:id");
        assert_eq!(pages_route("index.tsx"), "/");
        assert_eq!(pages_route("blog/index.tsx"), "/blog");
        assert_eq!(next_app_kind("search/loading.tsx"), Some("loading"));
        assert_eq!(next_app_kind("search/grid.tsx"), None);
        assert_eq!(normalize_py_dep("sqlalchemy[asyncio]>=2.0"), "sqlalchemy");
        assert_eq!(normalize_py_dep("PyJWT==1.4.2"), "pyjwt");
        assert_eq!(rebase("packages/web", "../shared/*"), "packages/shared/*");
        assert_eq!(rebase("packages/web", "."), "packages/web");
        assert!(is_generic_entry("pkg/__main__.py") && !is_generic_entry("pkg/models.py"));
    }

    #[test]
    fn installed_python_reads_every_dependency_file() {
        let dir = tmp_dir("installed-python");
        let files = [
            ("requirements-dev.txt", "PyYAML==6.0\n"),
            ("requirements/base.txt", "beautifulsoup4>=4\n-r other.txt\n"),
            ("pyproject.toml", "[project]\nname = \"helper\"\ndependencies = [\n  \"tomlkit[extra]>=1\",\n]\n[project.optional-dependencies]\ntest = [\"pytest-mock\"]\n[tool.poetry.group.dev.dependencies]\nblack = \"*\"\n[tool.ruff]\nselect = [\"near\"]\n"),
            ("Pipfile", "[packages]\nrequests = \"*\"\n"),
            ("setup.py", "setup(install_requires=['six>=1.0'], py_modules=['job'])\n"),
            ("api/setup.cfg", "[options]\ninstall_requires =\n    attrs\npackages = moved\n"),
        ];
        for (name, text) in files {
            write_tree(&dir.join(name), text);
        }
        let installed = InstalledPython::read(&dir, &["api".to_string()]);
        for module in ["yaml", "bs4", "tomlkit.items", "pytest_mock", "black", "requests", "six.moves", "attr", "tomllib", "xml.etree", "platform"] {
            assert!(installed.provides(module), "{module}");
        }
        for module in ["helper", "near", "job", "moved", "extra", "platform.db", "test.helpers", "options"] {
            assert!(!installed.provides(module), "{module}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_pyproject_poetry_and_requirements() {
        let dir = tmp_dir("py");
        write_tree(&dir.join("pyproject.toml"), "[project]\nname = \"Flask-SQLAlchemy\"\ndescription = \"Desc.\"\ndependencies = [\n\"flask>=2.2.5\",\n'sqlalchemy>=2.0.16',\n]\n");
        let mut p = Profile::default();
        read_pyproject(&dir, &mut p);
        assert_eq!(p.project_name.as_deref(), Some("Flask-SQLAlchemy"));
        assert!(p.deps.contains("flask") && p.deps.contains("sqlalchemy"));

        write_tree(&dir.join("pyproject.toml"), "[tool.poetry]\nname = \"shop\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\ndjango = \"^5.0\"\n");
        let mut p2 = Profile::default();
        read_pyproject(&dir, &mut p2);
        assert!(p2.deps.contains("django") && !p2.deps.contains("python"));

        write_tree(&dir.join("requirements.txt"), "# web\ndjango==1.10.5\ndjangorestframework>=3.0 # api\n-r base.txt\nhttps://x/p.zip\nsix\n");
        let mut p3 = Profile::default();
        read_requirements(&dir, &mut p3);
        assert_eq!(p3.deps.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_workspace_globs_expand_past_sixty_four_packages() {
        let dir = tmp_dir("nested-ws");
        write_tree(&dir.join("pnpm-workspace.yaml"), "packages:\n  - packages/*/*\n  - tools/**\n");
        for i in 0..70 {
            write_tree(&dir.join(format!("packages/group{}/pkg{i}/package.json", i % 7)), &format!(r#"{{"name":"@acme/pkg{i}"}}"#));
        }
        write_tree(&dir.join("packages/group0/package.json"), r#"{"name":"not-a-member"}"#);
        write_tree(&dir.join("tools/a/b/c/package.json"), r#"{"name":"@acme/deep"}"#);
        write_tree(&dir.join("tools/a/node_modules/x/package.json"), r#"{"name":"x"}"#);
        let p = detect(&inv_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(p.package_dirs.len(), 71);
        assert!(p.package_dirs.contains(&"packages/group6/pkg69".into()) && p.package_dirs.contains(&"tools/a/b/c".into()));
        let names: Vec<&str> = p.mappings.workspace_packages.iter().map(|w| w.name.as_str()).collect();
        assert!(names.contains(&"@acme/pkg69") && names.contains(&"@acme/deep") && !names.contains(&"x"));
    }

    #[test]
    fn tsconfig_extends_chains_carry_paths_aliases() {
        let dir = tmp_dir("extends");
        write_tree(&dir.join("tsconfig.json"), r#"{"extends":"./tsconfig.base","files":[]}"#);
        write_tree(&dir.join("tsconfig.base.json"), r#"{"extends":["./config/paths.json"]}"#);
        write_tree(&dir.join("config/paths.json"), r#"{"compilerOptions":{"paths":{"@app/*":["../src/*"]}}}"#);
        write_tree(&dir.join("tools/tsconfig/package.json"), r#"{"name":"@acme/tsconfig"}"#);
        write_tree(&dir.join("tools/tsconfig/base.json"), r#"{"compilerOptions":{"baseUrl":"../..","paths":{"@lib/*":["libs/*"]}}}"#);
        write_tree(&dir.join("node_modules/@ext/cfg/tsconfig.json"), r#"{"compilerOptions":{"paths":{"@ext/*":["./ext/*"]}}}"#);
        write_tree(&dir.join("apps/web/tsconfig.json"), r#"{"extends":"@acme/tsconfig/base.json"}"#);
        write_tree(&dir.join("apps/api/tsconfig.json"), r#"{"extends":"@ext/cfg"}"#);
        let local: HashMap<String, String> = [("@acme/tsconfig".into(), "tools/tsconfig".into())].into();
        let mut p = Profile::default();
        for d in ["", "apps/web", "apps/api"] {
            read_tsconfig(&dir, d, &local, &mut p);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(p.mappings.paths.contains(&("@app/*".into(), vec!["src/*".into()])));
        assert!(p.mappings.paths.contains(&("@lib/*".into(), vec!["libs/*".into()])));
        assert!(p.mappings.paths.contains(&("@ext/*".into(), vec!["node_modules/@ext/cfg/ext/*".into()])));
        assert_eq!(p.mappings.scopes.iter().find(|s| s.dir == "apps/web").unwrap().paths, vec![("@lib/*".into(), vec!["libs/*".into()])]);
    }

    #[test]
    fn workspaces_merge_package_manifests_and_exports() {
        let dir = tmp_dir("mono");
        write_tree(&dir.join("package.json"), r##"{"name":"mono","workspaces":["packages/*"],"imports":{"#root":"./src/root.ts"}}"##);
        write_tree(&dir.join("packages/pkg/package.json"), r##"{"name":"pkg","dependencies":{"react":"18"},"exports":{".":"./src/index.ts","./util":"./src/util.ts","./remote":{"types":"./lib/r.d.ts","default":"./lib/remote.js"},"./*":"./src/*.ts"},"imports":{"#util":"./src/util.ts","#nested":{"import":{"default":"./src/x.ts"}}}}"##);
        write_tree(&dir.join("packages/pkg/tsconfig.json"), r#"{"compilerOptions":{"baseUrl":".","paths":{"@shared/*":["../shared/*"]}}}"#);
        write_tree(&dir.join("packages/api/pyproject.toml"), "[project]\nname = \"api\"\ndependencies = [\"flask\"]\n");
        write_tree(&dir.join("packages/api/manage.py"), "os.environ.setdefault('DJANGO_SETTINGS_MODULE', 'api.settings')\n");
        write_tree(&dir.join("packages/empty/README.md"), "empty\n");
        let p = detect(&inv_at(dir.clone(), &["packages/api/manage.py"]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(p.package_dirs, vec!["packages/api", "packages/pkg"]);
        assert!(p.frameworks.contains(&"React".into()) && p.frameworks.contains(&"Flask".into()) && p.frameworks.contains(&"Django".into()));
        assert_eq!(p.mappings.root_imports, vec![("#root".into(), vec!["src/root.ts".into()])]);
        let pkg = p.mappings.workspace_packages.iter().find(|w| w.name == "pkg").unwrap();
        assert_eq!(pkg.entries, vec!["packages/pkg/src/index.ts"]);
        assert_eq!(pkg.subpaths.len(), 3);
        assert!(p.package_frameworks.iter().find(|(d, _)| d == "packages/api").unwrap().1.contains(&"Django".into()));
        assert!(!p.package_frameworks.iter().find(|(d, _)| d == "packages/pkg").unwrap().1.contains(&"Django".into()));
    }

    #[test]
    fn standalone_app_and_scoped_route_hints() {
        let dir = tmp_dir("standalone");
        write_tree(&dir.join("pyproject.toml"), "[project]\nname = \"backend\"\n");
        write_tree(&dir.join("src-ui/package.json"), r#"{"name":"ui"}"#);
        write_tree(&dir.join("src-ui/tsconfig.json"), r#"{"compilerOptions":{"baseUrl":"./"}}"#);
        let p = detect(&inv_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(p.package_dirs.is_empty() && p.mappings.extra_base_urls == vec!["src-ui"]);

        let scoped = Profile {
            frameworks: vec!["Next.js".into(), "Django".into()],
            package_dirs: vec!["packages/api".into(), "packages/web".into()],
            package_frameworks: vec![("packages/api".into(), vec!["Django".into()]), ("packages/web".into(), vec!["Next.js".into()])],
            ..Default::default()
        };
        let inv = inv_at(".".into(), &["packages/web/app/page.tsx", "packages/api/app/page.tsx", "packages/api/urls.py", "packages/web/urls.py"]);
        let labels: Vec<String> = route_hints(&scoped, &inv).into_iter().map(|h| h.label).collect();
        assert_eq!(labels.iter().filter(|l| l.starts_with("page ")).count(), 1);
        assert!(labels.contains(&"urls api".into()) && !labels.contains(&"urls web".into()));
    }
}
