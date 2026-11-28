//! `codearch setup`: register `codearch mcp` in installed coding-agent configs.
//!
//! Job    Detect installed MCP-capable coding agents (Claude Code, Cursor,
//!        Windsurf, Claude Desktop, Antigravity) and add (or remove) the
//!        `codearch` entry under `mcpServers` without touching other servers.
//! In     Target client selection, command mode (`codearch` vs `npx`), dry-run
//!        and remove flags, plus host home/app-data directories.
//! Out    Per-client status (`Updated`, `AlreadyConfigured`, `Removed`, ...).
//! Fails  Invalid or non-object JSON in an existing config file is refused
//!        rather than overwritten.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub const SERVER_KEY: &str = "codearch";
pub const NPM_PACKAGE: &str = "@iasonas/codearch";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    ClaudeCode,
    Cursor,
    Windsurf,
    ClaudeDesktop,
    Antigravity,
}

impl Client {
    pub const ALL: &'static [Client] = &[
        Client::ClaudeCode,
        Client::Cursor,
        Client::Windsurf,
        Client::ClaudeDesktop,
        Client::Antigravity,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Client::ClaudeCode => "claude-code",
            Client::Cursor => "cursor",
            Client::Windsurf => "windsurf",
            Client::ClaudeDesktop => "claude-desktop",
            Client::Antigravity => "antigravity",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Client::ClaudeCode => "Claude Code",
            Client::Cursor => "Cursor",
            Client::Windsurf => "Windsurf",
            Client::ClaudeDesktop => "Claude Desktop",
            Client::Antigravity => "Antigravity",
        }
    }

    pub fn parse(s: &str) -> Option<Client> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" => Some(Client::ClaudeCode),
            "cursor" => Some(Client::Cursor),
            "windsurf" => Some(Client::Windsurf),
            "claude-desktop" | "claudedesktop" => Some(Client::ClaudeDesktop),
            "antigravity" | "agy" => Some(Client::Antigravity),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerCommand {
    Binary,
    Npx,
}

impl ServerCommand {
    /// Use `npx -y @iasonas/codearch mcp` when invoked through an ephemeral
    /// npx cache binary; otherwise use `codearch mcp` directly.
    pub fn detect() -> ServerCommand {
        let exe = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if exe.contains("_npx") || exe.contains("npm-cache") {
            ServerCommand::Npx
        } else {
            ServerCommand::Binary
        }
    }

    pub fn entry(self) -> Value {
        match self {
            ServerCommand::Binary => json!({
                "command": "codearch",
                "args": ["mcp"],
            }),
            ServerCommand::Npx => json!({
                "command": "npx",
                "args": ["-y", NPM_PACKAGE, "mcp"],
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostDirs {
    pub home: PathBuf,
    pub appdata: Option<PathBuf>,
}

impl HostDirs {
    pub fn current() -> Result<HostDirs, String> {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .ok_or_else(|| "cannot determine home directory (HOME / USERPROFILE not set)".to_string())?;
        let appdata = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Ok(HostDirs { home, appdata })
    }
}

pub fn config_path(client: Client, dirs: &HostDirs) -> PathBuf {
    match client {
        Client::ClaudeCode => dirs.home.join(".claude.json"),
        Client::Cursor => dirs.home.join(".cursor").join("mcp.json"),
        Client::Windsurf => dirs.home.join(".codeium").join("windsurf").join("mcp_config.json"),
        Client::ClaudeDesktop => {
            if let Some(appdata) = &dirs.appdata {
                appdata.join("Claude").join("claude_desktop_config.json")
            } else if cfg!(target_os = "macos") {
                dirs.home
                    .join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json")
            } else {
                dirs.home.join(".config").join("Claude").join("claude_desktop_config.json")
            }
        }
        Client::Antigravity => dirs.home.join(".gemini").join("antigravity").join("mcp_config.json"),
    }
}

/// True when the client looks installed on this machine (its config file or
/// parent app directory already exists).
pub fn is_detected(client: Client, dirs: &HostDirs) -> bool {
    let path = config_path(client, dirs);
    if path.is_file() {
        return true;
    }
    match client {
        Client::ClaudeCode => dirs.home.join(".claude").is_dir(),
        _ => path.parent().is_some_and(Path::is_dir),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Configured,
    AlreadyConfigured,
    Removed,
    NotConfigured,
    WouldConfigure,
    WouldRemove,
}

#[derive(Debug, Clone)]
pub struct ClientResult {
    pub client: Client,
    pub path: PathBuf,
    pub outcome: Result<Outcome, String>,
}

pub struct SetupOptions {
    pub clients: Vec<Client>,
    pub command: ServerCommand,
    pub remove: bool,
    pub dry_run: bool,
}

pub fn run(dirs: &HostDirs, opts: &SetupOptions) -> Vec<ClientResult> {
    let targets: Vec<Client> = if opts.clients.is_empty() {
        Client::ALL
            .iter()
            .copied()
            .filter(|&c| is_detected(c, dirs))
            .collect()
    } else {
        opts.clients.clone()
    };

    targets
        .into_iter()
        .map(|client| {
            let path = config_path(client, dirs);
            let outcome = if opts.remove {
                apply_remove(&path, opts.dry_run)
            } else {
                apply_install(&path, &opts.command.entry(), opts.dry_run)
            };
            ClientResult {
                client,
                path,
                outcome,
            }
        })
        .collect()
}

fn apply_install(path: &Path, entry: &Value, dry_run: bool) -> Result<Outcome, String> {
    let existing = read_optional(path)?;
    let (merged, changed) = merge_server(existing.as_deref(), entry)?;
    if !changed {
        return Ok(Outcome::AlreadyConfigured);
    }
    if dry_run {
        return Ok(Outcome::WouldConfigure);
    }
    write_atomic(path, &merged)?;
    Ok(Outcome::Configured)
}

fn apply_remove(path: &Path, dry_run: bool) -> Result<Outcome, String> {
    let Some(existing) = read_optional(path)? else {
        return Ok(Outcome::NotConfigured);
    };
    let (updated, changed) = remove_server(&existing)?;
    if !changed {
        return Ok(Outcome::NotConfigured);
    }
    if dry_run {
        return Ok(Outcome::WouldRemove);
    }
    write_atomic(path, &updated)?;
    Ok(Outcome::Removed)
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, content).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn merge_server(existing: Option<&str>, entry: &Value) -> Result<(String, bool), String> {
    let mut root: Map<String, Value> = match existing {
        None => Map::new(),
        Some(text) if text.trim().is_empty() => Map::new(),
        Some(text) => serde_json::from_str::<Value>(text)
            .map_err(|e| format!("invalid JSON: {e}"))?
            .as_object()
            .cloned()
            .ok_or_else(|| "config root must be a JSON object".to_string())?,
    };

    let servers = match root.get_mut("mcpServers") {
        Some(Value::Object(map)) => map,
        Some(_) => return Err("'mcpServers' must be a JSON object".to_string()),
        None => {
            root.insert("mcpServers".to_string(), Value::Object(Map::new()));
            root.get_mut("mcpServers")
                .and_then(Value::as_object_mut)
                .expect("inserted")
        }
    };

    if servers.get(SERVER_KEY) == Some(entry) {
        return Ok((String::new(), false));
    }
    servers.insert(SERVER_KEY.to_string(), entry.clone());
    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("cannot serialize JSON: {e}"))?;
    rendered.push('\n');
    Ok((rendered, true))
}

pub fn remove_server(existing: &str) -> Result<(String, bool), String> {
    if existing.trim().is_empty() {
        return Ok((String::new(), false));
    }
    let mut root = serde_json::from_str::<Value>(existing)
        .map_err(|e| format!("invalid JSON: {e}"))?
        .as_object()
        .cloned()
        .ok_or_else(|| "config root must be a JSON object".to_string())?;

    let Some(servers) = root.get_mut("mcpServers") else {
        return Ok((String::new(), false));
    };
    let Some(map) = servers.as_object_mut() else {
        return Err("'mcpServers' must be a JSON object".to_string());
    };
    if map.remove(SERVER_KEY).is_none() {
        return Ok((String::new(), false));
    }
    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("cannot serialize JSON: {e}"))?;
    rendered.push('\n');
    Ok((rendered, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dirs(name: &str) -> (PathBuf, HostDirs) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("codearch-setup-{}-{name}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let appdata = root.join("appdata");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&appdata).unwrap();
        (
            root,
            HostDirs {
                home,
                appdata: Some(appdata),
            },
        )
    }

    #[test]
    fn merge_preserves_existing_servers_and_is_idempotent() {
        let existing = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": { "command": "other-mcp" }
  }
}"#;
        let entry = ServerCommand::Npx.entry();
        let (once, changed) = merge_server(Some(existing), &entry).unwrap();
        assert!(changed);
        let parsed: Value = serde_json::from_str(&once).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(parsed["mcpServers"]["codearch"], entry);

        let (_, changed_again) = merge_server(Some(&once), &entry).unwrap();
        assert!(!changed_again);
    }

    #[test]
    fn merge_refuses_corrupt_or_non_object_json() {
        assert!(merge_server(Some("not json"), &ServerCommand::Binary.entry()).is_err());
        assert!(merge_server(Some("[]"), &ServerCommand::Binary.entry()).is_err());
        assert!(merge_server(Some(r#"{"mcpServers": []}"#), &ServerCommand::Binary.entry()).is_err());
    }

    #[test]
    fn run_detects_installed_clients_configures_and_removes_cleanly() {
        let (root, dirs) = temp_dirs("detect");
        std::fs::create_dir_all(dirs.home.join(".cursor")).unwrap();
        std::fs::create_dir_all(dirs.home.join(".claude")).unwrap();

        let opts = SetupOptions {
            clients: Vec::new(),
            command: ServerCommand::Npx,
            remove: false,
            dry_run: false,
        };
        let results = run(&dirs, &opts);
        let ids: Vec<&str> = results.iter().map(|r| r.client.id()).collect();
        assert_eq!(ids, vec!["claude-code", "cursor"]);
        assert!(results.iter().all(|r| r.outcome == Ok(Outcome::Configured)));

        let again = run(&dirs, &opts);
        assert!(again.iter().all(|r| r.outcome == Ok(Outcome::AlreadyConfigured)));

        let removed = run(
            &dirs,
            &SetupOptions {
                remove: true,
                ..opts
            },
        );
        assert!(removed.iter().all(|r| r.outcome == Ok(Outcome::Removed)));
        let cursor_cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(config_path(Client::Cursor, &dirs)).unwrap())
                .unwrap();
        assert!(cursor_cfg["mcpServers"].get("codearch").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dry_run_does_not_write_files() {
        let (root, dirs) = temp_dirs("dry");
        let results = run(
            &dirs,
            &SetupOptions {
                clients: vec![Client::Cursor],
                command: ServerCommand::Binary,
                remove: false,
                dry_run: true,
            },
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome, Ok(Outcome::WouldConfigure));
        assert!(!config_path(Client::Cursor, &dirs).exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
