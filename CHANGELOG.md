# Changelog

## v0.5.0

### New

- **API mismatches:** `codearch api-mismatches` and the `api_mismatches` MCP tool list frontend HTTP calls with no matching backend route, including calls with the wrong method. They also list routes with no caller found. Calls that another server or router may answer are listed separately as not checked.
- **Broken imports:** `codearch broken-imports` and the `broken_imports` MCP tool list first-party imports that point at missing files. Imports of deleted Python modules are found through git. Use `--base <ref>` if the deletion is already committed.
- **Package importers:** `importers` accepts the name of a third-party package in JavaScript, TypeScript, Python, Go and Rust.
- **Baseline for `check`:** `codearch check --update-baseline` accepts the current violations and import cycles. Later runs report and fail on new problems only.

### Improved

- `impact --diff` now reports what still uses deleted and renamed files, and callers of deleted routes. Before, it answered that nothing was affected.
- `impact --diff` works when `--repo` is a subfolder of the git repository.
- `route_callers` finds calls that start with a base URL variable, such as `${API}/api/users`, and calls below Django REST Framework routers and catch-all routes.
- Many more route declarations are read: prefixes with parameters, optional parameters, Django `re_path` groups, wrapped Express handlers, `app.route()`, Fastify and Hono route objects, Flask `add_url_rule`, gorilla `PathPrefix` handlers, and Nuxt and SvelteKit file routes.
- `callers --path` works in Git Bash on Windows, which rewrites paths that start with a slash.

### Fixed

- `impact` refuses a `base` that starts with a dash. Before, a value such as `--output=<file>` made git overwrite that file.

### When you upgrade

- Existing indexes rebuild once, because the cache format changed.
- Route paths in `routes.md` can change. Prefixes keep their parameters, so `api/articles/favorite` is now `api/articles/*/favorite`.
- `broken-imports` and `api-mismatches` exit with code 1 when they find a problem.
