//! Self-verification driver for the codearch pipeline.
//!
//! Runs bundled fixtures, a deterministic polyglot scale corpus, and a live
//! multi-turn + concurrent MCP verification pass, printing a diffable metrics
//! table (or `--json`).
//!
//! Usage:
//!   cargo run --quiet --example verify_pipeline
//!   cargo run --release --quiet --example verify_pipeline -- --scale 10000 --json

use anyhow::{Context, Result, bail};
use codearch::mcp::Server;
use codearch::query::{self, CallersTarget};
use codearch::render;
use codearch::Options;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("codearch-verify-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Serialize)]
struct CorpusMetrics {
    name: String,
    files: usize,
    resolution_rate: f64,
    unresolved: usize,
    import_edges: usize,
    route_views: usize,
    imports_tokens: usize,
    routes_tokens: usize,
    map_tokens: Option<usize>,
    index_ms: f64,
    warm_query_ms: Option<f64>,
}

#[derive(Serialize)]
struct McpCheck {
    cold_auto_index_ms: f64,
    warm_lookup_ms: f64,
    mid_session_refresh_ms: f64,
    concurrent_clients: usize,
    repo_clean: bool,
    binary_stdio_checked: bool,
}

#[derive(Serialize)]
struct VerifyReport {
    corpora: Vec<CorpusMetrics>,
    mcp: McpCheck,
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

fn write_file(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

fn verify_fixture(name: &str) -> Result<CorpusMetrics> {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let scratch = Scratch::new(&format!("fx-{name}"))?;
    copy_tree(&src, &scratch.0)?;

    let t0 = Instant::now();
    let rep = codearch::run(&Options {
        root: scratch.0.clone(),
        map: true,
        no_git: true,
        ..Options::default()
    })?;
    let index_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let map_path = rep.out_path.as_ref().context("map run missing out_path")?;
    let map_md = std::fs::read_to_string(map_path)?;
    if !render::is_generated_map(&map_md) {
        bail!("{name}: render::is_generated_map returned false for generated CODEBASE.md");
    }

    let imports_md = std::fs::read_to_string(&rep.imports_path)?;
    let parsed_imports = query::parse_imports(&imports_md);
    let parsed_edges: usize = parsed_imports.values().map(Vec::len).sum();
    if parsed_edges != rep.import_edges {
        bail!("{name}: imports.md edge mismatch ({parsed_edges} parsed vs {} reported)", rep.import_edges);
    }

    let routes_tokens = match &rep.routes_path {
        Some(p) => {
            let routes_md = std::fs::read_to_string(p)?;
            let parsed_routes = query::parse_routes(&routes_md);
            let parsed_views: usize = parsed_routes.values().map(Vec::len).sum();
            if parsed_views != rep.route_views {
                bail!("{name}: routes.md view mismatch ({parsed_views} parsed vs {} reported)", rep.route_views);
            }
            render::count_tokens(&routes_md)
        }
        None => 0,
    };

    Ok(CorpusMetrics {
        name: name.into(),
        files: rep.files,
        resolution_rate: rep.resolution_rate,
        unresolved: rep.unresolved,
        import_edges: rep.import_edges,
        route_views: rep.route_views,
        imports_tokens: rep.imports_tokens,
        routes_tokens,
        map_tokens: Some(rep.map_tokens),
        index_ms,
        warm_query_ms: None,
    })
}

fn verify_synthetic_scale(total_files: usize) -> Result<CorpusMetrics> {
    let scratch = Scratch::new(&format!("scale-{total_files}"))?;
    let ts_files = (total_files * 3) / 5;
    let py_files = total_files.saturating_sub(ts_files).max(20);

    write_file(
        &scratch.0.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
    )?;

    for i in 0..ts_files {
        let dir_idx = i / 20;
        let in_dir = i % 20;
        let rel = format!("src/mod{dir_idx:03}/f{in_dir:02}.ts");
        let prev = if in_dir > 0 {
            format!("import {{ sym_{} }} from './f{:02}';\n", i - 1, in_dir - 1)
        } else if dir_idx > 0 {
            format!("import {{ sym_{} }} from '@/mod{:03}/f00';\n", (dir_idx - 1) * 20, dir_idx - 1)
        } else {
            String::new()
        };
        let route_call = if i % 50 == 0 {
            format!("export function callApi{i}() {{ return fetch('/api/v1/res{}/items'); }}\n", i / 50)
        } else {
            String::new()
        };
        write_file(
            &scratch.0.join(rel),
            &format!("{prev}export function sym_{i}(x: number) {{ return x + {i}; }}\n{route_call}"),
        )?;
    }

    let route_pkgs = (ts_files / 50).max(1);
    for j in 0..py_files {
        let id = ts_files + j;
        let pkg = j / 20;
        let in_pkg = j % 20;
        let rel = if in_pkg == 0 {
            format!("backend/pkg{pkg:03}/__init__.py")
        } else {
            format!("backend/pkg{pkg:03}/m{in_pkg:02}.py")
        };
        let src = if in_pkg == 0 && j + 1 < py_files {
            format!("from . import m01\ndef pkg_init_{pkg}():\n    return m01\n")
        } else if in_pkg == 1 && pkg < route_pkgs && j + 1 < py_files {
            format!(
                "from .m02 import helper_{}\n@app.get('/api/v1/res{pkg}/items')\ndef view_res_{pkg}():\n    return helper_{}()\n",
                id + 1,
                id + 1
            )
        } else if in_pkg > 1 {
            format!("from .m{:02} import helper_{}\ndef helper_{id}():\n    return {id}\n", in_pkg - 1, id - 1)
        } else {
            format!("def helper_{id}():\n    return {id}\n")
        };
        write_file(&scratch.0.join(rel), &src)?;
    }

    let t0 = Instant::now();
    let rep = codearch::run(&Options {
        root: scratch.0.clone(),
        map: false,
        no_git: true,
        ..Options::default()
    })?;
    let index_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if rep.resolution_rate < 0.99 {
        bail!("synthetic-{total_files}: resolution rate dropped to {:.1}% ({} unresolved)", rep.resolution_rate * 100.0, rep.unresolved);
    }
    if rep.route_views == 0 {
        bail!("synthetic-{total_files}: expected route_views > 0");
    }

    let imports_md = std::fs::read_to_string(&rep.imports_path)?;
    let reverse = query::parse_imports(&imports_md);
    let forward = query::forward_index(&reverse);
    let analyzed = query::analyzed_paths(&scratch.0.join(".codearch"));
    let (routes_map, routes_tokens) = match &rep.routes_path {
        Some(p) => {
            let md = std::fs::read_to_string(p)?;
            (query::parse_routes(&md), render::count_tokens(&md))
        }
        None => bail!("synthetic-{total_files}: routes.md missing"),
    };

    let fresh = codearch::freshness::check(&scratch.0, &scratch.0.join(".codearch"));
    let tq = Instant::now();
    let imp_ans = query::answer_importers(&reverse, &analyzed, "src/mod000/f00.ts", Some(3), fresh.clone());
    let dep_ans = query::answer_deps(&reverse, Some(&forward), &analyzed, "src/mod000/f10.ts", fresh.clone());
    let cal_ans = query::answer_callers(&routes_map, Some(&reverse), CallersTarget::Path("/api/v1/res0/items"), fresh);
    let warm_query_ms = tq.elapsed().as_secs_f64() * 1000.0;

    if imp_ans.miss.is_some() || dep_ans.miss.is_some() || cal_ans.miss.is_some() {
        bail!("synthetic-{total_files}: unexpected query miss on known targets");
    }

    let imports_tokens = if rep.imports_tokens > 0 { rep.imports_tokens } else { render::count_tokens(&imports_md) };
    Ok(CorpusMetrics {
        name: format!("synthetic-{total_files}"),
        files: rep.files,
        resolution_rate: rep.resolution_rate,
        unresolved: rep.unresolved,
        import_edges: rep.import_edges,
        route_views: rep.route_views,
        imports_tokens,
        routes_tokens,
        map_tokens: None,
        index_ms,
        warm_query_ms: Some(warm_query_ms),
    })
}

fn mcp_roundtrip(server: &Server, req: &Value) -> Result<Value> {
    let input = format!("{req}\n");
    let mut out = Vec::new();
    server.serve(Cursor::new(input.into_bytes()), &mut out);
    let line = String::from_utf8(out)?;
    let trimmed = line.trim();
    Ok(serde_json::from_str(trimmed)?)
}

fn tool_payload(reply: &Value) -> Result<Value> {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .with_context(|| format!("missing tool content text in {reply}"))?;
    serde_json::from_str(text).with_context(|| format!("non-JSON tool payload: {text}"))
}

fn verify_mcp_live() -> Result<McpCheck> {
    let scratch = Scratch::new("mcp-live")?;
    let repo = scratch.0.join("repo");
    let cache = scratch.0.join("cache");
    std::fs::create_dir_all(repo.join(".git"))?;
    write_file(&repo.join("tsconfig.json"), r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#)?;
    write_file(&repo.join("src/auth.ts"), "export const auth = 1;\n")?;
    write_file(&repo.join("src/app.ts"), "import { auth } from '@/auth';\nexport const run = () => fetch('/api/login') && auth;\n")?;
    write_file(&repo.join("src/app.test.ts"), "import { run } from '@/app';\nexport const ok = run();\n")?;
    write_file(&repo.join("backend/server.py"), "from flask import Flask\napp = Flask(__name__)\n@app.route('/api/login')\ndef login():\n    return 'ok'\n")?;

    let server = Server::auto(None, None).with_cache_base(cache.clone());
    let repo_uri = format!("file:///{}", repo.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
    let init = mcp_roundtrip(
        &server,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","rootUri":repo_uri,"capabilities":{}}}),
    )?;
    if init["result"]["serverInfo"]["name"] != "codearch" {
        bail!("mcp initialize failed: {init}");
    }

    let t_cold = Instant::now();
    let cold_reply = mcp_roundtrip(
        &server,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/auth.ts"}}}),
    )?;
    let cold_auto_index_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    let cold = tool_payload(&cold_reply)?;
    if cold["freshness"]["state"] != "fresh" || cold["freshness"]["refreshed"] != true {
        bail!("expected cold auto-index refresh, got: {cold}");
    }

    let t_warm = Instant::now();
    let warm_deps = tool_payload(&mcp_roundtrip(
        &server,
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"deps","arguments":{"path":"src/app.ts"}}}),
    )?)?;
    let warm_callers = tool_payload(&mcp_roundtrip(
        &server,
        &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"route_callers","arguments":{"path":"/api/login"}}}),
    )?)?;
    let warm_impact = tool_payload(&mcp_roundtrip(
        &server,
        &json!({"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"impact","arguments":{"paths":["backend/server.py"]}}}),
    )?)?;
    let warm_lookup_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    let impact_tests = warm_impact["affected_tests"].as_array().map_or(0, Vec::len);
    if warm_deps["freshness"].get("refreshed").is_some()
        || warm_callers["matches"].as_array().is_none_or(Vec::is_empty)
        || impact_tests == 0
    {
        bail!("unexpected warm MCP reply: deps={warm_deps}, callers={warm_callers}, impact={warm_impact}");
    }

    // Mutate source mid-session and confirm automatic refresh picks up the new importer.
    write_file(&repo.join("src/extra.ts"), "import { auth } from '@/auth';\nexport const extra = auth + 1;\n")?;
    let t_ref = Instant::now();
    let refreshed = tool_payload(&mcp_roundtrip(
        &server,
        &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/auth.ts"}}}),
    )?)?;
    let mid_session_refresh_ms = t_ref.elapsed().as_secs_f64() * 1000.0;
    let imp_count = refreshed["importers"].as_array().map_or(0, Vec::len);
    if imp_count != 3 || refreshed["freshness"]["refreshed"] != true {
        bail!("mid-session refresh missed src/extra.ts: {refreshed}");
    }

    // Concurrent MCP refresh on a stale repo sharing one external cache.
    write_file(&repo.join("src/extra2.ts"), "import { auth } from '@/auth';\nexport const extra2 = auth + 2;\n")?;
    let concurrent_clients = 3usize;
    let mut handles = Vec::new();
    for _ in 0..concurrent_clients {
        let r = repo.clone();
        let c = cache.clone();
        handles.push(std::thread::spawn(move || -> Result<()> {
            let s = Server::auto(Some(r), None).with_cache_base(c);
            let ans = tool_payload(&mcp_roundtrip(
                &s,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/auth.ts"}}}),
            )?)?;
            if ans["freshness"]["state"] != "fresh" || ans["importers"].as_array().map_or(0, Vec::len) != 4 {
                bail!("concurrent MCP client saw inconsistent answer: {ans}");
            }
            Ok(())
        }));
    }
    for h in handles {
        h.join().map_err(|_| anyhow::anyhow!("concurrent MCP worker panicked"))??;
    }

    // If a freshly compiled codearch binary exists beside target/{profile}/examples, verify real stdio framing too.
    let bin_name = if cfg!(windows) { "codearch.exe" } else { "codearch" };
    let self_mtime = std::env::current_exe().ok().and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
    let maybe_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent()?.parent().map(|d| d.join(bin_name)))
        .filter(|p| {
            p.is_file()
                && self_mtime.is_none_or(|em| {
                    std::fs::metadata(p).ok().and_then(|m| m.modified().ok()).is_some_and(|bm| bm + std::time::Duration::from_secs(60) >= em)
                })
        });
    let binary_stdio_checked = if let Some(bin) = maybe_bin {
        use std::io::Write;
        let mut child = Command::new(&bin)
            .arg("mcp")
            .env("CODEARCH_CACHE_DIR", &cache)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(stdin) = child.stdin.as_mut() {
            writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","rootUri":repo_uri,"capabilities":{}}}))?;
            writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"importers","arguments":{"path":"src/auth.ts"}}}))?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("codearch mcp binary failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let lines: Vec<Value> = String::from_utf8(out.stdout)?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
        if lines.len() != 2 || tool_payload(&lines[1])?["importers"].as_array().map_or(0, Vec::len) != 4 {
            bail!("unexpected binary stdio MCP output: {lines:?}");
        }
        true
    } else {
        false
    };

    let repo_clean = !repo.join(".codearch").exists();
    if !repo_clean {
        bail!("zero-config MCP dirtied repo with .codearch/");
    }

    Ok(McpCheck {
        cold_auto_index_ms,
        warm_lookup_ms,
        mid_session_refresh_ms,
        concurrent_clients,
        repo_clean,
        binary_stdio_checked,
    })
}

fn main() -> Result<()> {
    let mut scale = 1_000usize;
    let mut as_json = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => as_json = true,
            "--scale" => {
                let raw = args.next().context("--scale requires an integer value")?;
                scale = raw.parse().context("--scale must be a positive integer")?;
            }
            other => bail!("unknown argument: {other} (supported: --scale <N>, --json)"),
        }
    }

    let corpora = vec![
        verify_fixture("tier1")?,
        verify_fixture("mono")?,
        verify_fixture("xlang")?,
        verify_synthetic_scale(scale)?,
    ];
    let mcp = verify_mcp_live()?;
    let report = VerifyReport { corpora, mcp };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("| Corpus | Files | Res % | Unres | Edges | Routes | Imports tok | Routes tok | Map tok | Index ms | Warm query ms |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for c in &report.corpora {
        let map_tok = c.map_tokens.map_or_else(|| "-".into(), |v| v.to_string());
        let warm = c.warm_query_ms.map_or_else(|| "-".into(), |v| format!("{v:.2}"));
        println!(
            "| {} | {} | {:.1}% | {} | {} | {} | {} | {} | {} | {:.1} | {} |",
            c.name,
            c.files,
            c.resolution_rate * 100.0,
            c.unresolved,
            c.import_edges,
            c.route_views,
            c.imports_tokens,
            c.routes_tokens,
            map_tok,
            c.index_ms,
            warm
        );
    }
    println!(
        "\nMCP live check: PASS (cold={:.1}ms, warm={:.2}ms, refresh={:.1}ms, concurrent={}, repo_clean={}, binary_stdio={})",
        report.mcp.cold_auto_index_ms,
        report.mcp.warm_lookup_ms,
        report.mcp.mid_session_refresh_ms,
        report.mcp.concurrent_clients,
        report.mcp.repo_clean,
        report.mcp.binary_stdio_checked
    );
    Ok(())
}
