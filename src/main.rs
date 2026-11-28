//! `codearch` — the CLI.
//!
//! The whole intended experience is one command:
//!
//! ```text
//! $ codearch .
//! ```

use anyhow::Result;
use clap::{Parser, Subcommand};
use codearch::{query, Options, DEFAULT_BUDGET, DEFAULT_MAX_DOMAINS};
use std::path::PathBuf;

const REFRESH_HELP: &str =
    "Rebuild the index first when the code changed since it was built, or when that is unknown.";

#[derive(Parser)]
#[command(
    name = "codearch",
    about = "Analyze a repository locally and write a compact map for coding agents",
    version,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Repository root to analyze.
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Also build the CODEBASE.md overview and index.json. Without it, only
    /// the lookup indexes are written.
    #[arg(long)]
    map: bool,

    /// Where to write the map (default: <repo>/CODEBASE.md).
    #[arg(short, long, requires = "map")]
    out: Option<PathBuf>,

    /// Hard token budget for the generated map.
    #[arg(short, long, default_value_t = DEFAULT_BUDGET, requires = "map")]
    budget: usize,

    /// Maximum number of top-level domains.
    #[arg(long, default_value_t = DEFAULT_MAX_DOMAINS, requires = "map")]
    max_domains: usize,

    /// Clustering seed. Changing it reshuffles tie-breaks, nothing else.
    #[arg(long, default_value_t = 0x5EED, requires = "map")]
    seed: u64,

    /// Skip writing .codearch/index.json.
    #[arg(long, requires = "map")]
    no_index: bool,

    /// Ignore git history: no co-change edges, no churn term.
    #[arg(long, requires = "map")]
    no_git: bool,

    /// Where the indexes (and index.json) are written (default: <repo>/.codearch).
    #[arg(long)]
    codearch_dir: Option<PathBuf>,

    /// List unresolved import specifiers after the resolution summary.
    #[arg(long)]
    unresolved: bool,

    /// Look up the index instead of analyzing: `importers` serves the
    /// reverse import index, `callers` the route index. A directory
    /// literally named `importers` or `callers` still analyzes as
    /// `codearch ./importers`.
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Every file importing FILE, directly (depth 1) or transitively.
    Importers {
        /// File to look up, as the agent has it (`src/a.ts`, `./src/a.ts`,
        /// `src\a.ts`, or an absolute path inside the repo).
        file: String,
        /// Deepest hop to report (default: no limit).
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        depth: Option<u64>,
        /// Emit one JSON object instead of `depth  path` lines.
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        /// Repository root (default: `.`).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Where imports.md is read from (default: <repo>/.codearch).
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Files that FILE imports, as repo-relative paths.
    Deps {
        /// File to look up, as the agent has it (`src/a.ts`, `./src/a.ts`,
        /// `src\a.ts`, or an absolute path inside the repo).
        file: String,
        /// Emit one JSON object instead of one path per line.
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        /// Repository root (default: `.`).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Where imports.md is read from (default: <repo>/.codearch).
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Frontend files calling a backend view, from the route index.
    Callers {
        /// View name, e.g. `TagViewSet`.
        #[arg(required_unless_present = "path")]
        view: Option<String>,
        /// Route string to look up instead of a view name (`tags` or `/tags/`).
        #[arg(long, conflicts_with = "view")]
        path: Option<String>,
        /// Emit one JSON object instead of text blocks.
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        /// Repository root (default: `.`).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Where routes.md is read from (default: <repo>/.codearch).
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Serve code-graph lookups as MCP tools over stdio (auto-refreshes by default).
    Mcp {
        /// Rebuild a stale or missing index automatically before answering (now the default).
        #[arg(long, conflicts_with = "no_refresh")]
        refresh: bool,
        /// Do not auto-build or rebuild indexes; read existing index files only.
        #[arg(long, conflicts_with = "refresh")]
        no_refresh: bool,
        /// Pin a single repository root instead of resolving per call.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Where the index files are read/written (default: <repo>/.codearch if present, else user cache dir).
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Configure installed coding agents (Claude Code, Cursor, Windsurf, Claude Desktop, Antigravity) to use codearch over MCP.
    Setup {
        /// Target specific client(s) instead of auto-detecting (claude-code, cursor, windsurf, claude-desktop, antigravity).
        #[arg(long = "client")]
        clients: Vec<String>,
        /// Register `npx -y @iasonas/codearch mcp` instead of `codearch mcp`.
        #[arg(long)]
        npx: bool,
        /// Remove codearch from agent MCP configs instead of adding it.
        #[arg(long)]
        remove: bool,
        /// Show which config files would change without writing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print the block that tells agents these lookups exist, or merge it
    /// into a file they read (e.g. AGENTS.md) with --write.
    Agents {
        /// File to create or update, relative to --repo. Only the
        /// codearch-marked block is replaced; other content is kept.
        #[arg(long)]
        write: Option<PathBuf>,
        /// Repository root (default: `.`).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Where the index files are read from (default: <repo>/.codearch).
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(command) = &cli.command {
        std::process::exit(run_query(command));
    }

    let opts = Options {
        root: cli.path,
        out: cli.out,
        budget: cli.budget,
        max_domains: cli.max_domains,
        seed: cli.seed,
        write_index: !cli.no_index,
        no_git: cli.no_git,
        codearch_dir: cli.codearch_dir,
        map: cli.map,
        unresolved: cli.unresolved,
    };

    println!("Analyzing repository...");
    let report = codearch::run(&opts)?;

    if !report.map {
        print_index_report(&report, &opts);
        return Ok(());
    }

    println!();
    println!("Source files:        {}", report.files);
    println!("Lines:               {}", report.loc);
    println!(
        "Est. source context: {} tokens",
        report.source_tokens_estimate
    );
    print_resolution(&report);
    print_unresolved(&report, opts.unresolved);
    println!(
        "Git co-change:       {}",
        if report.commits_read == 0 {
            "none (no usable history)".to_string()
        } else {
            format!(
                "{} pairs from {} commits",
                report.cochange_pairs, report.commits_read
            )
        }
    );
    println!("Domains:             {}", report.domains);
    if report.split {
        println!("Split:               root routes to domain files");
    }
    if report.contracts > 0 {
        println!(
            "API contracts:       {} URL, {} symbol shapes",
            report.url_contracts, report.semantic_contracts
        );
    }
    println!(
        "Flows:               {}",
        if report.flows_dropped {
            format!("{} computed, dropped over budget", report.flows)
        } else {
            format!("{}", report.flows)
        }
    );
    println!(
        "Confidence:          {:.2}{}",
        report.confidence,
        if report.low_confidence_domains > 0 {
            format!(" ({} low-confidence domains)", report.low_confidence_domains)
        } else {
            String::new()
        }
    );
    println!();
    println!("Generated:");
    if let Some(p) = &report.out_path {
        println!("  {}", p.display());
    }
    if let Some(p) = &report.index_path {
        println!("  {}", p.display());
    }
    println!("  {}", report.imports_path.display());
    if let Some(p) = &report.routes_path {
        println!("  {} ({} views with frontend callers)", p.display(), report.route_views);
    }
    println!();
    println!("Generated context:   {} tokens", report.map_tokens);
    println!(
        "Import index:        {} imports, {} tokens, read on demand",
        report.import_edges, report.imports_tokens
    );

    if report.used_directory_fallback {
        println!();
        println!(
            "Note: no import edges were resolved, so domains fall back to \
directory structure. Treat the grouping as layout, not architecture."
        );
    }
    if report.over_domain_cap {
        println!();
        println!(
            "Note: {} domains exceeds the cap of {}. The remaining groups share no \
imports, so merging them further would assert a relationship the code does not have.",
            report.domains, opts.max_domains
        );
    }
    if report.truncated {
        println!();
        println!("Note: the file list per domain was shortened to fit the token budget.");
    }

    Ok(())
}

fn print_unresolved(report: &codearch::RunReport, show: bool) {
    if !show || report.unresolved_pairs.is_empty() {
        return;
    }
    println!();
    println!("Unresolved:");
    for (path, spec) in &report.unresolved_pairs {
        println!("  {path}: {spec}");
    }
}

fn print_resolution(report: &codearch::RunReport) {
    println!(
        "Import resolution:   {:.0}% of first-party imports{}",
        report.resolution_rate * 100.0,
        if report.unresolved > 0 {
            format!(" ({} unresolved)", report.unresolved)
        } else {
            String::new()
        }
    );
    println!(
        "Not counted:         {} external, {} asset, {} into excluded files",
        report.external_refs, report.asset_refs, report.excluded_refs
    );
}

/// The default run's summary: what the lookups can see, and what to do next.
fn print_index_report(report: &codearch::RunReport, opts: &Options) {
    println!();
    println!("Source files:        {}", report.files);
    print_resolution(report);
    print_unresolved(report, opts.unresolved);
    println!("Import index:        {} imports", report.import_edges);
    println!(
        "Route callers:       {}",
        if report.route_views > 0 {
            format!("{} backend views with frontend callers", report.route_views)
        } else {
            "none found".to_string()
        }
    );
    println!();
    println!("Wrote:");
    println!("  {}", report.imports_path.display());
    if let Some(p) = &report.routes_path {
        println!("  {}", p.display());
    }
    println!();
    println!("Next:");
    println!("  codearch importers <file>             who depends on a file");
    if report.routes_path.is_some() {
        println!("  codearch callers <View>               which frontend files call a backend view");
    }
    println!("  codearch agents --write AGENTS.md     tell your agents about these lookups");
    println!("  codearch --map                        also write the CODEBASE.md overview");

    // An older run's map is left alone, but it no longer tracks the code.
    let root = opts.root.canonicalize().unwrap_or_else(|_| opts.root.clone());
    let old_map = root.join("CODEBASE.md");
    let generated = std::fs::read_to_string(&old_map)
        .map(|t| t.starts_with("# Codebase Map") && t.contains("Generated by Code Arch"))
        .unwrap_or(false);
    if generated {
        println!();
        println!(
            "Note: CODEBASE.md is from an earlier run and is no longer updated; re-run with \
--map to refresh it, or delete it."
        );
    }
}

/// Answer one index lookup. Returns the process exit code: 0 for answers
/// and clean misses, 2 for a missing index, an out-of-repo path, or bad
/// arguments. `--refresh` rebuilds and writes the index when it is stale
/// or unknown.
fn run_query(command: &Commands) -> i32 {
    match command {
        Commands::Importers {
            file,
            depth,
            json,
            refresh,
            repo,
            codearch_dir,
        } => {
            let repo = repo.clone().unwrap_or_else(|| PathBuf::from("."));
            let dir = codearch_dir.clone().unwrap_or_else(|| repo.join(".codearch"));
            let target = match query::normalize_target(&repo, file) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let fresh = codearch::freshness::resolve(&repo, &dir, *refresh);
            let text = match query::index_text(&dir, "imports.md", &repo.display().to_string()) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    eprintln!("{}", fresh.summary_line());
                    return 2;
                }
            };
            let index = query::parse_imports(&text);
            let analyzed = query::analyzed_paths(&dir);
            let hits = query::importers(&index, &target, depth.map(|d| d as usize));
            if hits.is_empty() {
                eprintln!("{}", query::importers_miss_with(&index, &analyzed, &target, fresh.is_stale()));
                eprintln!("{}", fresh.summary_line());
                if *json {
                    println!("{}", query::importers_json_with(&target, &hits, &fresh.to_json()));
                }
                return 0;
            }
            if *json {
                println!("{}", query::importers_json_with(&target, &hits, &fresh.to_json()));
            } else {
                print!("{}", query::importers_text(&hits));
            }
            eprintln!("{}", fresh.summary_line());
            0
        }
        Commands::Deps {
            file,
            json,
            refresh,
            repo,
            codearch_dir,
        } => {
            let repo = repo.clone().unwrap_or_else(|| PathBuf::from("."));
            let dir = codearch_dir.clone().unwrap_or_else(|| repo.join(".codearch"));
            let target = match query::normalize_target(&repo, file) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let fresh = codearch::freshness::resolve(&repo, &dir, *refresh);
            let text = match query::index_text(&dir, "imports.md", &repo.display().to_string()) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    eprintln!("{}", fresh.summary_line());
                    return 2;
                }
            };
            let index = query::parse_imports(&text);
            let analyzed = query::analyzed_paths(&dir);
            let hits = query::deps(&index, &target);
            if hits.is_empty() {
                eprintln!("{}", query::deps_miss_with(&index, &analyzed, &target));
                eprintln!("{}", fresh.summary_line());
                if *json {
                    println!("{}", query::deps_json_with(&target, &hits, &fresh.to_json()));
                }
                return 0;
            }
            if *json {
                println!("{}", query::deps_json_with(&target, &hits, &fresh.to_json()));
            } else {
                print!("{}", query::deps_text(&hits));
            }
            eprintln!("{}", fresh.summary_line());
            0
        }
        Commands::Callers {
            view,
            path,
            json,
            refresh,
            repo,
            codearch_dir,
        } => {
            let repo = repo.clone().unwrap_or_else(|| PathBuf::from("."));
            let dir = codearch_dir.clone().unwrap_or_else(|| repo.join(".codearch"));
            let fresh = codearch::freshness::resolve(&repo, &dir, *refresh);
            let text = match query::index_text(&dir, "routes.md", &repo.display().to_string()) {
                Ok(t) => t,
                Err(e) => {
                    if dir.join("imports.md").exists() && !dir.join("routes.md").exists() {
                        eprintln!(
                            "the index under {} has no Python route declarations with frontend callers (Django, Flask, or FastAPI)",
                            dir.display()
                        );
                    } else {
                        eprintln!("{e}");
                    }
                    eprintln!("{}", fresh.summary_line());
                    return 2;
                }
            };
            let index = query::parse_routes(&text);
            // Optional: without an import index the answer is callers only.
            let imports = query::index_text(&dir, "imports.md", "")
                .ok()
                .map(|t| query::parse_imports(&t));
            if let Some(raw_path) = path {
                let normalized = query::normalize_route_path(raw_path);
                let matches = query::callers_for_path(&index, raw_path);
                if matches.is_empty() {
                    eprintln!("{}", query::callers_path_miss(&index, raw_path, fresh.is_stale()));
                    eprintln!("{}", fresh.summary_line());
                    if *json {
                        println!(
                            "{}",
                            query::callers_path_json_with(
                                &normalized,
                                &matches,
                                None,
                                &fresh.to_json()
                            )
                        );
                    }
                    return 0;
                }
                if *json {
                    println!(
                        "{}",
                        query::callers_path_json_with(
                            &normalized,
                            &matches,
                            imports.as_ref(),
                            &fresh.to_json()
                        )
                    );
                } else {
                    print!("{}", query::callers_path_text(&matches, imports.as_ref()));
                }
                eprintln!("{}", fresh.summary_line());
                return 0;
            }
            let Some(view) = view.as_deref() else {
                eprintln!("callers needs a view name or --path");
                return 2;
            };
            let matches = index.get(view).cloned().unwrap_or_default();
            if matches.is_empty() {
                eprintln!("{}", query::callers_miss(&index, view, fresh.is_stale()));
                eprintln!("{}", fresh.summary_line());
                if *json {
                    println!("{}", query::callers_json_with(view, &matches, None, &fresh.to_json()));
                }
                return 0;
            }
            if *json {
                println!(
                    "{}",
                    query::callers_json_with(view, &matches, imports.as_ref(), &fresh.to_json())
                );
            } else {
                print!("{}", query::callers_text(&matches, imports.as_ref()));
            }
            eprintln!("{}", fresh.summary_line());
            0
        }
        Commands::Mcp {
            refresh: _,
            no_refresh,
            repo,
            codearch_dir,
        } => {
            let server = codearch::mcp::Server::auto(repo.clone(), codearch_dir.clone())
                .with_refresh(!*no_refresh);
            let stdin = std::io::stdin();
            server.serve(
                std::io::BufReader::new(stdin.lock()),
                std::io::stdout(),
            );
            0
        }
        Commands::Setup {
            clients,
            npx,
            remove,
            dry_run,
        } => {
            let mut parsed_clients = Vec::with_capacity(clients.len());
            for name in clients {
                match codearch::setup::Client::parse(name) {
                    Some(c) => parsed_clients.push(c),
                    None => {
                        eprintln!(
                            "unknown client '{name}'; expected one of: claude-code, cursor, windsurf, claude-desktop, antigravity"
                        );
                        return 2;
                    }
                }
            }
            let dirs = match codearch::setup::HostDirs::current() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let command = if *npx {
                codearch::setup::ServerCommand::Npx
            } else {
                codearch::setup::ServerCommand::detect()
            };
            let results = codearch::setup::run(
                &dirs,
                &codearch::setup::SetupOptions {
                    clients: parsed_clients,
                    command,
                    remove: *remove,
                    dry_run: *dry_run,
                },
            );
            if results.is_empty() {
                println!(
                    "No supported agent configs detected. Pass --client <name> (claude-code, cursor, windsurf, claude-desktop, antigravity) or add this MCP server manually:"
                );
                println!();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "mcpServers": {
                            codearch::setup::SERVER_KEY: command.entry()
                        }
                    }))
                    .unwrap_or_default()
                );
                return 0;
            }
            let mut had_error = false;
            for r in results {
                let name = r.client.display_name();
                let path = r.path.display();
                match r.outcome {
                    Ok(codearch::setup::Outcome::Configured) => {
                        println!("Configured {name} ({path})");
                    }
                    Ok(codearch::setup::Outcome::AlreadyConfigured) => {
                        println!("{name} already configured ({path})");
                    }
                    Ok(codearch::setup::Outcome::Removed) => {
                        println!("Removed codearch from {name} ({path})");
                    }
                    Ok(codearch::setup::Outcome::NotConfigured) => {
                        println!("{name} was not configured ({path})");
                    }
                    Ok(codearch::setup::Outcome::WouldConfigure) => {
                        println!("Would configure {name} ({path})");
                    }
                    Ok(codearch::setup::Outcome::WouldRemove) => {
                        println!("Would remove codearch from {name} ({path})");
                    }
                    Err(e) => {
                        had_error = true;
                        eprintln!("Failed to update {name} ({path}): {e}");
                    }
                }
            }
            if had_error { 2 } else { 0 }
        }
        Commands::Agents {
            write,
            repo,
            codearch_dir,
        } => {
            let repo = repo.clone().unwrap_or_else(|| PathBuf::from("."));
            let dir = codearch_dir.clone().unwrap_or_else(|| repo.join(".codearch"));
            // The block advertises lookups; without an index they cannot answer.
            if let Err(e) = query::index_text(&dir, "imports.md", &repo.display().to_string()) {
                eprintln!("{e}");
                return 2;
            }
            let block = codearch::agents::block(dir.join("routes.md").is_file());
            let Some(target) = write else {
                println!("{block}");
                return 0;
            };
            let path = repo.join(target);
            let existing = match std::fs::read_to_string(&path) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    eprintln!("cannot read {}: {e}", path.display());
                    return 2;
                }
            };
            let merged = match codearch::agents::merge(existing.as_deref(), &block) {
                Ok(text) => text,
                Err(e) => {
                    eprintln!("{}: {e}", path.display());
                    return 2;
                }
            };
            if existing.as_deref() == Some(merged.as_str()) {
                println!("{} already up to date", path.display());
                return 0;
            }
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!("cannot create {}: {e}", parent.display());
                    return 2;
                }
            }
            if let Err(e) = std::fs::write(&path, merged) {
                eprintln!("cannot write {}: {e}", path.display());
                return 2;
            }
            println!(
                "{} {}",
                if existing.is_some() { "Updated" } else { "Created" },
                path.display()
            );
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(args: &[&str]) -> Cli {
        let mut full = vec!["codearch"];
        full.extend(args);
        Cli::try_parse_from(full).expect("parses")
    }

    #[test]
    fn analysis_invocations_still_parse_as_analysis() {
        assert!(cli(&["."]).command.is_none());
        assert!(!cli(&["."]).map, "indexes only by default");
        assert_eq!(cli(&["src"]).path, PathBuf::from("src"));
        assert!(cli(&["--map", "--no-git", "tests/fixtures/xlang"]).command.is_none());
        assert!(cli(&["--map", "--budget", "100", "."]).map);
        assert!(cli(&["--codearch-dir", "state", "."]).command.is_none());
    }

    #[test]
    fn map_only_options_require_map() {
        for args in [
            vec!["codearch", "--budget", "100", "."],
            vec!["codearch", "--no-git", "."],
            vec!["codearch", "--out", "m.md", "."],
        ] {
            let err = Cli::try_parse_from(&args).err().expect("rejected without --map");
            assert!(err.to_string().contains("--map"), "{args:?}: {err}");
        }
    }

    #[test]
    fn refresh_flag_parses_on_every_lookup() {
        assert!(matches!(
            cli(&["importers", "src/a.ts", "--refresh"]).command,
            Some(Commands::Importers { refresh: true, .. })
        ));
        assert!(matches!(
            cli(&["deps", "src/a.ts", "--refresh"]).command,
            Some(Commands::Deps { refresh: true, .. })
        ));
        assert!(matches!(
            cli(&["callers", "V", "--refresh"]).command,
            Some(Commands::Callers { refresh: true, .. })
        ));
        assert!(matches!(
            cli(&["mcp", "--refresh"]).command,
            Some(Commands::Mcp { refresh: true, no_refresh: false, .. })
        ));
        assert!(matches!(
            cli(&["mcp"]).command,
            Some(Commands::Mcp { refresh: false, no_refresh: false, .. })
        ));
        assert!(matches!(
            cli(&["mcp", "--no-refresh"]).command,
            Some(Commands::Mcp { refresh: false, no_refresh: true, .. })
        ));
        assert!(matches!(
            cli(&["setup", "--client", "cursor", "--npx", "--dry-run"]).command,
            Some(Commands::Setup { npx: true, dry_run: true, remove: false, .. })
        ));
    }

    #[test]
    fn agents_subcommand_parses() {
        match cli(&["agents", "--write", "AGENTS.md"]).command {
            Some(Commands::Agents { write, .. }) => {
                assert_eq!(write, Some(PathBuf::from("AGENTS.md")));
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        assert!(matches!(cli(&["agents"]).command, Some(Commands::Agents { write: None, .. })));
    }

    #[test]
    fn query_subcommands_parse_with_their_flags() {
        match cli(&["importers", "src/a.ts"]).command {
            Some(Commands::Importers { file, depth, json, .. }) => {
                assert_eq!(file, "src/a.ts");
                assert_eq!(depth, None);
                assert!(!json);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        match cli(&["callers", "TagViewSet", "--json"]).command {
            Some(Commands::Callers { view, path, json, .. }) => {
                assert_eq!(view.as_deref(), Some("TagViewSet"));
                assert_eq!(path, None);
                assert!(json);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn callers_path_parses_and_conflicts_with_a_view_name() {
        match cli(&["callers", "--path", "/tags/"]).command {
            Some(Commands::Callers { view, path, json, .. }) => {
                assert_eq!(view, None);
                assert_eq!(path.as_deref(), Some("/tags/"));
                assert!(!json);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        match cli(&["callers", "TagView"]).command {
            Some(Commands::Callers { view, path, .. }) => {
                assert_eq!(view.as_deref(), Some("TagView"));
                assert_eq!(path, None);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        let err = Cli::try_parse_from(["codearch", "callers", "--path", "tags", "TagView"])
            .err()
            .expect("view and path conflict");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn depth_below_one_is_rejected() {
        for args in [
            vec!["codearch", "importers", "src/a.ts", "--depth", "0"],
            vec!["codearch", "importers", "src/a.ts", "--depth=-1"],
        ] {
            let err = Cli::try_parse_from(&args).err().expect("rejected");
            assert_eq!(err.exit_code(), 2, "{args:?}: {err}");
        }
        match cli(&["importers", "src/a.ts", "--depth", "1"]).command {
            Some(Commands::Importers { depth: Some(1), .. }) => {}
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn unresolved_flag_is_long_only_on_the_analysis_run() {
        assert!(cli(&["--unresolved", "."]).unresolved);
        assert!(!cli(&["."]).unresolved);
        let err = Cli::try_parse_from(["codearch", "-u", "."])
            .err()
            .expect("no short flag");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn dotted_directory_names_still_analyze() {
        // A directory literally named `importers` is a subcommand spelling;
        // `./importers` is the documented way to analyze it instead.
        assert!(cli(&["importers", "src/a.ts"]).command.is_some());
        let dotted = cli(&["./importers"]);
        assert!(dotted.command.is_none());
        assert_eq!(dotted.path, PathBuf::from("./importers"));
    }
}
