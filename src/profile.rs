//! Stage 1 — Profile.
//!
//! Job    Identify ecosystem, frameworks and module resolution rules before parsing.
//! In     Inventory (for entry-point shapes) + manifests on disk
//! Out    Profile { frameworks, deps, mappings, ... }
//! Fails  No recognized manifest -> empty profile, run continues.
//!
//! This stage runs before parsing because it changes how later stages behave:
//! tsconfig path aliases decide what stage 3 can resolve, and framework
//! conventions decide what counts as an entry point.

use crate::inventory::Inventory;
use crate::types::{FileRecord, RouteHint};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Dependency name -> display name. Order here is the order shown in the map.
const FRAMEWORKS: &[(&str, &str)] = &[
    ("next", "Next.js"),
    ("nuxt", "Nuxt"),
    ("@angular/core", "Angular"),
    ("@nestjs/core", "NestJS"),
    ("react", "React"),
    ("vue", "Vue"),
    ("svelte", "Svelte"),
    ("solid-js", "Solid"),
    ("express", "Express"),
    ("fastify", "Fastify"),
    ("koa", "Koa"),
    ("hono", "Hono"),
    ("@trpc/server", "tRPC"),
    ("graphql", "GraphQL"),
    ("@prisma/client", "Prisma"),
    ("drizzle-orm", "Drizzle"),
    ("typeorm", "TypeORM"),
    ("mongoose", "Mongoose"),
    ("kysely", "Kysely"),
    ("next-auth", "Auth.js"),
    ("@auth/core", "Auth.js"),
    ("passport", "Passport"),
    ("stripe", "Stripe"),
    ("@supabase/supabase-js", "Supabase"),
    ("firebase", "Firebase"),
    ("redis", "Redis"),
    ("ioredis", "Redis"),
    ("bullmq", "BullMQ"),
    ("socket.io", "Socket.IO"),
    ("electron", "Electron"),
    ("react-native", "React Native"),
    ("tailwindcss", "Tailwind CSS"),
    ("vite", "Vite"),
    ("webpack", "webpack"),
    ("vitest", "Vitest"),
    ("jest", "Jest"),
    ("@playwright/test", "Playwright"),
    ("zod", "Zod"),
    // Python (M4). Matched against normalized dependency names from
    // pyproject.toml and requirements files, not against imports.
    ("django", "Django"),
    ("fastapi", "FastAPI"),
    ("flask", "Flask"),
    ("sqlalchemy", "SQLAlchemy"),
    ("djangorestframework", "DRF"),
];

#[derive(Debug, Clone)]
pub struct PathScope {
    pub dir: String,
    pub paths: Vec<(String, Vec<String>)>,
    pub base_url: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct PathMappings {
    /// tsconfig `compilerOptions.baseUrl`, repository-relative and slash-normalized.
    pub base_url: Option<String>,
    /// tsconfig `compilerOptions.paths`, alias pattern -> replacement patterns.
    pub paths: Vec<(String, Vec<String>)>,
    /// Package-level baseUrls rebased to repository-relative form (slice 2).
    /// Tried in order after `base_url`; first hit wins.
    pub extra_base_urls: Vec<String>,
    pub scopes: Vec<PathScope>,
    /// Workspace packages by `package.json` name, so `import 'shared/x'` in a
    /// monorepo reaches `packages/shared/x` instead of filing as an npm
    /// package. Tried after every tsconfig rule, as node_modules is.
    pub workspace_packages: Vec<WorkspacePackage>,
    pub local_packages: BTreeSet<String>,
    /// Root `package.json` `"imports"` map. Tried after the nearest package.
    pub root_imports: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Default, Clone)]
pub struct WorkspacePackage {
    pub name: String,
    /// Repository-relative package dir.
    pub dir: String,
    /// Repository-relative entry candidates for the bare name, in order
    /// (`exports["."]`, `module`, `main`).
    pub entries: Vec<String>,
    /// `exports` keys other than `.`, pattern to rebased targets.
    pub subpaths: Vec<(String, Vec<String>)>,
    /// `imports` keys (`#…`) to rebased targets.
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
    /// Declared entry points from package.json `main`/`bin`.
    pub manifest_entries: Vec<String>,
    /// Workspace package dirs (repository-relative, sorted), from `workspaces`
    /// or `pnpm-workspace.yaml`. Empty for single-package repos: no behavior
    /// change there. Slice 3 will hang per-package resolver roots off this.
    pub package_dirs: Vec<String>,
    /// Frameworks per workspace package dir, same order as `package_dirs`.
    /// The global `frameworks` stays the union (Stack display, Django gate
    /// fallback); `route_hints` consults the scope a file lives in, so a
    /// Django package cannot label a stray `urls.py` in its neighbor.
    pub package_frameworks: Vec<(String, Vec<String>)>,
}

impl Profile {
    /// Longest workspace package containing `rel`, else the root: the
    /// scope-relative path plus that scope's frameworks. Empty
    /// `package_dirs` collapses to `(rel, global)` — single-package behavior
    /// is therefore unchanged by construction.
    fn scope_of<'a>(&'a self, rel: &'a str) -> (&'a str, &'a [String]) {
        let mut best: Option<(&str, &[String])> = None;
        for dir in &self.package_dirs {
            let prefix = format!("{dir}/");
            if let Some(rest) = rel.strip_prefix(&prefix) {
                let longer = best.map(|(r, _)| rest.len() < r.len()).unwrap_or(true);
                if longer {
                    let fw = self
                        .package_frameworks
                        .iter()
                        .find(|(d, _)| d == dir)
                        .map(|(_, f)| f.as_slice())
                        .unwrap_or(&[]);
                    best = Some((rest, fw));
                }
            }
        }
        best.unwrap_or((rel, &self.frameworks))
    }
}

pub fn detect(inv: &Inventory) -> Profile {
    let mut p = Profile::default();

    let root_raw = read_json(&inv.root.join("package.json"));
    if let Some(raw) = root_raw.as_ref() {
        read_package_json(raw, "", &mut p);
        p.mappings.root_imports = manifest_map(raw, "imports", "");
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

    // Slice 2: workspace packages merge into the same profile, rebased to
    // repository-relative form. Root is read first so it wins every
    // first-wins rule (alias patterns, baseUrl, name/description).
    p.package_dirs = discover_packages(&inv.root);
    for pkg in p.package_dirs.clone() {
        let dir = inv.root.join(&pkg);
        // Snapshot-diff: the readers merge into `p.deps`, and the difference
        // is the package's own dependency set for its framework scope.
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
        p.package_frameworks.push((pkg.clone(), package_frameworks(inv, &pkg, &pkg_deps)));
    }

    // A standalone app beside a backend (`src-ui/` next to a Django `src/`)
    // is no workspace, yet its tsconfig baseUrl decides how its own imports
    // resolve: paperless-ngx's `'src/app/services/...'` specifiers were all
    // unresolved without it. Only the tsconfig is read; the directory does
    // not become a package, so package scoping is unchanged.
    for app in nested_ts_apps(&inv.root, &inv.manifests, &p.package_dirs) {
        read_tsconfig(&inv.root, &app, &local_dirs, &mut p);
    }

    for (dep, display) in FRAMEWORKS {
        if p.deps.contains(*dep) && !p.frameworks.iter().any(|f| f == display) {
            p.frameworks.push((*display).to_string());
        }
    }

    // The FRAMEWORKS loop above already catches a `django` dependency. These
    // catch Django projects whose manifests are absent or minimal: the
    // framework is recognizable from its entry file alone.
    if !p.frameworks.iter().any(|f| f == "Django") && is_django_project(&inv, &p.deps) {
        p.frameworks.push("Django".to_string());
    }

    p
}

/// The root `package.json` block, generalized over directories. `prefix` is
/// the package dir repository-relative, or empty for the root: manifest
/// entries rebase through it, while name/description only fill when the root
/// left them absent.
fn read_package_json(raw: &serde_json::Value, prefix: &str, p: &mut Profile) {
    p.has_package_json = true;
    if p.project_name.is_none() {
        p.project_name = raw
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
    }
    if p.description.is_none() {
        p.description = raw
            .get("description")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
    }

    for key in ["dependencies", "devDependencies", "peerDependencies"] {
        if let Some(obj) = raw.get(key).and_then(|v| v.as_object()) {
            for name in obj.keys() {
                p.deps.insert(name.clone());
            }
        }
    }

    if let Some(main) = raw.get("main").and_then(|v| v.as_str()) {
        p.manifest_entries.push(rebase(prefix, main));
    }
    match raw.get("bin") {
        Some(serde_json::Value::String(s)) => p.manifest_entries.push(rebase(prefix, s)),
        Some(serde_json::Value::Object(o)) => {
            for v in o.values() {
                if let Some(s) = v.as_str() {
                    p.manifest_entries.push(rebase(prefix, s));
                }
            }
        }
        _ => {}
    }
}

const EXPORT_CONDITIONS: &[&str] = &["source", "import", "module", "default", "require", "node"];

fn manifest_target_shallow(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Object(o) => EXPORT_CONDITIONS
            .iter()
            .find_map(|k| o.get(*k).and_then(|v| v.as_str()).map(str::to_string)),
        _ => None,
    }
}

fn manifest_target(value: &serde_json::Value) -> Option<String> {
    manifest_target_depth(value, 0)
}

fn manifest_target_depth(value: &serde_json::Value, depth: usize) -> Option<String> {
    if depth > 8 {
        return None;
    }
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(arr) => arr
            .iter()
            .find_map(|v| manifest_target_depth(v, depth + 1)),
        serde_json::Value::Object(o) => EXPORT_CONDITIONS
            .iter()
            .find_map(|k| o.get(*k).and_then(|v| manifest_target_depth(v, depth + 1))),
        _ => None,
    }
}

fn manifest_map(raw: &serde_json::Value, field: &str, dir: &str) -> Vec<(String, Vec<String>)> {
    let Some(obj) = raw.get(field).and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    obj.iter()
        .filter(|(key, _)| field != "exports" || *key != ".")
        .filter(|(key, _)| field != "imports" || key.starts_with('#'))
        .map(|(key, value)| {
            let resolved = if field == "exports" {
                manifest_target(value)
            } else {
                manifest_target_shallow(value)
            };
            let targets = resolved.map(|t| vec![rebase(dir, &t)]).unwrap_or_default();
            (key.clone(), targets)
        })
        .collect()
}

/// A workspace package's name and entry candidates. Conditional `exports`
/// take the first string among the usual source-bearing conditions; `types`
/// is skipped (declaration files are not analyzed).
fn workspace_package(raw: &serde_json::Value, dir: &str) -> Option<WorkspacePackage> {
    let name = raw.get("name")?.as_str()?.to_string();
    let mut entries: Vec<String> = Vec::new();
    let dot = match raw.get("exports") {
        Some(serde_json::Value::Object(o)) => o.get("."),
        other => other,
    };
    let export = dot.and_then(manifest_target);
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

/// The root tsconfig block, generalized the same way. Package baseUrls cannot
/// share the single `base_url` slot, so they append to `extra_base_urls`;
/// package alias targets rebase to repository-relative form. Duplicate alias
/// patterns keep the first registration (root before packages, packages in
/// sorted order).
fn read_tsconfig(root: &Path, prefix: &str, local: &HashMap<String, String>, p: &mut Profile) {
    let dir = root.join(prefix);
    for candidate in ["tsconfig.json", "jsconfig.json"] {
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
        let base_url = ts.base_url.map(|(b, decl)| {
            if decl.is_empty() {
                normalize_rel(&b)
            } else {
                rebase(&decl, &b)
            }
        });
        if let Some(rebased) = base_url.clone() {
            if prefix.is_empty() {
                p.mappings.base_url = Some(rebased);
            } else if Some(&rebased) != p.mappings.base_url.as_ref()
                && !p.mappings.extra_base_urls.contains(&rebased)
            {
                p.mappings.extra_base_urls.push(rebased);
            }
        }
        let mut scope_paths = Vec::new();
        if let Some((paths, decl)) = &ts.paths {
            let anchor = base_url.as_deref().unwrap_or(decl);
            for (alias, targets) in paths {
                let list: Vec<String> = targets
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|t| t.as_str())
                            .map(|t| rebase(anchor, t))
                            .collect()
                    })
                    .unwrap_or_default();
                if list.is_empty() {
                    continue;
                }
                scope_paths.push((alias.clone(), list.clone()));
                if p.mappings.paths.iter().any(|(a, _)| a == alias) {
                    continue;
                }
                p.mappings.paths.push((alias.clone(), list));
            }
        }
        p.mappings.scopes.push(PathScope {
            dir: prefix.to_string(),
            paths: scope_paths,
            base_url,
        });
        break;
    }
}

type TsPaths = (serde_json::Map<String, serde_json::Value>, String);

struct TsConfig {
    base_url: Option<(String, String)>,
    paths: Option<TsPaths>,
}

fn load_tsconfig(root: &Path, file: &Path, local: &HashMap<String, String>, depth: usize) -> Option<TsConfig> {
    if depth > 16 {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    let v: serde_json::Value = serde_json::from_str(&strip_jsonc(&text)).ok()?;
    let dir = file.parent()?;
    let rel_dir = normalize_rel(&rel_of(root, dir));
    let mut out = TsConfig { base_url: None, paths: None };
    let parents: Vec<&str> = match v.get("extends") {
        Some(serde_json::Value::String(s)) => vec![s.as_str()],
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).collect(),
        _ => Vec::new(),
    };
    for spec in parents {
        let Some(parent) = extends_target(root, dir, spec, local)
            .and_then(|f| load_tsconfig(root, &f, local, depth + 1))
        else {
            continue;
        };
        out.base_url = parent.base_url.or(out.base_url);
        out.paths = parent.paths.or(out.paths);
    }
    let co = v.get("compilerOptions");
    if let Some(b) = co.and_then(|c| c.get("baseUrl")).and_then(|b| b.as_str()) {
        out.base_url = Some((b.to_string(), rel_dir.clone()));
    }
    if let Some(paths) = co.and_then(|c| c.get("paths")).and_then(|x| x.as_object()) {
        out.paths = Some((paths.clone(), rel_dir.clone()));
    }
    // TypeScript project references (e.g. Vite's root `tsconfig.json` pointing
    // to `./tsconfig.app.json` and `./tsconfig.node.json`): merge any sibling
    // reference's baseUrl/paths when not already set on this config.
    if let Some(refs) = v.get("references").and_then(|r| r.as_array()) {
        for r in refs {
            let Some(ref_spec) = r.get("path").and_then(|p| p.as_str()) else {
                continue;
            };
            let Some(target) = extends_target(root, dir, ref_spec, local) else {
                continue;
            };
            if target.parent() != Some(dir) || target == file {
                continue;
            }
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
                    None => {
                        out.paths = Some((child_paths, child_decl));
                    }
                }
            }
        }
    }
    Some(out)
}

pub fn in_repo_extends(root: &Path, file: &Path, local: &HashMap<String, String>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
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
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&text)) else {
        return;
    };
    let dir = file.parent().unwrap_or(root);
    let mut parents: Vec<String> = match v.get("extends") {
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        Some(serde_json::Value::Array(a)) => {
            a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
        }
        _ => Vec::new(),
    };
    if let Some(refs) = v.get("references").and_then(|r| r.as_array()) {
        for r in refs {
            if let Some(p) = r.get("path").and_then(|x| x.as_str()) {
                parents.push(p.to_string());
            }
        }
    }
    if parents.is_empty() {
        return;
    }
    for spec in parents {
        let Some(target) = extends_target(root, dir, &spec, local) else {
            continue;
        };
        let Ok(rel) = target.strip_prefix(root) else {
            continue;
        };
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
    let sub = spec.split('/').skip(segs).collect::<Vec<_>>().join("/");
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

/// Join a package dir and a manifest-relative target, lexically normalizing
/// `.`/`..`. `rebase("packages/web", "../shared/*")` is
/// `packages/shared/*`; `rebase("", x)` matches `normalize_rel(x)` except
/// that `"."` maps to `""` (the resolver treats both as the root).
/// A `..` that escapes the root collapses to root-relative rather than
/// failing: the lookup that follows simply misses.
fn rebase(pkg: &str, target: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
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
    let mut patterns: Vec<String> = Vec::new();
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

/// Workspace package dirs, repository-relative and sorted. Sources, in order:
/// root `package.json` `workspaces` (array or `{packages: [...]}`), then
/// `pnpm-workspace.yaml` `packages:` entries (line-scanned, same precedent as
/// `read_requirements`). Globs expand per segment (`*` within a segment, `**`
/// for any depth); `!` negations are ignored. A dir counts only if it holds
/// at least one manifest, so a stale glob cannot invent packages.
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
                next.extend(child_dirs(root, d).into_iter().filter(|c| {
                    seg_match(seg, c.rsplit('/').next().unwrap_or(c))
                }));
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
    let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
        return Vec::new();
    };
    entries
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
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Directories with their own tsconfig/jsconfig that no workspace declares,
/// sorted. Checks top-level dirs plus any nested `package.json` directory
/// already found during the inventory walk (zero extra directory scans).
fn nested_ts_apps(root: &Path, manifests: &[String], packages: &[String]) -> Vec<String> {
    let has_ts_cfg = |rel: &str| {
        ["tsconfig.json", "jsconfig.json"]
            .iter()
            .any(|f| root.join(rel).join(f).is_file())
    };
    let mut out: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        out.extend(
            entries
                .flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|name| !name.starts_with('.') && name != "node_modules")
                .filter(|name| !packages.contains(name))
                .filter(|name| has_ts_cfg(name)),
        );
    }
    for m in manifests {
        let Some((dir, _)) = m.rsplit_once('/') else {
            continue;
        };
        if dir.is_empty() || packages.iter().any(|p| p == dir) {
            continue;
        }
        if has_ts_cfg(dir) {
            out.push(dir.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Minimal `pnpm-workspace.yaml` subset: the `packages:` list. Anything else
/// in the file is ignored.
fn read_pnpm_workspaces(root: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(root.join("pnpm-workspace.yaml")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut in_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with([' ', '\t', '-']) {
            in_section = trimmed == "packages:";
            continue;
        }
        if in_section {
            if let Some(pat) = trimmed.strip_prefix("- ") {
                out.push(pat.trim_matches(|c| c == '"' || c == '\'').to_string());
            }
        }
    }
    out
}

/// At least one manifest the profiler can read.
fn has_manifest(dir: &Path) -> bool {
    for f in ["package.json", "pyproject.toml", "tsconfig.json", "jsconfig.json"] {
        if dir.join(f).is_file() {
            return true;
        }
    }
    std::fs::read_dir(dir)
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .map(|n| n.starts_with("requirements") && n.ends_with(".txt"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// Repository-relative slash path for a path under root.
fn rel_of(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

/// `pyproject.toml`, parsed as the subset that matters: `[project] name`,
/// `[project] dependencies` (single- or multi-line), `[tool.poetry] name`,
/// and `[tool.poetry.dependencies]` keys. A full TOML parser for two fields
/// and a list is dependency weight without benefit; this rejects nothing
/// valid, it just ignores the rest of the file.
fn read_pyproject(root: &Path, p: &mut Profile) {
    let Ok(text) = std::fs::read_to_string(root.join("pyproject.toml")) else {
        return;
    };
    let mut section = String::new();
    let mut in_deps_array = false;
    let mut deps_buf = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            flush_py_deps(&deps_buf, &mut p.deps);
            deps_buf.clear();
            in_deps_array = false;
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if in_deps_array {
            deps_buf.push_str(line);
            deps_buf.push('\n');
            if line.contains(']') {
                flush_py_deps(&deps_buf, &mut p.deps);
                deps_buf.clear();
                in_deps_array = false;
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match (section.as_str(), key) {
            ("project" | "tool.poetry", "name") => {
                if p.project_name.is_none() {
                    if let Some(name) = quoted(value) {
                        p.project_name = Some(name);
                    }
                }
            }
            ("project", "description") => {
                if p.description.is_none() {
                    if let Some(d) = quoted(value) {
                        p.description = Some(d);
                    }
                }
            }
            ("project", "dependencies") => {
                deps_buf.push_str(value);
                deps_buf.push('\n');
                if value.contains(']') {
                    flush_py_deps(&deps_buf, &mut p.deps);
                    deps_buf.clear();
                } else {
                    in_deps_array = true;
                }
            }
            ("tool.poetry.dependencies", dep) => {
                if dep != "python" && dep != "source" {
                    p.deps.insert(normalize_py_dep(dep));
                }
            }
            _ => {}
        }
    }
    flush_py_deps(&deps_buf, &mut p.deps);
}

fn flush_py_deps(buf: &str, deps: &mut BTreeSet<String>) {
    // Collect quoted segments with their quote character, so apostrophes
    // inside double-quoted strings (and vice versa) never split a name.
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in buf.chars() {
        match quote {
            Some(qc) if c == qc => {
                deps.insert(normalize_py_dep(&cur));
                cur.clear();
                quote = None;
            }
            Some(_) => cur.push(c),
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                }
            }
        }
    }
}

fn quoted(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches(',');
    value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .map(|s| s.to_string())
}

/// PEP 508 name → lowercase distribution key: extras, version specifiers,
/// markers and whitespace stripped.
fn normalize_py_dep(spec: &str) -> String {
    let end = spec
        .find(['<', '>', '=', '!', '~', '[', ';', ' ', '\t'])
        .unwrap_or(spec.len());
    spec[..end].trim().to_ascii_lowercase()
}

/// `requirements.txt` and siblings (`requirements-dev.txt`, …) at the
/// repository root: one dependency per line, `#` comments and installer
/// options skipped. These files are in no supported language, so they never
/// reach the inventory — the root directory is scanned directly. Deeper
/// `requirements/` directories are not followed; that layout is rare and the
/// failure is a missed framework label, not a wrong map.
fn read_requirements(root: &Path, p: &mut Profile) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !(name == "requirements.txt"
            || (name.starts_with("requirements") && name.ends_with(".txt")))
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() || line.starts_with('-') || line.contains("://") {
                continue;
            }
            let name = normalize_py_dep(line);
            if !name.is_empty() {
                p.deps.insert(name);
            }
        }
    }
}

/// Django is recognizable without any manifest: `manage.py` is its entry
/// file, and it declares the settings module. The `django` dependency itself
/// is handled by the FRAMEWORKS table; this covers the other two signals.
fn is_django_project(inv: &Inventory, deps: &BTreeSet<String>) -> bool {
    if deps.contains("django") {
        return true;
    }
    has_django_manage(inv.files.iter().chain(inv.skipped.iter()), None)
}

/// A `manage.py` declaring `DJANGO_SETTINGS_MODULE`, optionally scoped to one
/// package dir. Path match alone is weak (`manage.py` could be anything); the
/// settings declaration makes it Django's.
fn has_django_manage<'a>(
    files: impl Iterator<Item = &'a FileRecord>,
    scope: Option<&str>,
) -> bool {
    files
        .filter(|f| scope.map(|p| f.rel.starts_with(p)).unwrap_or(true))
        .find(|f| f.rel.rsplit('/').next().unwrap_or(&f.rel) == "manage.py")
        .map(|m| {
            std::fs::read_to_string(&m.abs)
                .map(|t| t.contains("DJANGO_SETTINGS_MODULE"))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// Frameworks for one workspace package: the FRAMEWORKS table over its own
/// deps only, plus the manage.py scan scoped to its dir. A Django package
/// therefore cannot lend its framework to a neighbor's stray `urls.py`.
fn package_frameworks(inv: &Inventory, pkg: &str, deps: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for (dep, display) in FRAMEWORKS {
        if deps.contains(*dep) && !out.iter().any(|f| f == display) {
            out.push((*display).to_string());
        }
    }
    if !out.iter().any(|f| f == "Django")
        && (deps.contains("django")
            || has_django_manage(
                inv.files.iter().chain(inv.skipped.iter()),
                Some(&format!("{pkg}/")),
            ))
    {
        out.push("Django".to_string());
    }
    out
}

/// Entry points derived from framework conventions and manifest fields.
///
/// This is path-based on purpose: a Next.js route is a fact about the file's
/// location, and no parser recovers it.
pub fn route_hints(profile: &Profile, inv: &Inventory) -> Vec<RouteHint> {
    let mut hints = Vec::new();

    for f in &inv.files {
        let rel = f.rel.as_str();
        // Slice 4: framework rules consult the scope the file lives in and
        // match against the scope-relative path. A Next.js package's `app/`
        // routes fire; the root and its neighbors stay quiet. Generic and
        // manifest entries are scope-agnostic by design (a runnable module
        // is an entry in any package).
        let (scope_rel, scope_fw) = profile.scope_of(rel);
        let uses = |fw: &str| scope_fw.iter().any(|x| x == fw);
        let trimmed = scope_rel.strip_prefix("src/").unwrap_or(scope_rel);

        if uses("Next.js") {
            if let Some(rest) = trimmed.strip_prefix("app/") {
                if let Some(kind) = next_app_kind(rest) {
                    hints.push(RouteHint {
                        file: f.id,
                        label: format!("{kind} {}", next_app_route(rest)),
                    });
                    continue;
                }
            }
            if let Some(rest) = trimmed.strip_prefix("pages/") {
                if !rest.starts_with('_') {
                    let is_api = rest.starts_with("api/");
                    hints.push(RouteHint {
                        file: f.id,
                        label: format!(
                            "{} {}",
                            if is_api { "API" } else { "page" },
                            pages_route(rest)
                        ),
                    });
                    continue;
                }
            }
        }

        if is_generic_entry(trimmed) {
            hints.push(RouteHint {
                file: f.id,
                label: format!("entry: {rel}"),
            });
        }

        // Django: URLconfs are the route table, manage.py the entry script.
        // Views and models stay targets, not entries. Gated on the file's
        // own scope, so a Django package cannot label a stray urls.py in
        // its neighbor — the monorepo case the root-wide gate got wrong.
        if uses("Django") {
            let base = rel.rsplit('/').next().unwrap_or(rel);
            let app = rel
                .rfind('/')
                .map(|i| rel[..i].rsplit('/').next().unwrap_or("project"))
                .unwrap_or("project");
            let kind = match base {
                "urls.py" => Some(format!("urls {app}")),
                "manage.py" => Some("manage".to_string()),
                "wsgi.py" => Some("wsgi".to_string()),
                "asgi.py" => Some("asgi".to_string()),
                _ => None,
            };
            if let Some(label) = kind {
                hints.push(RouteHint { file: f.id, label });
            }
        }
    }

    for entry in &profile.manifest_entries {
        if let Some(f) = inv.files.iter().find(|f| f.rel == *entry) {
            hints.push(RouteHint {
                file: f.id,
                label: format!("manifest entry: {}", f.rel),
            });
        }
    }

    hints
}

fn next_app_kind(rest: &str) -> Option<&'static str> {
    let base = rest.rsplit('/').next().unwrap_or(rest);
    let stem = base.split('.').next().unwrap_or(base);
    match stem {
        "page" => Some("page"),
        "route" => Some("API"),
        "layout" => Some("layout"),
        // Route-adjacent conventions: entries of their route, not standalone
        // pages. Without these, flows start one step late.
        "loading" => Some("loading"),
        "error" => Some("error"),
        "not-found" => Some("not-found"),
        "opengraph-image" => Some("opengraph-image"),
        "twitter-image" => Some("twitter-image"),
        "sitemap" => Some("sitemap"),
        "robots" => Some("robots"),
        "manifest" => Some("manifest"),
        "favicon" => Some("favicon"),
        "icon" => Some("icon"),
        "apple-icon" => Some("apple-icon"),
        _ => None,
    }
}

/// `dashboard/(admin)/[id]/page.tsx` -> `/dashboard/:id`
fn next_app_route(rest: &str) -> String {
    let mut segs: Vec<String> = Vec::new();
    let parts: Vec<&str> = rest.split('/').collect();
    for seg in &parts[..parts.len().saturating_sub(1)] {
        if seg.starts_with('(') && seg.ends_with(')') {
            continue; // route group, not a URL segment
        }
        if seg.starts_with('@') {
            continue; // parallel route slot
        }
        segs.push(dynamic_segment(seg));
    }
    format!("/{}", segs.join("/"))
}

fn pages_route(rest: &str) -> String {
    let without_ext = rest.rsplit_once('.').map(|(a, _)| a).unwrap_or(rest);
    let without_index = without_ext.strip_suffix("/index").unwrap_or(without_ext);
    let without_index = if without_index == "index" {
        ""
    } else {
        without_index
    };
    let segs: Vec<String> = without_index
        .split('/')
        .filter(|s| !s.is_empty())
        .map(dynamic_segment)
        .collect();
    format!("/{}", segs.join("/"))
}

fn dynamic_segment(seg: &str) -> String {
    if seg.starts_with('[') && seg.ends_with(']') {
        let inner = &seg[1..seg.len() - 1];
        let inner = inner.trim_start_matches("...");
        format!(":{inner}")
    } else {
        seg.to_string()
    }
}

fn is_generic_entry(trimmed: &str) -> bool {
    matches!(
        trimmed,
        "index.ts"
            | "index.js"
            | "main.ts"
            | "main.js"
            | "server.ts"
            | "server.js"
            | "app.ts"
            | "app.js"
            | "cli.ts"
            | "cli.js"
            | "middleware.ts"
            | "middleware.js"
            // Python: runnable modules and conventional app files. `manage.py`
            // is Django-gated above; these are ecosystem-generic.
            | "__main__.py"
            | "app.py"
            | "main.py"
            | "cli.py"
    ) || trimmed.ends_with("/__main__.py")
        || trimmed.ends_with("/app.py")
        || trimmed.ends_with("/main.py")
}

fn normalize_rel(s: &str) -> String {
    s.replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Remove `//` and `/* */` comments and trailing commas, preserving string
/// contents. tsconfig.json is JSONC in practice and serde_json is not.
pub fn strip_jsonc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' => match chars.peek() {
                Some('/') => {
                    for n in chars.by_ref() {
                        if n == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    let mut prev = '\0';
                    for n in chars.by_ref() {
                        if prev == '*' && n == '/' {
                            break;
                        }
                        prev = n;
                    }
                    out.push(' ');
                }
                _ => out.push(c),
            },
            _ => out.push(c),
        }
    }

    strip_trailing_commas(&out)
}

fn strip_trailing_commas(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut in_string = false;
    let mut escaped = false;

    for (i, &c) in chars.iter().enumerate() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            continue;
        }
        if c == ',' {
            // Look ahead past whitespace for a closing bracket.
            let next = chars[i + 1..].iter().find(|ch| !ch.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                continue;
            }
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_comments_and_trailing_commas() {
        let src = r#"{
            // line comment
            "compilerOptions": {
                /* block */
                "baseUrl": ".",
                "paths": { "@/*": ["src/*"], },
            },
        }"#;
        let v: serde_json::Value = serde_json::from_str(&strip_jsonc(src)).unwrap();
        assert_eq!(v["compilerOptions"]["baseUrl"], ".");
    }

    #[test]
    fn keeps_slashes_inside_strings() {
        let src = r#"{"url": "https://example.com/a", "note": "not // a comment"}"#;
        let v: serde_json::Value = serde_json::from_str(&strip_jsonc(src)).unwrap();
        assert_eq!(v["url"], "https://example.com/a");
        assert_eq!(v["note"], "not // a comment");
    }

    #[test]
    fn builds_next_app_router_paths() {
        assert_eq!(
            next_app_route("dashboard/(admin)/[id]/page.tsx"),
            "/dashboard/:id"
        );
        assert_eq!(next_app_route("page.tsx"), "/");
        assert_eq!(next_app_route("api/users/route.ts"), "/api/users");
    }

    #[test]
    fn builds_pages_router_paths() {
        assert_eq!(pages_route("api/users/[id].ts"), "/api/users/:id");
        assert_eq!(pages_route("index.tsx"), "/");
        assert_eq!(pages_route("blog/index.tsx"), "/blog");
    }

    #[test]
    fn normalizes_python_dep_names() {
        assert_eq!(normalize_py_dep("flask>=2.2.5"), "flask");
        assert_eq!(normalize_py_dep("djangorestframework==3.4.4"), "djangorestframework");
        assert_eq!(normalize_py_dep("PyJWT==1.4.2"), "pyjwt");
        assert_eq!(normalize_py_dep("name; python_version>'3.8'"), "name");
        assert_eq!(normalize_py_dep("sqlalchemy[asyncio]>=2.0"), "sqlalchemy");
    }

    #[test]
    fn parses_pyproject_name_and_deps() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("codearch-pyproject-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::File::create(dir.join("pyproject.toml")).unwrap();
        write!(
            f,
            "[project]\nname = \"Flask-SQLAlchemy\"\ndescription = \"Desc.\"\ndependencies = [\n\"flask>=2.2.5\",\n'sqlalchemy>=2.0.16',\n]\n"
        )
        .unwrap();
        let mut p = Profile::default();
        read_pyproject(&dir, &mut p);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(p.project_name.as_deref(), Some("Flask-SQLAlchemy"));
        assert_eq!(p.description.as_deref(), Some("Desc."));
        assert!(p.deps.contains("flask"));
        assert!(p.deps.contains("sqlalchemy"));
    }

    #[test]
    fn parses_poetry_deps_and_skips_python() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("codearch-poetry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::File::create(dir.join("pyproject.toml")).unwrap();
        write!(
            f,
            "[tool.poetry]\nname = \"shop\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\ndjango = \"^5.0\"\n"
        )
        .unwrap();
        let mut p = Profile::default();
        read_pyproject(&dir, &mut p);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(p.project_name.as_deref(), Some("shop"));
        assert!(p.deps.contains("django"));
        assert!(!p.deps.contains("python"));
    }

    #[test]
    fn parses_requirements_skipping_comments_and_options() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("codearch-reqs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::File::create(dir.join("requirements.txt")).unwrap();
        write!(
            f,
            "# web\ndjango==1.10.5\ndjangorestframework>=3.0  # api\n-r base.txt\nhttps://example.com/pkg.zip\n\nsix\n"
        )
        .unwrap();
        let mut p = Profile::default();
        read_requirements(&dir, &mut p);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(p.deps.contains("django"));
        assert!(p.deps.contains("djangorestframework"));
        assert!(p.deps.contains("six"));
        assert_eq!(p.deps.len(), 3);
    }

    fn test_inventory(rels: &[&str]) -> Inventory {
        use crate::types::{FileClass, FileRecord, Language};
        Inventory {
            root: std::path::PathBuf::from("."),
            files: rels
                .iter()
                .enumerate()
                .map(|(id, rel)| FileRecord {
                    id,
                    rel: (*rel).into(),
                    abs: std::path::PathBuf::from(rel),
                    language: Language::from_path(std::path::Path::new(rel))
                        .unwrap_or(Language::Ts),
                    bytes: 10,
                    loc: 1,
                    class: FileClass::Source,
                })
                .collect(),
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        }
    }

    #[test]
    fn python_runnable_modules_are_generic_entries() {
        assert!(is_generic_entry("pkg/__main__.py"));
        assert!(is_generic_entry("app.py"));
        assert!(is_generic_entry("service/main.py"));
        assert!(!is_generic_entry("pkg/models.py"));
    }

    #[test]
    fn django_entries_fire_only_under_detection() {
        let inv = test_inventory(&[
            "conduit/urls.py",
            "conduit/apps/articles/urls.py",
            "conduit/apps/articles/views.py",
            "manage.py",
        ]);
        let django = Profile {
            frameworks: vec!["Django".to_string()],
            ..Default::default()
        };
        let labels: Vec<String> = route_hints(&django, &inv)
            .iter()
            .map(|h| h.label.clone())
            .collect();
        assert!(labels.contains(&"urls conduit".to_string()));
        assert!(labels.contains(&"urls articles".to_string()));
        assert!(labels.contains(&"manage".to_string()));
        assert!(!labels.iter().any(|l| l.contains("views")));

        let plain = route_hints(&Profile::default(), &inv);
        assert!(!plain.iter().any(|h| h.label.starts_with("urls ")));
    }

    #[test]
    fn route_adjacent_files_are_entries_of_their_route() {        assert_eq!(next_app_kind("search/loading.tsx"), Some("loading"));
        assert_eq!(next_app_kind("product/[handle]/not-found.tsx"), Some("not-found"));
        assert_eq!(next_app_kind("[page]/opengraph-image.tsx"), Some("opengraph-image"));
        assert_eq!(next_app_kind("sitemap.ts"), Some("sitemap"));
        // Non-convention files still yield nothing.
        assert_eq!(next_app_kind("search/grid.tsx"), None);
    }

    fn test_inventory_at(root: std::path::PathBuf, rels: &[&str]) -> Inventory {
        use crate::types::{FileClass, FileRecord, Language};
        // `abs` joins the root (not the bare rel) so disk-reading helpers —
        // the manage.py settings scan — work on temp-dir trees.
        let files: Vec<FileRecord> = rels
            .iter()
            .enumerate()
            .map(|(id, rel)| FileRecord {
                id,
                rel: (*rel).into(),
                abs: root.join(rel),
                language: Language::from_path(std::path::Path::new(rel))
                    .unwrap_or(Language::Ts),
                bytes: 10,
                loc: 1,
                class: FileClass::Source,
            })
            .collect();
        Inventory {
            root,
            files,
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        }
    }

    fn write_tree(path: &std::path::Path, content: &str) {
        use std::io::Write;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(path).unwrap();
        write!(f, "{content}").unwrap();
    }

    #[test]
    fn nested_workspace_globs_expand_past_sixty_four_packages() {
        let dir = std::env::temp_dir().join(format!("codearch-nested-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(
            &dir.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*/*\n  - tools/**\n",
        );
        for i in 0..70 {
            write_tree(
                &dir.join(format!("packages/group{}/pkg{i}/package.json", i % 7)),
                &format!(r#"{{"name":"@acme/pkg{i}"}}"#),
            );
        }
        write_tree(&dir.join("packages/group0/package.json"), r#"{"name":"not-a-member"}"#);
        write_tree(&dir.join("tools/a/b/c/package.json"), r#"{"name":"@acme/deep"}"#);
        write_tree(&dir.join("tools/a/node_modules/x/package.json"), r#"{"name":"x"}"#);
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(p.package_dirs.len(), 71);
        assert!(p.package_dirs.contains(&"packages/group6/pkg69".to_string()));
        assert!(p.package_dirs.contains(&"tools/a/b/c".to_string()));
        assert!(!p.package_dirs.contains(&"packages/group0".to_string()));
        let names: Vec<&str> = p.mappings.workspace_packages.iter().map(|w| w.name.as_str()).collect();
        assert!(names.contains(&"@acme/pkg69") && names.contains(&"@acme/deep") && !names.contains(&"x"));
    }

    #[test]
    fn tsconfig_extends_chains_carry_paths_aliases() {
        let dir = std::env::temp_dir().join(format!("codearch-extends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(&dir.join("tsconfig.json"), r#"{ "extends": "./tsconfig.base", "files": [] }"#);
        write_tree(&dir.join("tsconfig.base.json"), r#"{ "extends": ["./config/paths.json"] }"#);
        write_tree(
            &dir.join("config/paths.json"),
            r#"{ "compilerOptions": { "paths": { "@app/*": ["../src/*"] } } }"#,
        );
        write_tree(&dir.join("tools/tsconfig/package.json"), r#"{"name":"@acme/tsconfig"}"#);
        write_tree(
            &dir.join("tools/tsconfig/base.json"),
            r#"{ "compilerOptions": { "baseUrl": "../..", "paths": { "@lib/*": ["libs/*"] } } }"#,
        );
        write_tree(
            &dir.join("node_modules/@ext/cfg/tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@ext/*": ["./ext/*"] } } }"#,
        );
        write_tree(&dir.join("apps/web/tsconfig.json"), r#"{ "extends": "@acme/tsconfig/base.json" }"#);
        write_tree(&dir.join("apps/api/tsconfig.json"), r#"{ "extends": "@ext/cfg" }"#);
        let local: HashMap<String, String> =
            [("@acme/tsconfig".to_string(), "tools/tsconfig".to_string())].into();
        let mut p = Profile::default();
        read_tsconfig(&dir, "", &local, &mut p);
        read_tsconfig(&dir, "apps/web", &local, &mut p);
        read_tsconfig(&dir, "apps/api", &local, &mut p);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(p.mappings.paths.contains(&("@app/*".to_string(), vec!["src/*".to_string()])));
        assert!(p.mappings.paths.contains(&("@lib/*".to_string(), vec!["libs/*".to_string()])));
        assert!(p.mappings.paths.contains(&(
            "@ext/*".to_string(),
            vec!["node_modules/@ext/cfg/ext/*".to_string()]
        )));
        let web = p.mappings.scopes.iter().find(|s| s.dir == "apps/web").unwrap();
        assert_eq!(web.paths, vec![("@lib/*".to_string(), vec!["libs/*".to_string()])]);
    }

    #[test]
    fn rebase_joins_and_normalizes() {
        assert_eq!(rebase("packages/web", "../shared/*"), "packages/shared/*");
        assert_eq!(rebase("packages/web", "."), "packages/web");
        assert_eq!(rebase("", "dist/index.js"), "dist/index.js");
        assert_eq!(rebase("pkg", "./main.js"), "pkg/main.js");
    }

    #[test]
    fn standalone_app_tsconfig_base_url_is_read_without_becoming_a_package() {
        let dir = std::env::temp_dir().join(format!("codearch-nested-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(&dir.join("pyproject.toml"), "[project]
name = \"backend\"
");
        write_tree(&dir.join("src-ui/package.json"), r#"{"name":"ui"}"#);
        write_tree(&dir.join("src-ui/tsconfig.json"), r#"{"compilerOptions":{"baseUrl":"./"}}"#);
        write_tree(&dir.join("node_modules/x/tsconfig.json"), r#"{"compilerOptions":{"baseUrl":"."}}"#);
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(p.package_dirs.is_empty());
        assert_eq!(p.mappings.extra_base_urls, vec!["src-ui".to_string()]);
    }

    #[test]
    fn workspace_packages_are_named_with_their_entries() {
        let dir = std::env::temp_dir().join(format!("codearch-ws-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(&dir.join("package.json"), r#"{"name":"mono","workspaces":["packages/*"]}"#);
        write_tree(
            &dir.join("packages/ui/package.json"),
            r#"{"name":"@acme/ui","main":"./dist/index.js","exports":{".":{"types":"./x.d.ts","import":"./src/index.ts"}}}"#,
        );
        write_tree(&dir.join("packages/core/package.json"), r#"{"name":"core","exports":"./lib/core.js"}"#);
        write_tree(&dir.join("packages/py/pyproject.toml"), "[project]\nname = \"py\"\n");
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        let got: Vec<(&str, &str, Vec<&str>)> = p
            .mappings
            .workspace_packages
            .iter()
            .map(|w| (w.name.as_str(), w.dir.as_str(), w.entries.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("core", "packages/core", vec!["packages/core/lib/core.js"]),
                ("@acme/ui", "packages/ui", vec!["packages/ui/src/index.ts", "packages/ui/dist/index.js"]),
            ]
        );
    }

    #[test]
    fn package_json_reads_export_subpaths_and_imports() {
        let dir = std::env::temp_dir().join(format!("codearch-exports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(
            &dir.join("package.json"),
            r##"{"name":"mono","workspaces":["packages/*"],"imports":{"#root":"./src/root.ts"}}"##,
        );
        write_tree(
            &dir.join("packages/pkg/package.json"),
            r##"{"name":"pkg","exports":{".":"./src/index.ts","./util":"./src/util.ts","./remote":{"types":"./lib/remote.d.ts","default":"./lib/remote.js"},"./*":"./src/*.ts"},"imports":{"#util":"./src/util.ts","#nested":{"import":{"default":"./src/x.ts"}}}}"##,
        );
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            p.mappings.root_imports,
            vec![("#root".to_string(), vec!["src/root.ts".to_string()])]
        );
        let pkg = p.mappings.workspace_packages.iter().find(|w| w.name == "pkg").unwrap();
        assert_eq!(
            pkg.subpaths,
            vec![
                ("./*".to_string(), vec!["packages/pkg/src/*.ts".to_string()]),
                ("./remote".to_string(), vec!["packages/pkg/lib/remote.js".to_string()]),
                ("./util".to_string(), vec!["packages/pkg/src/util.ts".to_string()]),
            ]
        );
        assert_eq!(
            pkg.imports,
            vec![
                ("#nested".to_string(), Vec::<String>::new()),
                ("#util".to_string(), vec!["packages/pkg/src/util.ts".to_string()]),
            ]
        );
        assert_eq!(pkg.entries, vec!["packages/pkg/src/index.ts".to_string()]);
    }

    #[test]
    fn workspaces_merge_package_manifests() {
        let dir = std::env::temp_dir().join(format!("codearch-mono-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(
            &dir.join("package.json"),
            r#"{"name":"mono","private":true,"workspaces":["packages/*"]}"#,
        );
        write_tree(
            &dir.join("packages/web/package.json"),
            r#"{"name":"web","dependencies":{"react":"18.0.0"}}"#,
        );
        write_tree(
            &dir.join("packages/web/tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@shared/*":["../shared/*"]}}}"#,
        );
        write_tree(
            &dir.join("packages/api/pyproject.toml"),
            "[project]\nname = \"api\"\ndependencies = [\"flask\"]\n",
        );
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            p.package_dirs,
            vec!["packages/api".to_string(), "packages/web".to_string()]
        );
        assert!(p.frameworks.contains(&"React".to_string()));
        assert!(p.frameworks.contains(&"Flask".to_string()));
        assert!(p.mappings.paths.contains(&(
            "@shared/*".to_string(),
            vec!["packages/shared/*".to_string()]
        )));
        assert!(p.mappings.extra_base_urls.contains(&"packages/web".to_string()));
        assert_eq!(p.project_name.as_deref(), Some("mono"));
    }

    #[test]
    fn pnpm_workspaces_discover_packages() {
        let dir =
            std::env::temp_dir().join(format!("codearch-pnpm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(&dir.join("pnpm-workspace.yaml"), "packages:\n  - 'apps/*'\n");
        write_tree(
            &dir.join("apps/blog/package.json"),
            r#"{"name":"blog","dependencies":{"next":"14.0.0"}}"#,
        );
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(p.package_dirs, vec!["apps/blog".to_string()]);
        assert!(p.frameworks.contains(&"Next.js".to_string()));
    }

    #[test]
    fn stale_glob_invents_no_packages() {
        let dir =
            std::env::temp_dir().join(format!("codearch-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(
            &dir.join("package.json"),
            r#"{"name":"mono","private":true,"workspaces":["packages/*"]}"#,
        );
        write_tree(&dir.join("packages/empty/README.md"), "nothing to read here\n");
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(p.package_dirs.is_empty());
        assert!(p.frameworks.is_empty());
    }

    fn scoped_profile() -> (Profile, Inventory) {
        // Global is the union, scopes disagree: the web package is Next.js,
        // the api package is Flask, and neither lends its rules across.
        let profile = Profile {
            frameworks: vec!["Next.js".to_string(), "Flask".to_string()],
            package_dirs: vec!["packages/api".to_string(), "packages/web".to_string()],
            package_frameworks: vec![
                ("packages/api".to_string(), vec!["Flask".to_string()]),
                ("packages/web".to_string(), vec!["Next.js".to_string()]),
            ],
            ..Default::default()
        };
        let inv = test_inventory_at(
            std::path::PathBuf::from("."),
            &[
                "packages/web/app/page.tsx",
                "packages/api/app/page.tsx",
                "packages/api/app.py",
            ],
        );
        (profile, inv)
    }

    #[test]
    fn next_routes_fire_only_in_the_next_package() {
        let (profile, inv) = scoped_profile();
        let labels: Vec<String> = route_hints(&profile, &inv)
            .iter()
            .map(|h| h.label.clone())
            .collect();
        assert!(labels.contains(&"page /".to_string()));
        // The Flask package's identically-shaped path stays quiet, and its
        // runnable module is still an entry by the scope-agnostic rule.
        assert_eq!(labels.iter().filter(|l| l.starts_with("page ")).count(), 1);
        assert!(labels.contains(&"entry: packages/api/app.py".to_string()));
    }

    #[test]
    fn django_gate_is_per_scope() {
        let profile = Profile {
            frameworks: vec!["Django".to_string()],
            package_dirs: vec!["blog".to_string(), "shop".to_string()],
            package_frameworks: vec![
                ("blog".to_string(), Vec::new()),
                ("shop".to_string(), vec!["Django".to_string()]),
            ],
            ..Default::default()
        };
        let inv = test_inventory_at(
            std::path::PathBuf::from("."),
            &["shop/urls.py", "blog/urls.py"],
        );
        let labels: Vec<String> = route_hints(&profile, &inv)
            .iter()
            .map(|h| h.label.clone())
            .collect();
        assert!(labels.contains(&"urls shop".to_string()));
        assert!(!labels.iter().any(|l| l == "urls blog"));
    }

    #[test]
    fn detect_records_per_package_frameworks() {
        let dir =
            std::env::temp_dir().join(format!("codearch-scopes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(
            &dir.join("package.json"),
            r#"{"name":"mono","private":true,"workspaces":["packages/*"]}"#,
        );
        write_tree(
            &dir.join("packages/shop/package.json"),
            r#"{"name":"shop","dependencies":{"next":"14.0.0"}}"#,
        );
        write_tree(
            &dir.join("packages/api/pyproject.toml"),
            "[project]\nname = \"api\"\ndependencies = [\"django\"]\n",
        );
        let p = detect(&test_inventory_at(dir.clone(), &[]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            p.package_frameworks,
            vec![
                ("packages/api".to_string(), vec!["Django".to_string()]),
                ("packages/shop".to_string(), vec!["Next.js".to_string()]),
            ]
        );
    }

    #[test]
    fn manage_py_scoped_to_its_package() {
        let dir =
            std::env::temp_dir().join(format!("codearch-manage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_tree(
            &dir.join("package.json"),
            r#"{"name":"mono","private":true,"workspaces":["packages/*"]}"#,
        );
        write_tree(&dir.join("packages/shop/package.json"), r#"{"name":"shop"}"#);
        write_tree(
            &dir.join("packages/api/manage.py"),
            "import os\nos.environ.setdefault('DJANGO_SETTINGS_MODULE', 'api.settings')\n",
        );
        write_tree(&dir.join("packages/api/pyproject.toml"), "[project]\nname = \"api\"\n");
        let p = detect(&test_inventory_at(dir.clone(), &["packages/api/manage.py"]));
        let _ = std::fs::remove_dir_all(&dir);
        let fw = |d: &str| {
            p.package_frameworks
                .iter()
                .find(|(x, _)| x == d)
                .map(|(_, f)| f.clone())
                .unwrap_or_default()
        };
        assert!(fw("packages/api").contains(&"Django".to_string()));
        assert!(!fw("packages/shop").contains(&"Django".to_string()));
    }
}
