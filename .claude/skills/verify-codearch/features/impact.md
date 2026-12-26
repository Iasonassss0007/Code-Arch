# Feature: `impact`

- **User-POV path:** Agent changes one or more files (or has uncommitted git changes) and asks "what source files, cross-language routes, and tests are affected?"
- **How to drive:**
  - MCP: `tools/call` `impact` with `{"paths": ["backend/app/api/routes/items.py"]}`, `{"tests_only": true}`, or `{}` (defaults to `git diff`).
  - CLI: `codearch impact [files... | --diff [--base <ref>]] [--tests-only] [--limit N] --refresh --json`.
- **Observable end state:**
  - Returns `changed`, `affected_source`, `affected_tests`, and `affected_routes` (bridging backend routes to frontend callers and their transitive importers/tests).
  - With `tests_only: true`, CLI stdout emits one test path per line (clean for piping to a test runner).
  - Deleted files and the old names of renamed files still report the importers that point at them.
  - Source paths found neither on disk nor in git are listed in `not_analyzed`; with no other result the call is an error (CLI exit 1).
- **Gotchas:**
  - Default `git diff` mode requires a git repository with at least one commit; in scratch tests always run `git init && git commit`.
  - `paths` and `base` are mutually exclusive.
