# Feature: `setup` & `agents`

- **User-POV path:** User or agent configures MCP clients (`codearch setup`) or merges the codearch usage block into `AGENTS.md` / `CLAUDE.md` (`codearch agents --write`).
- **How to drive:**
  - CLI: `codearch agents --repo <dir> --write <file>` (run twice to verify idempotency on both CRLF and LF files).
  - CLI: `codearch setup --dry-run` or `codearch setup` with isolated `HOME`/`APPDATA` in tests.
- **Observable end state:**
  - `codearch agents --write` wraps its block in `<!-- codearch:start -->` ... `<!-- codearch:end -->`, preserves existing CRLF or LF line endings without introducing bare LF into CRLF files, leaves surrounding user text untouched, and is byte-for-byte idempotent on repeat runs.
  - Malformed/unpaired markers are refused with a non-zero exit code instead of corrupting the file.
- **Gotchas:**
  - Never run `codearch setup` without an isolated temp home directory during verification, or you will mutate the host machine's real IDE configs.
