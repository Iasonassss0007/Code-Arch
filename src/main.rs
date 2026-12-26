//! `codearch` CLI entry point.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use anyhow::Result;
use clap::{Parser, Subcommand};
use codearch::{query, Options, DEFAULT_BUDGET, DEFAULT_MAX_DOMAINS};
use query::{CallersTarget, LookupOutcome};
use std::path::PathBuf;

const REFRESH_HELP: &str = "Rebuild the index first when the code changed since it was built, or when that is unknown.";

#[derive(Parser)]
#[command(name = "codearch", about = "Local code-graph CLI and MCP server for AI coding agents", version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[arg(default_value = ".")]
    path: PathBuf,
    #[arg(long)]
    map: bool,
    #[arg(short, long, requires = "map")]
    out: Option<PathBuf>,
    #[arg(short, long, default_value_t = DEFAULT_BUDGET, requires = "map")]
    budget: usize,
    #[arg(long, default_value_t = DEFAULT_MAX_DOMAINS, requires = "map")]
    max_domains: usize,
    #[arg(long, default_value_t = 0x5EED, requires = "map")]
    seed: u64,
    #[arg(long, requires = "map")]
    no_index: bool,
    #[arg(long, requires = "map")]
    no_git: bool,
    #[arg(long)]
    codearch_dir: Option<PathBuf>,
    #[arg(long)]
    unresolved: bool,
    #[arg(long)]
    json: bool,
    #[arg(long, hide = true)]
    refresh: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// List direct and transitive importers of a file, exported symbol (barrel-aware), or third-party package
    Importers {
        file: String,
        #[arg(long, help = "Trace only importers of this exported symbol (follows barrels and aliases)")]
        symbol: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum hop depth to traverse")]
        depth: Option<u64>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum number of results to return")]
        limit: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// List first-party files imported by a file
    Deps {
        file: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum number of results to return")]
        limit: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Find frontend files calling a backend route (by handler name or --path)
    Callers {
        #[arg(required_unless_present = "path")]
        view: Option<String>,
        #[arg(long, conflicts_with = "view", help = "Route URL path to look up instead of a view name")]
        path: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum number of route matches to return")]
        limit: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Compute blast radius (affected source, tests, routes) for files or git diff
    Impact {
        files: Vec<String>,
        #[arg(long, conflicts_with = "files", help = "Read changed files from git working-tree diff")]
        diff: bool,
        #[arg(long, conflicts_with = "files", help = "Diff against this git ref (e.g. main)")]
        base: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum hop depth to traverse")]
        depth: Option<u64>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum entries per result list")]
        limit: Option<u64>,
        #[arg(long, help = "Output only affected test files")]
        tests_only: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Detect circular import chains across the repo or involving a file (excludes TS type-only imports by default)
    Cycles {
        file: Option<String>,
        #[arg(long, help = "Include TypeScript import/export type-only edges in cycle detection")]
        include_types: bool,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum number of cycles to return")]
        limit: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Verify .codearch.toml architecture boundary deny rules and cycle limits
    Check {
        #[arg(long, help = "Path to .codearch.toml (defaults to <repo>/.codearch.toml)")]
        config: Option<PathBuf>,
        #[arg(long, help = "Include TypeScript import/export type-only edges when checking max_cycles")]
        include_types: bool,
        #[arg(long, help = "Accept all current violations and cycles, so that later runs fail only on new ones")]
        update_baseline: bool,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum violations/cycles to print")]
        limit: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// List first-party imports that point at files that do not exist; exits 1 when any are found
    BrokenImports {
        file: Option<String>,
        #[arg(long, help = "Also find imports of Python modules deleted since this git ref (default: since the last commit)")]
        base: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum broken imports to print")]
        limit: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// List frontend calls with no matching backend route, and routes with no caller; exits 1 when a call has no route
    ApiMismatches {
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), help = "Maximum entries to print per list")]
        limit: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Start the stdio MCP server for AI coding agents
    Mcp {
        #[arg(long, conflicts_with = "no_refresh")]
        refresh: bool,
        #[arg(long, conflicts_with = "refresh")]
        no_refresh: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
    /// Auto-configure codearch MCP in installed AI coding clients
    Setup {
        #[arg(long = "client")]
        clients: Vec<String>,
        #[arg(long)]
        npx: bool,
        #[arg(long)]
        remove: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Print or merge the codearch instruction block into AGENTS.md / CLAUDE.md
    Agents {
        #[arg(long)]
        write: Option<PathBuf>,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        codearch_dir: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(command) = &cli.command {
        std::process::exit(run_command(command));
    }
    let _ = cli.refresh;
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
    let report = codearch::run(&opts)?;
    if cli.json {
        print_run_json(&report, &opts);
    } else if report.map {
        print_map_report(&report, &opts);
    } else {
        print_index_report(&report, &opts);
    }
    Ok(())
}

fn print_run_json(r: &codearch::RunReport, opts: &Options) {
    let mut val = serde_json::json!({
        "files": r.files,
        "resolution_rate": r.resolution_rate,
        "unresolved": r.unresolved,
        "import_edges": r.import_edges,
        "route_views": r.route_views,
        "imports_path": r.imports_path.display().to_string(),
    });
    if let Some(p) = &r.routes_path {
        val["routes_path"] = serde_json::json!(p.display().to_string());
    }
    if let Some(p) = &r.out_path {
        val["out_path"] = serde_json::json!(p.display().to_string());
    }
    if opts.unresolved && !r.unresolved_pairs.is_empty() {
        let pairs: Vec<_> = r
            .unresolved_pairs
            .iter()
            .map(|(file, specifier)| serde_json::json!({"file": file, "specifier": specifier}))
            .collect();
        val["unresolved_pairs"] = serde_json::json!(pairs);
    }
    println!("{val}");
}

fn print_resolution(report: &codearch::RunReport, show_unresolved: bool) {
    let extra = if report.unresolved > 0 { format!(" ({} unresolved)", report.unresolved) } else { String::new() };
    println!("Import resolution:   {:.0}% of first-party imports{extra}", report.resolution_rate * 100.0);
    println!("Not counted:         {} external, {} asset, {} into excluded files", report.external_refs, report.asset_refs, report.excluded_refs);
    if show_unresolved && !report.unresolved_pairs.is_empty() {
        println!("\nUnresolved:");
        for (path, spec) in &report.unresolved_pairs {
            println!("  {path}: {spec}");
        }
    }
}

fn print_map_report(r: &codearch::RunReport, opts: &Options) {
    println!("\nSource files:        {}\nLines:               {}\nEst. source context: {} tokens", r.files, r.loc, r.source_tokens_estimate);
    print_resolution(r, opts.unresolved);
    let git = if r.commits_read == 0 {
        "none (no usable history)".into()
    } else {
        format!("{} pairs from {} commits", r.cochange_pairs, r.commits_read)
    };
    println!("Git co-change:       {git}\nDomains:             {}", r.domains);
    if r.split {
        println!("Split:               root routes to domain files");
    }
    if r.contracts > 0 {
        println!("API contracts:       {} URL, {} symbol shapes", r.url_contracts, r.semantic_contracts);
    }
    let flows = if r.flows_dropped { format!("{} computed, dropped over budget", r.flows) } else { format!("{}", r.flows) };
    let low = if r.low_confidence_domains > 0 { format!(" ({} low-confidence domains)", r.low_confidence_domains) } else { String::new() };
    println!("Flows:               {flows}\nConfidence:          {:.2}{low}\n\nGenerated:", r.confidence);
    for p in r.out_path.iter().chain(r.index_path.iter()) {
        println!("  {}", p.display());
    }
    println!("  {}", r.imports_path.display());
    if let Some(p) = &r.routes_path {
        println!("  {} ({} views with frontend callers)", p.display(), r.route_views);
    }
    println!("\nGenerated context:   {} tokens\nImport index:        {} imports, {} tokens, read on demand", r.map_tokens, r.import_edges, r.imports_tokens);
    if r.used_directory_fallback {
        println!("\nNote: no import edges were resolved, so domains fall back to directory structure. Treat the grouping as layout, not architecture.");
    }
    if r.over_domain_cap {
        println!("\nNote: {} domains exceeds the cap of {}. The remaining groups share no imports, so merging them further would assert a relationship the code does not have.", r.domains, opts.max_domains);
    }
    if r.truncated {
        println!("\nNote: the file list per domain was shortened to fit the token budget.");
    }
}

fn print_index_report(r: &codearch::RunReport, opts: &Options) {
    let extra = if r.unresolved > 0 { format!(" unresolved={}", r.unresolved) } else { String::new() };
    println!(
        "files={} resolution={:.0}%{extra} edges={} routes={}",
        r.files,
        r.resolution_rate * 100.0,
        r.import_edges,
        r.route_views
    );
    println!("imports={}", r.imports_path.display());
    if let Some(p) = &r.routes_path {
        println!("routes={}", p.display());
    }
    if opts.unresolved && !r.unresolved_pairs.is_empty() {
        println!("Unresolved:");
        for (path, spec) in &r.unresolved_pairs {
            println!("  {path}: {spec}");
        }
    }
    let root = opts.root.canonicalize().unwrap_or_else(|_| opts.root.clone());
    if std::fs::read_to_string(root.join("CODEBASE.md")).is_ok_and(|t| codearch::render::is_generated_map(&t)) {
        println!("note: CODEBASE.md is from an earlier run and is no longer updated; re-run with --map or delete it.");
    }
}

fn emit_outcome(out: LookupOutcome, json: bool) -> i32 {
    if let Some(reason) = &out.miss {
        eprintln!("{reason}");
        eprintln!("{}", out.freshness.summary_line());
        if json {
            println!("{}", query::outcome_json(&out));
        }
        return if out.not_in_index { 1 } else { 0 };
    }
    if json {
        println!("{}", out.json);
    } else {
        print!("{}", out.text);
    }
    eprintln!("{}", out.freshness.summary_line());
    0
}

fn repo_and_dir(repo: &Option<PathBuf>, codearch_dir: &Option<PathBuf>) -> (PathBuf, PathBuf) {
    let repo = repo.clone().unwrap_or_else(|| PathBuf::from("."));
    let dir = codearch_dir.clone().unwrap_or_else(|| repo.join(".codearch"));
    (repo, dir)
}

fn run_command(command: &Commands) -> i32 {
    match command {
        Commands::Importers { file, symbol, depth, limit, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let sym = symbol.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let opts = query::ImportersQuery {
                symbol: sym,
                depth: depth.map(|d| d as usize),
                limit: limit.map(|l| l as usize),
            };
            match query::run_file_lookup(&repo, &dir, file, *refresh, &opts, false) {
                Ok(out) => emit_outcome(out, *json),
                Err((e, fresh)) => {
                    eprintln!("{e}");
                    if let Some(f) = fresh {
                        eprintln!("{f}");
                    }
                    2
                }
            }
        }
        Commands::Deps { file, limit, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let opts = query::ImportersQuery { symbol: None, depth: None, limit: limit.map(|l| l as usize) };
            match query::run_file_lookup(&repo, &dir, file, *refresh, &opts, true) {
                Ok(out) => emit_outcome(out, *json),
                Err((e, fresh)) => {
                    eprintln!("{e}");
                    if let Some(f) = fresh {
                        eprintln!("{f}");
                    }
                    2
                }
            }
        }
        Commands::Callers { view, path, limit, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let fresh = codearch::freshness::resolve(&repo, &dir, *refresh);
            let text = match query::index_text(&dir, "routes.md", &repo.display().to_string()) {
                Ok(t) => t,
                Err(e) => {
                    if dir.join("imports.md").exists() && !dir.join("routes.md").exists() {
                        eprintln!("the index under {} has no backend route declarations with frontend callers (Django, Flask, FastAPI, Express, Hono, Fastify, Next.js, or NestJS)", dir.display());
                    } else {
                        eprintln!("{e}");
                    }
                    eprintln!("{}", fresh.summary_line());
                    return 2;
                }
            };
            let routes = query::parse_routes(&text);
            let imports = query::index_text(&dir, "imports.md", "").ok().map(|t| query::parse_imports(&t));
            let target = match (path.as_deref(), view.as_deref()) {
                (Some(p), _) => CallersTarget::Path(query::undo_msys_rewrite(p)),
                (None, Some(v)) => CallersTarget::View(v),
                (None, None) => {
                    eprintln!("callers needs a view name or --path");
                    return 2;
                }
            };
            emit_outcome(query::answer_callers_limited(&routes, imports.as_ref(), target, limit.map(|l| l as usize), fresh), *json)
        }
        Commands::Impact { files, diff: _, base, depth, limit, tests_only, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let changed = if !files.is_empty() {
                let mut norm = Vec::with_capacity(files.len());
                for f in files {
                    match query::normalize_target(&repo, f) {
                        Ok(p) => norm.push(p),
                        Err(e) => {
                            eprintln!("{e}");
                            return 2;
                        }
                    }
                }
                norm
            } else {
                match codearch::git::changed_files(&repo, base.as_deref()) {
                    Ok(paths) => paths,
                    Err(e) => {
                        eprintln!("{e}");
                        return 2;
                    }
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
            let imports = query::parse_imports(&text);
            let routes = query::index_text(&dir, "routes.md", "").ok().map(|t| query::parse_routes(&t));
            let deleted = codearch::deleted::links(&repo, &dir, base.as_deref(), &changed);
            if !deleted.unrecovered.is_empty() {
                eprintln!("warning: not found on disk or in git, so not analyzed: {}", deleted.unrecovered.join(", "));
            }
            let req = query::ImpactQuery {
                changed: &changed,
                depth: depth.map(|d| d as usize),
                limit: limit.map(|l| l as usize),
                tests_only: *tests_only,
                deleted: &deleted,
            };
            emit_outcome(query::answer_impact(&imports, routes.as_ref(), &req, fresh), *json)
        }
        Commands::Cycles { file, include_types, limit, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let target = match file.as_deref() {
                Some(f) => match query::normalize_target(&repo, f) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        eprintln!("{e}");
                        return 2;
                    }
                },
                None => None,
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
            let forward = query::forward_index(&query::parse_imports(&text));
            let graph = if *include_types {
                forward
            } else if let Some(sym) = codearch::cache::SymbolIndex::load(&dir) {
                codearch::check::strip_type_only_edges(&forward, &sym.type_only_edges)
            } else {
                forward
            };
            emit_outcome(
                codearch::check::answer_cycles(&graph, target.as_deref(), limit.map(|l| l as usize), fresh),
                *json,
            )
        }
        Commands::Check { config, include_types, update_baseline, limit, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let cfg = match codearch::check::load_config(&repo, config.as_deref()) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let fresh = codearch::freshness::resolve(&repo, &dir, *refresh || *update_baseline);
            if *update_baseline && !fresh.is_fresh() {
                eprintln!("baseline not written, because the index could not be refreshed");
                eprintln!("{}", fresh.summary_line());
                return 2;
            }
            let text = match query::index_text(&dir, "imports.md", &repo.display().to_string()) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    eprintln!("{}", fresh.summary_line());
                    return 2;
                }
            };
            let forward = query::forward_index(&query::parse_imports(&text));
            let cycle_graph = if *include_types {
                forward.clone()
            } else if let Some(sym) = codearch::cache::SymbolIndex::load(&dir) {
                codearch::check::strip_type_only_edges(&forward, &sym.type_only_edges)
            } else {
                forward.clone()
            };
            let report = codearch::check::evaluate_with_cycle_graph(&forward, &cycle_graph, &cfg);
            let baseline_path = codearch::check::baseline_path(&repo, config.as_deref());
            let baseline = if *update_baseline {
                codearch::check::save_baseline(&baseline_path, &report, &cycle_graph).map(Some)
            } else {
                codearch::check::load_baseline(&baseline_path)
            };
            let report = match baseline {
                Ok(Some(baseline)) => codearch::check::apply_baseline(report, &baseline, &cycle_graph),
                Ok(None) => report,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            if *update_baseline {
                eprintln!("wrote {}", baseline_path.display());
            }
            let cap = limit.map(|l| l as usize);
            if *json {
                println!("{}", codearch::check::check_json_limited(&report, cap, &fresh));
            } else {
                print!("{}", codearch::check::check_text_limited(&report, cap));
            }
            eprintln!("{}", fresh.summary_line());
            if report.ok { 0 } else { 1 }
        }
        Commands::BrokenImports { file, base, limit, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let target = match file.as_deref().map(|f| query::normalize_target(&repo, f)).transpose() {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let fresh = codearch::freshness::resolve(&repo, &dir, *refresh);
            let Some(symbols) = codearch::cache::SymbolIndex::load(&dir) else {
                eprintln!("no usable index under {}; pass --refresh or run codearch {} first", dir.display(), repo.display());
                eprintln!("{}", fresh.summary_line());
                return 2;
            };
            let broken = match codearch::deleted::broken_imports(&repo, &dir, base.as_deref(), &symbols.broken_imports) {
                Ok(broken) => broken,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let analyzed = query::analyzed_paths(&dir);
            let out = codearch::check::answer_broken_imports(
                &broken,
                &analyzed,
                target.as_deref(),
                limit.map(|l| l as usize),
                fresh,
            );
            let found_broken = out.miss.is_none();
            let code = emit_outcome(out, *json);
            if found_broken { 1 } else { code }
        }
        Commands::ApiMismatches { limit, json, refresh, repo, codearch_dir } => {
            let (repo, dir) = repo_and_dir(repo, codearch_dir);
            let fresh = codearch::freshness::resolve(&repo, &dir, *refresh);
            let Some(symbols) = codearch::cache::SymbolIndex::load(&dir) else {
                eprintln!("no usable index under {}; pass --refresh or run codearch {} first", dir.display(), repo.display());
                eprintln!("{}", fresh.summary_line());
                return 2;
            };
            let routes = query::load_routes(&dir);
            let code = emit_outcome(codearch::api_gaps::answer(&symbols.api_gaps, &routes, limit.map(|l| l as usize), fresh), *json);
            if symbols.api_gaps.unmatched_calls.is_empty() { code } else { 1 }
        }
        Commands::Mcp { refresh: _, no_refresh, repo, codearch_dir } => {
            let server = codearch::mcp::Server::auto(repo.clone(), codearch_dir.clone()).with_refresh(!*no_refresh);
            let stdin = std::io::stdin();
            server.serve(std::io::BufReader::new(stdin.lock()), std::io::stdout());
            0
        }
        Commands::Setup { clients, npx, remove, dry_run } => run_setup(clients, *npx, *remove, *dry_run),
        Commands::Agents { write, repo, codearch_dir } => run_agents(write.as_deref(), repo, codearch_dir),
    }
}

fn run_setup(clients: &[String], npx: bool, remove: bool, dry_run: bool) -> i32 {
    use codearch::setup::{self, Client, HostDirs, Outcome, ServerCommand, SetupOptions};
    let mut parsed = Vec::with_capacity(clients.len());
    for name in clients {
        match Client::parse(name) {
            Some(c) => parsed.push(c),
            None => {
                eprintln!("unknown client '{name}'; expected one of: claude-code, cursor, windsurf, claude-desktop, antigravity");
                return 2;
            }
        }
    }
    let dirs = match HostDirs::current() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let command = if npx { ServerCommand::Npx } else { ServerCommand::detect() };
    let results = setup::run(&dirs, &SetupOptions { clients: parsed, command, remove, dry_run });
    if results.is_empty() {
        println!(
            "No supported agent configs detected. Pass --client <name> (claude-code, cursor, windsurf, claude-desktop, antigravity) or add this MCP server manually:\n\n{}",
            serde_json::to_string_pretty(&serde_json::json!({"mcpServers": {setup::SERVER_KEY: command.entry()}})).unwrap_or_default()
        );
        return 0;
    }
    let mut err = false;
    for r in results {
        let (name, path) = (r.client.display_name(), r.path.display());
        match r.outcome {
            Ok(Outcome::Configured) => println!("Configured {name} ({path})"),
            Ok(Outcome::AlreadyConfigured) => println!("{name} already configured ({path})"),
            Ok(Outcome::Removed) => println!("Removed codearch from {name} ({path})"),
            Ok(Outcome::NotConfigured) => println!("{name} was not configured ({path})"),
            Ok(Outcome::WouldConfigure) => println!("Would configure {name} ({path})"),
            Ok(Outcome::WouldRemove) => println!("Would remove codearch from {name} ({path})"),
            Err(e) => {
                err = true;
                eprintln!("Failed to update {name} ({path}): {e}");
            }
        }
    }
    if err { 2 } else { 0 }
}

fn run_agents(write: Option<&std::path::Path>, repo: &Option<PathBuf>, codearch_dir: &Option<PathBuf>) -> i32 {
    let (repo, dir) = repo_and_dir(repo, codearch_dir);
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
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            eprintln!("cannot read {}: {e}", path.display());
            return 2;
        }
    };
    let merged = match codearch::agents::merge(existing.as_deref(), &block) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}: {e}", path.display());
            return 2;
        }
    };
    if existing.as_deref() == Some(merged.as_str()) {
        println!("{} already up to date", path.display());
        return 0;
    }
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Err(e) = std::fs::create_dir_all(p)
    {
        eprintln!("cannot create {}: {e}", p.display());
        return 2;
    }
    if let Err(e) = std::fs::write(&path, merged) {
        eprintln!("cannot write {}: {e}", path.display());
        return 2;
    }
    println!("{} {}", if existing.is_some() { "Updated" } else { "Created" }, path.display());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("codearch").chain(args.iter().copied())).expect("parses")
    }

    #[test]
    fn analysis_and_map_flags_parse() {
        assert!(cli(&["."]).command.is_none() && !cli(&["."]).map);
        assert_eq!(cli(&["src"]).path, PathBuf::from("src"));
        assert!(cli(&["--map", "--budget", "100", "."]).map);
        assert!(cli(&["--unresolved", "."]).unresolved && !cli(&["."]).unresolved);
        assert!(cli(&["--json", "."]).json && !cli(&["."]).json);
        assert!(cli(&["--refresh", "."]).command.is_none() && cli(&[".", "--refresh"]).command.is_none());
        assert!(Cli::try_parse_from(["codearch", "-u", "."]).is_err());
        for args in [vec!["codearch", "--budget", "100", "."], vec!["codearch", "--no-git", "."], vec!["codearch", "--out", "m.md", "."]] {
            assert!(Cli::try_parse_from(&args).err().unwrap().to_string().contains("--map"));
        }
        assert!(cli(&["importers", "src/a.ts"]).command.is_some());
        assert!(cli(&["./importers"]).command.is_none());
    }

    #[test]
    fn subcommands_and_flags_parse() {
        assert!(matches!(cli(&["importers", "src/a.ts", "--symbol", "Foo", "--refresh", "--depth", "1", "--limit", "5"]).command, Some(Commands::Importers { symbol: Some(_), refresh: true, depth: Some(1), limit: Some(5), .. })));
        assert!(Cli::try_parse_from(["codearch", "importers", "src/a.ts", "--limit", "0"]).is_err());
        assert!(matches!(cli(&["deps", "src/a.ts", "--refresh", "--limit", "5"]).command, Some(Commands::Deps { refresh: true, limit: Some(5), .. })));
        assert!(matches!(cli(&["callers", "V", "--refresh", "--limit", "3", "--json"]).command, Some(Commands::Callers { refresh: true, limit: Some(3), json: true, .. })));
        assert!(matches!(cli(&["callers", "--path", "/tags/"]).command, Some(Commands::Callers { view: None, path: Some(_), .. })));
        assert!(Cli::try_parse_from(["codearch", "callers", "--path", "tags", "TagView"]).is_err());
        assert!(Cli::try_parse_from(["codearch", "importers", "src/a.ts", "--depth", "0"]).is_err());
        assert!(matches!(cli(&["mcp", "--no-refresh"]).command, Some(Commands::Mcp { no_refresh: true, .. })));
        assert!(matches!(cli(&["setup", "--client", "cursor", "--npx", "--dry-run"]).command, Some(Commands::Setup { npx: true, dry_run: true, .. })));
        assert!(matches!(cli(&["agents", "--write", "AGENTS.md"]).command, Some(Commands::Agents { write: Some(_), .. })));
        assert!(matches!(cli(&["impact", "src/a.ts", "src/b.ts", "--tests-only", "--depth", "2"]).command, Some(Commands::Impact { tests_only: true, depth: Some(2), .. })));
        assert!(matches!(cli(&["impact", "--diff", "--base", "main", "--json"]).command, Some(Commands::Impact { diff: true, base: Some(_), json: true, .. })));
        assert!(Cli::try_parse_from(["codearch", "impact", "--diff", "src/a.ts"]).is_err());
        assert!(matches!(cli(&["cycles", "src/a.ts", "--limit", "3", "--json"]).command, Some(Commands::Cycles { file: Some(_), limit: Some(3), json: true, .. })));
        assert!(matches!(cli(&["cycles"]).command, Some(Commands::Cycles { file: None, limit: None, .. })));
        assert!(Cli::try_parse_from(["codearch", "cycles", "--limit", "0"]).is_err());
        assert!(matches!(cli(&["check", "--config", "arch.toml", "--limit", "10", "--refresh", "--json"]).command, Some(Commands::Check { config: Some(_), limit: Some(10), refresh: true, json: true, .. })));
    }
}
