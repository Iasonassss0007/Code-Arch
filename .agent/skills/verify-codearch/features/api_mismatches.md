# Feature: `api_mismatches` / `api-mismatches`

- **User-POV path:** Agent renames a route or edits an API call and asks "do the frontend and backend still agree?"
- **How to drive:**
  - MCP: `tools/call` `api_mismatches` with `{}`.
  - CLI: `codearch api-mismatches [--limit N] --refresh --json`.
- **Observable end state:**
  - `calls_without_route`: `{file, line, method, path}`, plus `accepts` when the path exists but not for that HTTP method.
  - `routes_without_caller`: `{view, file, routes}`.
  - `unchecked_calls`: calls with no route whose URL starts with a variable that may point to another server.
  - CLI exits 1 when a call has no route, 0 otherwise. Routes without a caller do not change the exit code.
- **Gotchas:**
  - Only direct HTTP calls are read (`fetch`, `axios`, `http.get`, generated SDKs). Calls through a custom wrapper function are not reported.
  - Calls to other hosts, static files, and test files are skipped.
  - Django REST Framework routers and catch-all routes accept any longer path, so a wrong path below them is not reported.
