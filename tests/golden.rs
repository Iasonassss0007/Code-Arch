use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct FixtureCase {
    name: &'static str,
    files: &'static [&'static str],
}

const FIXTURES: &[FixtureCase] = &[
    FixtureCase {
        name: "mono",
        files: &["imports.md"],
    },
    FixtureCase {
        name: "xlang",
        files: &["imports.md", "routes.md"],
    },
    FixtureCase {
        name: "tier1",
        files: &["imports.md"],
    },
];

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("codearch-golden-{}-{name}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)
            .unwrap_or_else(|err| panic!("create {}: {err}", path.display()));
        Scratch { path }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn fixture_src(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|err| panic!("mkdir {}: {err}", to.display()));
    let entries =
        std::fs::read_dir(from).unwrap_or_else(|err| panic!("read {}: {err}", from.display()));
    for entry in entries {
        let entry = entry.unwrap_or_else(|err| panic!("dirent: {err}"));
        let dest = to.join(entry.file_name());
        let kind = entry
            .file_type()
            .unwrap_or_else(|err| panic!("file type: {err}"));
        if kind.is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest)
                .unwrap_or_else(|err| panic!("copy {}: {err}", dest.display()));
        }
    }
}

fn copy_fixture(name: &str) -> Scratch {
    let scratch = Scratch::new(name);
    copy_tree(&fixture_src(name), &scratch.path);
    scratch
}

fn codearch(args: &[std::ffi::OsString]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codearch"))
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("spawn codearch: {err}"))
}

fn index(root: &Path) {
    let out = codearch(&[root.as_os_str().to_os_string()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "index {} exit\n{}",
        root.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn query(root: &Path, args: &[&str]) -> Output {
    let mut full: Vec<std::ffi::OsString> = args.iter().map(std::ffi::OsString::from).collect();
    full.push("--repo".into());
    full.push(root.as_os_str().into());
    codearch(&full)
}

fn stderr_text(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap_or_else(|err| panic!("stderr utf-8: {err}"))
}

fn substitute_root_dir_name(bytes: &[u8], root: &Path) -> Vec<u8> {
    let name = root
        .file_name()
        .unwrap_or_else(|| panic!("temp dir has no name"))
        .to_string_lossy();
    String::from_utf8(bytes.to_vec())
        .unwrap_or_else(|err| panic!("index utf-8: {err}"))
        .replace(name.as_ref(), "<ROOT>")
        .into_bytes()
}

fn assert_snapshot(root: &Path, name: &str, file: &str) {
    let got = std::fs::read(root.join(".codearch").join(file))
        .unwrap_or_else(|err| panic!("read {name} {file}: {err}"));
    let got = substitute_root_dir_name(&got, root);
    let want = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(name)
            .join(file),
    )
    .unwrap_or_else(|err| panic!("snapshot {name}/{file}: {err}"));
    assert_eq!(got, want, "{name} {file} bytes");
}

fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .unwrap_or_else(|err| panic!("mkdir {}: {err}", parent.display()));
    }
    std::fs::write(path, text).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
}

#[test]
fn fixture_indexes_match_golden_snapshots() {
    for case in FIXTURES {
        let scratch = copy_fixture(case.name);
        index(&scratch.path);
        for file in case.files {
            assert_snapshot(&scratch.path, case.name, file);
        }
        if !case.files.contains(&"routes.md") {
            let name = case.name;
            assert!(
                !scratch.path.join(".codearch/routes.md").exists(),
                "{name} routes.md must be absent"
            );
        }
    }
}

#[test]
fn mono_importers_json_names_the_importer() {
    let scratch = copy_fixture("mono");
    index(&scratch.path);
    let out = query(
        &scratch.path,
        &["importers", "packages/shared/util.ts", "--json"],
    );
    assert_eq!(out.status.code(), Some(0), "mono importers json exit");
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("mono importers json");
    assert_eq!(
        value["target"], "packages/shared/util.ts",
        "mono importers json target"
    );
    assert_eq!(
        value["importers"],
        serde_json::json!([{"depth": 1, "path": "packages/web/src/index.ts"}]),
        "mono importers json importers"
    );
    assert_eq!(
        value["freshness"]["state"], "fresh",
        "mono importers json freshness"
    );
}

#[test]
fn mono_importers_text_is_exact() {
    let scratch = copy_fixture("mono");
    index(&scratch.path);
    let out = query(&scratch.path, &["importers", "packages/shared/util.ts"]);
    assert_eq!(out.status.code(), Some(0), "mono importers text exit");
    assert_eq!(
        out.stdout, b"1  packages/web/src/index.ts\n",
        "mono importers text stdout"
    );
    let stderr = stderr_text(&out);
    assert!(
        stderr.starts_with("index: fresh"),
        "fresh index stderr: {stderr}"
    );
}

#[test]
fn mono_importers_miss_is_empty_stdout() {
    let scratch = copy_fixture("mono");
    index(&scratch.path);
    let out = query(&scratch.path, &["importers", "packages/web/src/index.ts"]);
    assert_eq!(out.status.code(), Some(0), "mono importers miss exit");
    assert_eq!(out.stdout, b"", "mono importers miss stdout");
    let stderr = stderr_text(&out);
    assert!(
        stderr.contains(
            "no importers for 'packages/web/src/index.ts': nothing imports it, or it was not analyzed"
        ),
        "mono importers miss stderr: {stderr}"
    );
}

#[test]
fn mono_deps_lists_what_the_file_imports() {
    let scratch = copy_fixture("mono");
    index(&scratch.path);
    let out = query(&scratch.path, &["deps", "packages/web/src/index.ts"]);
    assert_eq!(out.status.code(), Some(0), "mono deps exit");
    assert_eq!(
        out.stdout,
        b"packages/shared/util.ts\npackages/web/src/home.ts\n",
        "mono deps stdout"
    );
}

#[test]
fn mono_importers_of_an_unknown_path_says_not_in_the_index() {
    let scratch = copy_fixture("mono");
    index(&scratch.path);
    let out = query(&scratch.path, &["importers", "no/such/file.ts", "--json"]);
    assert_eq!(out.status.code(), Some(1), "unknown importers exit");
    let stderr = stderr_text(&out);
    assert!(
        stderr.contains("'no/such/file.ts' is not in the index"),
        "unknown importers stderr: {stderr}"
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("unknown importers json");
    assert_eq!(value["importers"], serde_json::json!([]), "unknown importers json");
    assert_eq!(value["in_index"], false, "unknown importers in_index flag");
    assert!(
        value["error"].as_str().is_some_and(|e| e.contains("'no/such/file.ts' is not in the index")),
        "unknown importers json error: {value}"
    );
}

#[test]
fn vue_script_import_is_an_importer() {
    let scratch = Scratch::new("vue");
    write_file(
        &scratch.path.join("App.vue"),
        "<script lang=\"ts\">import { x } from './util'</script>\n",
    );
    write_file(&scratch.path.join("util.ts"), "export const x = 1\n");
    write_file(&scratch.path.join("main.ts"), "import App from './App.vue'\n");
    index(&scratch.path);
    let out = query(&scratch.path, &["importers", "util.ts"]);
    assert_eq!(out.status.code(), Some(0), "vue importers exit");
    assert!(
        out.stdout.starts_with(b"1  App.vue\n"),
        "vue importers stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let component = query(&scratch.path, &["importers", "App.vue"]);
    assert_eq!(component.status.code(), Some(0), "vue component importers exit");
    assert_eq!(component.stdout, b"1  main.ts\n", "vue component importers stdout");
}

#[test]
fn mono_callers_without_routes_exits_2() {
    let scratch = copy_fixture("mono");
    index(&scratch.path);
    let out = query(&scratch.path, &["callers", "TagView"]);
    assert_eq!(out.status.code(), Some(2), "mono callers exit");
    let stderr = stderr_text(&out);
    let expected = format!(
        "the index under {} has no backend route declarations with frontend callers (Django, Flask, FastAPI, Express, Hono, Fastify, Next.js, or NestJS)",
        scratch.path.join(".codearch").display()
    );
    assert!(
        stderr.contains(&expected),
        "mono callers stderr: {stderr}"
    );
}

#[test]
fn refresh_on_an_empty_repo_reports_the_rebuild_failure() {
    let scratch = Scratch::new("empty-refresh");
    let out = query(&scratch.path, &["importers", "x.ts", "--refresh"]);
    assert_eq!(out.status.code(), Some(2), "empty refresh exit");
    let stderr = stderr_text(&out);
    assert!(
        stderr.contains("rebuild failed"),
        "empty refresh stderr: {stderr}"
    );
    assert!(
        stderr.contains("no JavaScript, TypeScript or Python"),
        "empty refresh stderr: {stderr}"
    );
}

#[test]
fn changed_file_marks_index_stale_without_rewriting_imports() {
    let scratch = copy_fixture("mono");
    index(&scratch.path);
    let imports = scratch.path.join(".codearch/imports.md");
    let before = std::fs::read(&imports).expect("imports.md before");
    let src = scratch.path.join("packages/web/src/index.ts");
    let mut body = std::fs::read(&src).expect("index.ts");
    let size_before = body.len() as u64;
    body.extend_from_slice(b"\nexport const touched = 1;\n");
    std::fs::write(&src, &body).expect("append to index.ts");
    let size_after = std::fs::metadata(&src).expect("index.ts metadata").len();
    assert!(size_after > size_before, "appended line must grow index.ts");
    let out = query(&scratch.path, &["importers", "packages/shared/util.ts"]);
    assert_eq!(out.status.code(), Some(0), "stale importers exit");
    let stderr = stderr_text(&out);
    assert!(
        stderr.contains("index: stale (1 file changed"),
        "stale stderr: {stderr}"
    );
    let after = std::fs::read(&imports).expect("imports.md after");
    assert_eq!(after, before, "stale importers must not rewrite imports.md");
}

#[test]
fn xlang_callers_hit_the_frontend_fetch() {
    let scratch = copy_fixture("xlang");
    index(&scratch.path);
    let by_view = query(&scratch.path, &["callers", "users", "--json"]);
    assert_eq!(
        by_view.status.code(),
        Some(0),
        "xlang callers exit\n{}",
        stderr_text(&by_view)
    );
    let view_value: serde_json::Value =
        serde_json::from_slice(&by_view.stdout).expect("xlang callers json");
    assert!(
        json_callers(&view_value).iter().any(|c| c == "frontend/api.ts"),
        "xlang callers users: {view_value}"
    );
    let by_path = query(
        &scratch.path,
        &["callers", "--path", "api/users", "--json"],
    );
    assert_eq!(
        by_path.status.code(),
        Some(0),
        "xlang path exit\n{}",
        stderr_text(&by_path)
    );
    let path_value: serde_json::Value =
        serde_json::from_slice(&by_path.stdout).expect("xlang path json");
    assert!(
        json_callers(&path_value).iter().any(|c| c == "frontend/api.ts"),
        "xlang callers path: {path_value}"
    );
}

fn json_callers(value: &serde_json::Value) -> Vec<String> {
    value["matches"]
        .as_array()
        .unwrap_or_else(|| panic!("matches array: {value}"))
        .iter()
        .flat_map(|m| {
            m["callers"]
                .as_array()
                .unwrap_or_else(|| panic!("callers array: {m}"))
                .iter()
                .filter_map(|c| c.as_str().map(str::to_string))
        })
        .collect()
}

#[test]
fn django_routes_snapshot_and_tagview_callers() {
    let scratch = Scratch::new("django");
    write_file(
        &scratch.path.join("urls.py"),
        "urlpatterns = [\n    path('tags/', TagView.as_view()),\n]\n",
    );
    write_file(&scratch.path.join("views.py"), "class TagView:\n    pass\n");
    write_file(
        &scratch.path.join("ui/api.ts"),
        "export function load() { return fetch('tags/') }\n",
    );
    index(&scratch.path);
    assert_snapshot(&scratch.path, "django", "routes.md");
    let out = query(&scratch.path, &["callers", "TagView", "--json"]);
    assert_eq!(out.status.code(), Some(0), "django callers exit");
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("django callers json");
    assert_eq!(value["view"], "TagView", "django callers view");
    assert_eq!(
        value["matches"],
        serde_json::json!([{
            "file": "views.py",
            "routes": ["tags"],
            "callers": ["ui/api.ts"]
        }]),
        "django callers matches"
    );
    assert_eq!(
        value["freshness"]["state"], "fresh",
        "django callers freshness"
    );
    let by_path = query(&scratch.path, &["callers", "--path", "tags", "--json"]);
    assert_eq!(by_path.status.code(), Some(0), "django path json exit");
    let path_value: serde_json::Value =
        serde_json::from_slice(&by_path.stdout).expect("django path json");
    assert_eq!(path_value["path"], "tags", "django path key");
    assert!(path_value.get("view").is_none(), "path json has no top-level view");
    assert_eq!(
        path_value["matches"],
        serde_json::json!([{
            "view": "TagView",
            "file": "views.py",
            "routes": ["tags"],
            "callers": ["ui/api.ts"]
        }]),
        "django path matches"
    );
    let slashed = query(&scratch.path, &["callers", "--path", "/tags/"]);
    assert_eq!(slashed.status.code(), Some(0), "django slashed path exit");
    assert_eq!(
        slashed.stdout,
        b"TagView  views.py  (routes: tags)\n  ui/api.ts\n",
        "django slashed path text"
    );
}

#[test]
fn unresolved_flag_lists_the_broken_import() {
    let scratch = Scratch::new("unresolved");
    write_file(
        &scratch.path.join("src/app.ts"),
        "import './missing';\n",
    );
    let with_flag = codearch(&[
        std::ffi::OsString::from("--unresolved"),
        scratch.path.as_os_str().to_os_string(),
    ]);
    assert_eq!(with_flag.status.code(), Some(0), "unresolved flag exit");
    let stdout = String::from_utf8(with_flag.stdout.clone()).expect("unresolved stdout utf-8");
    assert!(stdout.contains("Unresolved:"), "unresolved header: {stdout}");
    assert!(stdout.contains("src/app.ts: ./missing"), "unresolved pair: {stdout}");
    let without = codearch(&[scratch.path.as_os_str().to_os_string()]);
    assert_eq!(without.status.code(), Some(0), "plain index exit");
    let plain = String::from_utf8(without.stdout).expect("plain stdout utf-8");
    assert!(!plain.contains("Unresolved:"), "plain index printed unresolved: {plain}");
}

#[test]
fn mcp_binary_zero_config_auto_indexes_and_serves_all_tools_without_dirtying_repo() {
    use std::io::Write;
    use std::process::Stdio;

    let scratch = copy_fixture("xlang");
    let cache_dir = Scratch::new("mcp-cache");
    let repo_uri = format!(
        "file:///{}",
        scratch
            .path
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_codearch"))
        .arg("mcp")
        .env("CODEARCH_CACHE_DIR", &cache_dir.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codearch mcp");

    let requests = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "rootUri": repo_uri,
                "capabilities": {},
                "clientInfo": {"name": "golden-test", "version": "0"}
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "importers",
                "arguments": {"path": "frontend/api.ts"}
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "deps",
                "arguments": {"path": "frontend/list.ts"}
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "route_callers",
                "arguments": {"path": "/api/users"}
            }
        }),
    ];

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        for req in &requests {
            writeln!(stdin, "{req}").expect("write request");
        }
    }

    let out = child.wait_with_output().expect("wait codearch mcp");
    assert_eq!(out.status.code(), Some(0), "mcp exit: {}", stderr_text(&out));
    let replies: Vec<serde_json::Value> = String::from_utf8(out.stdout)
        .expect("mcp stdout utf-8")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("json-rpc line"))
        .collect();
    assert_eq!(replies.len(), 4, "{replies:?}");

    let importers: serde_json::Value =
        serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        importers["importers"],
        serde_json::json!([{"path": "frontend/list.ts", "depth": 1}])
    );
    assert_eq!(importers["freshness"]["state"], "fresh");
    assert_eq!(importers["freshness"]["refreshed"], true);

    let deps: serde_json::Value =
        serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(deps["deps"], serde_json::json!(["frontend/api.ts"]));

    let callers: serde_json::Value =
        serde_json::from_str(replies[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(
        json_callers(&callers).iter().any(|c| c == "frontend/api.ts"),
        "mcp route_callers by path: {callers}"
    );
    assert!(
        !scratch.path.join(".codearch").exists(),
        "zero-config mcp must not create .codearch inside the target repo"
    );
}

#[test]
fn setup_subcommand_writes_and_removes_mcp_config() {
    let home = Scratch::new("setup-home");
    let cursor_dir = home.path.join(".cursor");
    std::fs::create_dir_all(&cursor_dir).expect("create .cursor");

    let run_setup = |extra: &[&str]| -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_codearch"));
        cmd.arg("setup")
            .args(extra)
            .env("HOME", &home.path)
            .env("USERPROFILE", &home.path)
            .env("APPDATA", home.path.join("appdata"));
        cmd.output().expect("spawn codearch setup")
    };

    let dry = run_setup(&["--client", "cursor", "--npx", "--dry-run"]);
    assert_eq!(dry.status.code(), Some(0), "setup dry-run: {}", stderr_text(&dry));
    assert!(!cursor_dir.join("mcp.json").exists(), "dry-run must not write");

    let install = run_setup(&["--client", "cursor", "--npx"]);
    assert_eq!(install.status.code(), Some(0), "setup install: {}", stderr_text(&install));
    let cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cursor_dir.join("mcp.json")).unwrap())
            .unwrap();
    assert_eq!(
        cfg["mcpServers"]["codearch"],
        serde_json::json!({"command": "npx", "args": ["-y", "@iasonas/codearch", "mcp"]})
    );

    let remove = run_setup(&["--client", "cursor", "--remove"]);
    assert_eq!(remove.status.code(), Some(0), "setup remove: {}", stderr_text(&remove));
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cursor_dir.join("mcp.json")).unwrap())
            .unwrap();
    assert!(after["mcpServers"].get("codearch").is_none());
}

#[test]
fn fastapi_router_prefixes_and_axios_or_api_wrapper_callers_connect() {
    let scratch = Scratch::new("fastapi-wrapper");
    write_file(
        &scratch.path.join("backend/items.py"),
        "from fastapi import APIRouter\nrouter = APIRouter(prefix='/items')\n@router.get('')\ndef list_items():\n    return []\n",
    );
    write_file(
        &scratch.path.join("backend/main.py"),
        "from fastapi import FastAPI\nfrom . import items\napp = FastAPI()\napp.include_router(items.router, prefix='/api/v1')\n",
    );
    write_file(
        &scratch.path.join("frontend/lib/api.ts"),
        "export const api = { get: (path: string) => fetch(path) };\n",
    );
    write_file(
        &scratch.path.join("frontend/items.ts"),
        "import { api } from './lib/api';\nexport function loadItems() { return api.get('/api/v1/items'); }\n",
    );
    write_file(
        &scratch.path.join("frontend/axios_items.ts"),
        "import axios from 'axios';\nexport function fetchItems() { return axios.get('/api/v1/items'); }\n",
    );
    index(&scratch.path);
    let out = query(&scratch.path, &["callers", "list_items", "--json"]);
    assert_eq!(out.status.code(), Some(0), "fastapi callers: {}", stderr_text(&out));
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("fastapi json");
    let callers = json_callers(&val);
    assert!(
        callers.iter().any(|c| c == "frontend/items.ts"),
        "wrapper caller missing: {val}"
    );
    assert!(
        callers.iter().any(|c| c == "frontend/axios_items.ts"),
        "axios.get caller missing: {val}"
    );
}

#[test]
fn multihop_django_include_stitches_nested_prefixes() {
    let scratch = Scratch::new("django-multihop");
    write_file(
        &scratch.path.join("urls.py"),
        "urlpatterns = [path('api/', include('sub.urls'))]\n",
    );
    write_file(
        &scratch.path.join("sub/urls.py"),
        "urlpatterns = [path('v2/', include('tags.urls'))]\n",
    );
    write_file(
        &scratch.path.join("tags/urls.py"),
        "urlpatterns = [path('labels/', LabelView.as_view())]\n",
    );
    write_file(
        &scratch.path.join("tags/views.py"),
        "class LabelView:\n    pass\n",
    );
    write_file(
        &scratch.path.join("ui/labels.ts"),
        "export function load() { return fetch('/api/v2/labels/'); }\n",
    );
    index(&scratch.path);
    let out = query(&scratch.path, &["callers", "--path", "/api/v2/labels/42", "--json"]);
    assert_eq!(out.status.code(), Some(0), "multihop callers: {}", stderr_text(&out));
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("multihop json");
    assert!(
        json_callers(&val).iter().any(|c| c == "ui/labels.ts"),
        "multihop caller missing: {val}"
    );
}

#[test]
fn vite_tsconfig_references_query_suffixes_and_longest_prefix_paths_resolve() {
    let scratch = Scratch::new("vite-refs");
    write_file(
        &scratch.path.join("tsconfig.json"),
        r#"{"files":[],"references":[{"path":"./tsconfig.app.json"}]}"#,
    );
    write_file(
        &scratch.path.join("tsconfig.app.json"),
        r#"{"compilerOptions":{"paths":{"@/*":["./src/*"],"@/ui/*":["./src/design/*"]}}}"#,
    );
    write_file(&scratch.path.join("src/design/button.ts"), "export const Btn = 1;\n");
    write_file(&scratch.path.join("src/ui/button.ts"), "export const Wrong = 0;\n");
    write_file(&scratch.path.join("src/worker.ts"), "export const w = 1;\n");
    write_file(
        &scratch.path.join("src/app.ts"),
        "import { Btn } from '@/ui/button';\nimport W from './worker?worker';\nexport { Btn, W };\n",
    );
    index(&scratch.path);

    let btn = query(&scratch.path, &["importers", "src/design/button.ts"]);
    assert_eq!(btn.stdout, b"1  src/app.ts\n", "longest prefix alias should win");
    let worker = query(&scratch.path, &["importers", "src/worker.ts"]);
    assert_eq!(worker.stdout, b"1  src/app.ts\n", "?worker suffix should resolve");
}

#[test]
fn zero_edge_entry_file_and_deleted_absolute_path_report_cleanly() {
    let scratch = Scratch::new("zero-edge");
    write_file(&scratch.path.join("src/page.tsx"), "export default function Page() { return null; }\n");
    write_file(&scratch.path.join("src/util.ts"), "export const x = 1;\n");
    write_file(&scratch.path.join("src/main.ts"), "import { x } from './util';\nconsole.log(x);\n");
    index(&scratch.path);

    let zero_imp = query(&scratch.path, &["importers", "src/page.tsx"]);
    assert_eq!(zero_imp.status.code(), Some(0));
    let imp_err = stderr_text(&zero_imp);
    assert!(
        imp_err.contains("no importers for 'src/page.tsx': nothing imports it"),
        "zero-edge analyzed file should not say not in index: {imp_err}"
    );
    let zero_dep = query(&scratch.path, &["deps", "src/page.tsx"]);
    let dep_err = stderr_text(&zero_dep);
    assert!(
        dep_err.contains("no dependencies for 'src/page.tsx'"),
        "zero-edge deps miss: {dep_err}"
    );

    // Stem suggestion for wrong extension:
    let wrong_ext = query(&scratch.path, &["importers", "src/page.ts"]);
    let ext_err = stderr_text(&wrong_ext);
    assert!(
        ext_err.contains("similar indexed paths:") && ext_err.contains("src/page.tsx"),
        "stem suggestion missing: {ext_err}"
    );

    // Absolute path to a deleted file still normalizes and answers from the index:
    let deleted = scratch.path.join("src/util.ts");
    std::fs::remove_file(&deleted).unwrap();
    let del_out = query(&scratch.path, &["importers", &deleted.to_string_lossy()]);
    assert_eq!(del_out.status.code(), Some(0), "deleted abs path exit: {}", stderr_text(&del_out));
    assert_eq!(del_out.stdout, b"1  src/main.ts\n");
}

#[test]
fn index_run_warns_only_for_generated_codebase_map() {
    let scratch = copy_fixture("tier1");
    let map_run = codearch(&[
        std::ffi::OsString::from("--map"),
        scratch.path.as_os_str().to_os_string(),
    ]);
    assert_eq!(map_run.status.code(), Some(0), "map run: {}", stderr_text(&map_run));
    assert!(scratch.path.join("CODEBASE.md").is_file());

    let idx_run = codearch(&[scratch.path.as_os_str().to_os_string()]);
    assert_eq!(idx_run.status.code(), Some(0), "index run: {}", stderr_text(&idx_run));
    let stdout = String::from_utf8(idx_run.stdout).expect("utf-8");
    assert!(
        stdout.contains("CODEBASE.md is from an earlier run and is no longer updated"),
        "expected stale map notice in stdout:\n{stdout}"
    );

    // Hand-written CODEBASE.md must not trigger the stale-map notice.
    write_file(&scratch.path.join("CODEBASE.md"), "# Architecture Notes\n\nManual doc.\n");
    let manual_run = codearch(&[scratch.path.as_os_str().to_os_string()]);
    assert_eq!(manual_run.status.code(), Some(0));
    let manual_stdout = String::from_utf8(manual_run.stdout).expect("utf-8");
    assert!(
        !manual_stdout.contains("CODEBASE.md is from an earlier run"),
        "unexpected stale map notice for manual file:\n{manual_stdout}"
    );
}

#[test]
fn impact_cli_bridges_xlang_routes_tests_only_and_git_diff() {
    let scratch = copy_fixture("xlang");
    write_file(
        &scratch.path.join("frontend/list.test.ts"),
        "import { renderUsers } from './list';\nexport const check = renderUsers;\n",
    );
    index(&scratch.path);

    let out = query(&scratch.path, &["impact", "backend/db.py", "--json"]);
    assert_eq!(out.status.code(), Some(0), "impact json: {}", stderr_text(&out));
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("impact json");
    assert_eq!(val["changed"], serde_json::json!(["backend/db.py"]));
    assert_eq!(
        val["affected_tests"],
        serde_json::json!([{"path": "frontend/list.test.ts", "depth": 4}])
    );
    assert_eq!(val["affected_routes"][0]["view"], "users");

    let tests_only = query(&scratch.path, &["impact", "backend/db.py", "--tests-only"]);
    assert_eq!(tests_only.status.code(), Some(0));
    assert_eq!(tests_only.stdout, b"frontend/list.test.ts\n");

    // Verify zero-arg / --diff mode inside a real git repository.
    let git = |args: &[&str]| {
        let status = Command::new("git").arg("-C").arg(&scratch.path).args(args).status().unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-m", "initial"]);

    write_file(
        &scratch.path.join("backend/db.py"),
        "def list_users():\n    return [{'id': 1}]\n",
    );
    let diff_out = query(&scratch.path, &["impact", "--diff", "--tests-only", "--refresh"]);
    assert_eq!(diff_out.status.code(), Some(0), "impact --diff: {}", stderr_text(&diff_out));
    assert_eq!(diff_out.stdout, b"frontend/list.test.ts\n");
}

#[test]
fn express_and_hono_mounted_routes_connect_to_frontend_callers_and_impact() {
    let scratch = Scratch::new("ts-express-hono");
    write_file(
        &scratch.path.join("server/users.ts"),
        "import { Router } from 'express';\n\
         export const usersRouter = Router();\n\
         export function listUsers(req: any, res: any) { return res.json([]); }\n\
         usersRouter.get('/', listUsers);\n",
    );
    write_file(
        &scratch.path.join("server/app.ts"),
        "import express from 'express';\n\
         import { usersRouter } from './users';\n\
         const app = express();\n\
         app.use('/api/v1/users', usersRouter);\n",
    );
    write_file(
        &scratch.path.join("server/hono_orders.ts"),
        "import { Hono } from 'hono';\n\
         const api = new Hono().basePath('/api/v2');\n\
         api.get('/orders', (c) => c.json([]));\n",
    );
    write_file(
        &scratch.path.join("web/users.ts"),
        "export function fetchUsers() { return fetch('/api/v1/users'); }\n",
    );
    write_file(
        &scratch.path.join("web/users.test.ts"),
        "import { fetchUsers } from './users';\nexport const t = fetchUsers;\n",
    );
    write_file(
        &scratch.path.join("web/orders.ts"),
        "export function fetchOrders() { return fetch('/api/v2/orders'); }\n",
    );
    index(&scratch.path);

    let by_view = query(&scratch.path, &["callers", "listUsers", "--json"]);
    assert_eq!(by_view.status.code(), Some(0), "express callers: {}", stderr_text(&by_view));
    let val: serde_json::Value = serde_json::from_slice(&by_view.stdout).expect("express json");
    assert_eq!(json_callers(&val), vec!["web/users.ts"]);

    let hono_out = query(&scratch.path, &["callers", "--path", "/api/v2/orders", "--json"]);
    assert_eq!(hono_out.status.code(), Some(0), "hono callers: {}", stderr_text(&hono_out));
    let hono_val: serde_json::Value = serde_json::from_slice(&hono_out.stdout).expect("hono json");
    assert_eq!(json_callers(&hono_val), vec!["web/orders.ts"]);

    // Full-stack JS/TS impact: editing Express handler reaches frontend test via route.
    let imp = query(&scratch.path, &["impact", "server/users.ts", "--tests-only"]);
    assert_eq!(imp.status.code(), Some(0), "express impact: {}", stderr_text(&imp));
    assert_eq!(imp.stdout, b"web/users.test.ts\n");
}

#[test]
fn nextjs_app_router_and_nestjs_controller_routes_connect() {
    let scratch = Scratch::new("ts-next-nest");
    write_file(
        &scratch.path.join("app/api/orders/[id]/route.ts"),
        "export async function GET() { return Response.json({ ok: true }); }\n",
    );
    write_file(
        &scratch.path.join("pages/api/health.ts"),
        "export default function handler(req: any, res: any) { res.status(200).end(); }\n",
    );
    write_file(
        &scratch.path.join("src/billing.controller.ts"),
        "import { Controller, Post } from '@nestjs/common';\n\
         @Controller('api/billing')\n\
         export class BillingController {\n\
           @Post('charge')\n\
           charge() { return { ok: true }; }\n\
         }\n",
    );
    write_file(
        &scratch.path.join("components/order.ts"),
        "export function loadOrder(id: string) { return fetch(`/api/orders/${id}`); }\n",
    );
    write_file(
        &scratch.path.join("components/status.ts"),
        "export function checkHealth() { return fetch('/api/health'); }\n",
    );
    write_file(
        &scratch.path.join("components/checkout.ts"),
        "export function pay() { return fetch('/api/billing/charge', { method: 'POST' }); }\n",
    );
    index(&scratch.path);

    let next_app = query(&scratch.path, &["callers", "--path", "/api/orders/42", "--json"]);
    assert_eq!(next_app.status.code(), Some(0), "next app callers: {}", stderr_text(&next_app));
    let next_val: serde_json::Value = serde_json::from_slice(&next_app.stdout).expect("next json");
    assert_eq!(json_callers(&next_val), vec!["components/order.ts"]);

    let next_pages = query(&scratch.path, &["callers", "--path", "/api/health", "--json"]);
    assert_eq!(next_pages.status.code(), Some(0), "next pages callers: {}", stderr_text(&next_pages));
    let pages_val: serde_json::Value = serde_json::from_slice(&next_pages.stdout).expect("pages json");
    assert_eq!(json_callers(&pages_val), vec!["components/status.ts"]);

    let nest = query(&scratch.path, &["callers", "BillingController.charge", "--json"]);
    assert_eq!(nest.status.code(), Some(0), "nest callers: {}", stderr_text(&nest));
    let nest_val: serde_json::Value = serde_json::from_slice(&nest.stdout).expect("nest json");
    assert_eq!(json_callers(&nest_val), vec!["components/checkout.ts"]);
}

#[test]
fn importers_and_impact_limit_caps_output_and_preserves_tests_only_stdout() {
    let scratch = Scratch::new("limit-cap");
    write_file(&scratch.path.join("src/core.ts"), "export const x = 1;\n");
    write_file(&scratch.path.join("src/a.ts"), "import { x } from './core'; export const a = x;\n");
    write_file(&scratch.path.join("src/b.ts"), "import { x } from './core'; export const b = x;\n");
    write_file(&scratch.path.join("src/a.test.ts"), "import { a } from './a'; export const t1 = a;\n");
    write_file(&scratch.path.join("src/b.test.ts"), "import { b } from './b'; export const t2 = b;\n");
    index(&scratch.path);

    let imp = query(&scratch.path, &["importers", "src/core.ts", "--limit", "1", "--json"]);
    assert_eq!(imp.status.code(), Some(0), "importers limit: {}", stderr_text(&imp));
    let imp_val: serde_json::Value = serde_json::from_slice(&imp.stdout).expect("importers limit json");
    assert_eq!(imp_val["importers"].as_array().expect("importers array").len(), 1);
    assert_eq!(imp_val["total"], 4);
    assert_eq!(imp_val["truncated"], true);

    let impact_json = query(&scratch.path, &["impact", "src/core.ts", "--limit", "1", "--json"]);
    assert_eq!(impact_json.status.code(), Some(0), "impact limit json: {}", stderr_text(&impact_json));
    let val: serde_json::Value = serde_json::from_slice(&impact_json.stdout).expect("impact limit json");
    assert_eq!(val["affected_source"].as_array().expect("source array").len(), 1);
    assert_eq!(val["affected_tests"].as_array().expect("tests array").len(), 1);
    assert_eq!(val["total_source"], 2);
    assert_eq!(val["total_tests"], 2);
    assert_eq!(val["truncated"], true);

    let impact_tests = query(&scratch.path, &["impact", "src/core.ts", "--limit", "1", "--tests-only"]);
    assert_eq!(impact_tests.status.code(), Some(0), "impact limit tests-only: {}", stderr_text(&impact_tests));
    assert_eq!(impact_tests.stdout, b"src/a.test.ts\n");
}

#[test]
fn symbol_importers_traces_ts_and_python_barrels_and_filters_noise() {
    let scratch = Scratch::new("symbol-barrels");
    // TypeScript multi-hop barrel with alias rename, wildcard re-export, namespace re-export,
    // two-step import+export, default export, and unrelated consumers.
    write_file(
        &scratch.path.join("src/auth/token.ts"),
        "export function signToken(id: string) { return id; }\n\
         export function verifyToken(tok: string) { return tok.length > 0; }\n",
    );
    write_file(
        &scratch.path.join("src/auth/index.ts"),
        "export { signToken as makeJwt, verifyToken } from './token';\n",
    );
    write_file(
        &scratch.path.join("src/auth/all.ts"),
        "export * from './index';\n",
    );
    write_file(
        &scratch.path.join("src/auth/two_step.ts"),
        "import { signToken } from './token';\n\
         export { signToken as issueToken };\n",
    );
    write_file(
        &scratch.path.join("src/routes/login.ts"),
        "import { makeJwt } from '../auth/all';\n\
         export const runLogin = () => makeJwt('u1');\n",
    );
    write_file(
        &scratch.path.join("src/routes/issue.ts"),
        "import { issueToken } from '../auth/two_step';\n\
         export const runIssue = () => issueToken('u2');\n",
    );
    write_file(
        &scratch.path.join("src/routes/profile.ts"),
        "import { verifyToken } from '../auth';\n\
         export const checkProfile = () => verifyToken('x');\n",
    );
    write_file(
        &scratch.path.join("src/app.ts"),
        "import { runLogin } from './routes/login';\n\
         export const start = runLogin;\n",
    );

    // Python package barrel (__init__.py) with alias and unrelated consumer.
    write_file(
        &scratch.path.join("pkg/crypto.py"),
        "def sign_token(uid):\n    return uid\n\ndef verify_token(tok):\n    return bool(tok)\n",
    );
    write_file(
        &scratch.path.join("pkg/__init__.py"),
        "from .crypto import sign_token as make_jwt, verify_token\n",
    );
    write_file(
        &scratch.path.join("app/login.py"),
        "from pkg import make_jwt\n\ndef handle():\n    return make_jwt('1')\n",
    );
    write_file(
        &scratch.path.join("app/profile.py"),
        "from pkg import verify_token\n\ndef check():\n    return verify_token('x')\n",
    );

    index(&scratch.path);

    let ts_out = query(&scratch.path, &["importers", "src/auth/token.ts", "--symbol", "signToken", "--json"]);
    assert_eq!(ts_out.status.code(), Some(0), "ts symbol importers: {}", stderr_text(&ts_out));
    let ts_val: serde_json::Value = serde_json::from_slice(&ts_out.stdout).expect("ts symbol json");
    assert_eq!(ts_val["symbol"], "signToken");
    let ts_paths: Vec<&str> = ts_val["importers"]
        .as_array()
        .expect("importers array")
        .iter()
        .filter_map(|v| v["path"].as_str())
        .collect();
    assert!(ts_paths.contains(&"src/auth/index.ts"), "missing barrel index: {ts_paths:?}");
    assert!(ts_paths.contains(&"src/auth/all.ts"), "missing wildcard barrel: {ts_paths:?}");
    assert!(ts_paths.contains(&"src/auth/two_step.ts"), "missing two-step barrel: {ts_paths:?}");
    assert!(ts_paths.contains(&"src/routes/login.ts"), "missing aliased consumer: {ts_paths:?}");
    assert!(ts_paths.contains(&"src/routes/issue.ts"), "missing two-step consumer: {ts_paths:?}");
    assert!(!ts_paths.contains(&"src/routes/profile.ts"), "unrelated barrel consumer leaked: {ts_paths:?}");
    assert!(!ts_paths.contains(&"src/app.ts"), "transitive non-symbol importer leaked: {ts_paths:?}");

    let py_out = query(&scratch.path, &["importers", "pkg/crypto.py", "--symbol", "sign_token", "--json"]);
    assert_eq!(py_out.status.code(), Some(0), "py symbol importers: {}", stderr_text(&py_out));
    let py_val: serde_json::Value = serde_json::from_slice(&py_out.stdout).expect("py symbol json");
    let py_paths: Vec<&str> = py_val["importers"]
        .as_array()
        .expect("py importers array")
        .iter()
        .filter_map(|v| v["path"].as_str())
        .collect();
    assert_eq!(py_paths, vec!["pkg/__init__.py", "app/login.py"]);
}

#[test]
fn cycles_and_check_cli_enforce_boundaries_and_exit_codes() {
    let scratch = Scratch::new("cycles-check");
    write_file(
        &scratch.path.join("src/ui/page.ts"),
        "import { helper } from './helper';\nimport { query } from '../db/client';\nexport const page = () => helper() + query();\n",
    );
    write_file(
        &scratch.path.join("src/ui/helper.ts"),
        "import { page } from './page';\nexport const helper = () => page;\n",
    );
    write_file(
        &scratch.path.join("src/db/client.ts"),
        "export const query = () => 1;\n",
    );
    write_file(
        &scratch.path.join(".codearch.toml"),
        "max_cycles = 0\n\n[[deny]]\nfrom = \"src/ui/**\"\nto = \"src/db/**\"\nreason = \"UI must go through service layer\"\n",
    );
    index(&scratch.path);

    let cyc = query(&scratch.path, &["cycles", "--json"]);
    assert_eq!(cyc.status.code(), Some(0), "cycles exit: {}", stderr_text(&cyc));
    let cyc_val: serde_json::Value = serde_json::from_slice(&cyc.stdout).expect("cycles json");
    assert_eq!(cyc_val["count"], 1);
    assert_eq!(cyc_val["cycles"], serde_json::json!([["src/ui/helper.ts", "src/ui/page.ts", "src/ui/helper.ts"]]));

    let cyc_clean = query(&scratch.path, &["cycles", "src/db/client.ts"]);
    assert_eq!(cyc_clean.status.code(), Some(0), "cycles clean exit");
    assert_eq!(cyc_clean.stdout, b"");
    assert!(stderr_text(&cyc_clean).contains("no import cycles involving 'src/db/client.ts'"));

    // Check fails with exit code 1 when boundary or max_cycles violated.
    let fail = query(&scratch.path, &["check", "--json"]);
    assert_eq!(fail.status.code(), Some(1), "check fail exit: {}", stderr_text(&fail));
    let fail_val: serde_json::Value = serde_json::from_slice(&fail.stdout).expect("check fail json");
    assert_eq!(fail_val["ok"], false);
    assert_eq!(fail_val["violations"].as_array().expect("violations").len(), 1);
    assert_eq!(fail_val["violations"][0]["from"], "src/ui/page.ts");
    assert_eq!(fail_val["violations"][0]["to"], "src/db/client.ts");
    assert_eq!(fail_val["cycle_limit_exceeded"], true);

    // Fix the violation and cycle, re-run with --refresh, check must exit 0.
    write_file(
        &scratch.path.join("src/ui/page.ts"),
        "import { helper } from './helper';\nexport const page = () => helper();\n",
    );
    write_file(
        &scratch.path.join("src/ui/helper.ts"),
        "export const helper = () => 42;\n",
    );
    let pass = query(&scratch.path, &["check", "--refresh", "--json"]);
    assert_eq!(pass.status.code(), Some(0), "check pass exit: {}", stderr_text(&pass));
    let pass_val: serde_json::Value = serde_json::from_slice(&pass.stdout).expect("check pass json");
    assert_eq!(pass_val["ok"], true);
    assert_eq!(pass_val["violations"].as_array().expect("violations").len(), 0);
    assert_eq!(pass_val["cycle_limit_exceeded"], false);
}

#[test]
fn root_index_json_is_machine_parseable_and_deps_limit_truncates() {
    let scratch = copy_fixture("mono");
    let out = codearch(&[scratch.path.as_os_str().to_os_string(), "--json".into()]);
    assert_eq!(out.status.code(), Some(0), "root json exit: {}", stderr_text(&out));
    let stdout = String::from_utf8(out.stdout.clone()).expect("utf8");
    assert!(!stdout.contains("Analyzing repository"), "decorative banner leaked: {stdout}");
    let val: serde_json::Value = serde_json::from_str(&stdout).expect("root index json");
    assert_eq!(val["files"], 5);
    assert_eq!(val["import_edges"], 3);

    let deps = query(&scratch.path, &["deps", "packages/web/src/index.ts", "--limit", "1", "--json"]);
    assert_eq!(deps.status.code(), Some(0), "deps limit exit: {}", stderr_text(&deps));
    let deps_val: serde_json::Value = serde_json::from_slice(&deps.stdout).expect("deps limit json");
    assert_eq!(deps_val["deps"].as_array().expect("deps array").len(), 1);
    assert_eq!(deps_val["total"], 2);
    assert_eq!(deps_val["truncated"], true);
}

#[test]
fn fastapi_openapi_sdk_methods_querykey_and_runtime_prefix() {
    let scratch = Scratch::new("fastapi-openapi");
    // Mirrors the official FastAPI + React full-stack template:
    // runtime prefix constant, 2-hop router mount, same-path CRUD verbs, hey-api SDK barrel, and React Query queryKey.
    write_file(
        &scratch.path.join("backend/app/core/config.py"),
        "class Settings:\n    API_V1_STR: str = '/api/v1'\nsettings = Settings()\n",
    );
    write_file(
        &scratch.path.join("backend/app/api/routes/items.py"),
        "from fastapi import APIRouter\n\
         router = APIRouter(prefix='/items', tags=['items'])\n\
         @router.get('/')\n\
         def read_items():\n    return []\n\
         @router.post('/')\n\
         def create_item():\n    return {}\n\
         @router.put('/{id}')\n\
         def update_item():\n    return {}\n\
         @router.delete('/{id}')\n\
         def delete_item():\n    return {}\n",
    );
    write_file(
        &scratch.path.join("backend/app/api/main.py"),
        "from fastapi import APIRouter\n\
         from app.api.routes import items\n\
         api_router = APIRouter()\n\
         api_router.include_router(items.router)\n",
    );
    write_file(
        &scratch.path.join("backend/app/main.py"),
        "from fastapi import FastAPI\n\
         from app.api.main import api_router\n\
         from app.core.config import settings\n\
         app = FastAPI()\n\
         app.include_router(api_router, prefix=settings.API_V1_STR)\n",
    );
    write_file(
        &scratch.path.join("frontend/src/client/sdk.gen.ts"),
        "import { OpenAPI } from './core/OpenAPI';\n\
         import { request as __request } from './core/request';\n\
         export class ItemsService {\n\
           public static readItems() { return __request(OpenAPI, { method: 'GET', url: '/api/v1/items/' }); }\n\
           public static createItem() { return __request(OpenAPI, { method: 'POST', url: '/api/v1/items/' }); }\n\
           public static updateItem() { return __request(OpenAPI, { method: 'PUT', url: '/api/v1/items/{id}' }); }\n\
           public static deleteItem() { return __request(OpenAPI, { method: 'DELETE', url: '/api/v1/items/{id}' }); }\n\
         }\n",
    );
    write_file(
        &scratch.path.join("frontend/src/client/index.ts"),
        "export * from './sdk.gen';\n",
    );
    write_file(
        &scratch.path.join("frontend/src/routes/_layout/items.tsx"),
        "import { ItemsService } from '../../client';\n\
         export function ItemsPage() { return ItemsService.readItems(); }\n",
    );
    write_file(
        &scratch.path.join("frontend/src/components/Items/AddItem.tsx"),
        "import { ItemsService } from '../../client';\n\
         export function AddItem(queryClient: any) {\n\
           ItemsService.createItem();\n\
           queryClient.invalidateQueries({ queryKey: ['items'] });\n\
         }\n",
    );
    write_file(
        &scratch.path.join("frontend/src/components/Items/EditItem.tsx"),
        "import { ItemsService } from '../../client';\n\
         export function EditItem(queryClient: any) {\n\
           ItemsService.updateItem();\n\
           queryClient.invalidateQueries({ queryKey: ['items'] });\n\
         }\n",
    );
    write_file(
        &scratch.path.join("frontend/src/components/Items/DeleteItem.tsx"),
        "import { ItemsService } from '../../client';\n\
         export function DeleteItem() { return ItemsService.deleteItem(); }\n",
    );
    index(&scratch.path);

    let read = query(&scratch.path, &["callers", "read_items", "--json"]);
    assert_eq!(read.status.code(), Some(0), "read_items: {}", stderr_text(&read));
    let read_val: serde_json::Value = serde_json::from_slice(&read.stdout).expect("read_items json");
    assert_eq!(json_callers(&read_val), vec!["frontend/src/routes/_layout/items.tsx"]);

    let create = query(&scratch.path, &["callers", "create_item", "--json"]);
    let create_val: serde_json::Value = serde_json::from_slice(&create.stdout).expect("create_item json");
    assert_eq!(json_callers(&create_val), vec!["frontend/src/components/Items/AddItem.tsx"]);

    let update = query(&scratch.path, &["callers", "update_item", "--json"]);
    let update_val: serde_json::Value = serde_json::from_slice(&update.stdout).expect("update_item json");
    assert_eq!(json_callers(&update_val), vec!["frontend/src/components/Items/EditItem.tsx"]);

    let del = query(&scratch.path, &["callers", "delete_item", "--json"]);
    let del_val: serde_json::Value = serde_json::from_slice(&del.stdout).expect("delete_item json");
    assert_eq!(json_callers(&del_val), vec!["frontend/src/components/Items/DeleteItem.tsx"]);

    // Full runtime-prefixed path lookup must return ONLY the collection routes (GET + POST on `/api/v1/items/`).
    let by_path = query(&scratch.path, &["callers", "--path", "/api/v1/items/", "--json"]);
    assert_eq!(by_path.status.code(), Some(0), "by_path: {}", stderr_text(&by_path));
    let by_path_val: serde_json::Value = serde_json::from_slice(&by_path.stdout).expect("by_path json");
    let path_views: Vec<&str> = by_path_val["matches"]
        .as_array()
        .expect("matches")
        .iter()
        .filter_map(|m| m["view"].as_str())
        .collect();
    assert_eq!(path_views, vec!["create_item", "read_items"]);
}

#[test]
fn fastapi_template_real_fixture_routes_and_callers() {
    let scratch = copy_fixture("fastapi_template");

    // Cold start with `--refresh` (no `.codearch/` yet) on the real FastAPI full-stack template files.
    let read = query(&scratch.path, &["callers", "read_items", "--refresh", "--json"]);
    assert_eq!(read.status.code(), Some(0), "read_items: {}", stderr_text(&read));
    let read_val: serde_json::Value = serde_json::from_slice(&read.stdout).expect("read_items json");
    assert_eq!(json_callers(&read_val), vec!["frontend/src/routes/_layout/items.tsx"]);

    // Full routes snapshot covering items, users, login, and zero-caller routes.
    assert_snapshot(&scratch.path, "fastapi_template", "routes.md");

    for (view, expected) in [
        ("create_item", vec!["frontend/src/components/Items/AddItem.tsx"]),
        ("update_item", vec!["frontend/src/components/Items/EditItem.tsx"]),
        ("delete_item", vec!["frontend/src/components/Items/DeleteItem.tsx"]),
        ("read_item", vec![]),
        ("create_user", vec!["frontend/src/components/Admin/AddUser.tsx"]),
        ("update_user", vec!["frontend/src/components/Admin/EditUser.tsx"]),
        ("read_user_me", vec!["frontend/src/hooks/useAuth.ts"]),
        ("register_user", vec!["frontend/src/hooks/useAuth.ts"]),
        ("login_access_token", vec!["frontend/src/hooks/useAuth.ts"]),
        ("read_users", vec![]),
        ("read_user_by_id", vec![]),
    ] {
        let out = query(&scratch.path, &["callers", view, "--json"]);
        assert_eq!(out.status.code(), Some(0), "{view}: {}", stderr_text(&out));
        let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("view json");
        assert_eq!(val["matches"].as_array().expect("matches").len(), 1, "{view}: {val}");
        assert_eq!(json_callers(&val), expected, "{view} callers: {val}");
    }

    let by_path = query(&scratch.path, &["callers", "--path", "/api/v1/items/", "--json"]);
    assert_eq!(by_path.status.code(), Some(0), "by_path: {}", stderr_text(&by_path));
    let by_path_val: serde_json::Value = serde_json::from_slice(&by_path.stdout).expect("by_path json");
    let by_path_pairs: Vec<(&str, Vec<&str>)> = by_path_val["matches"]
        .as_array()
        .expect("matches")
        .iter()
        .map(|m| {
            let v = m["view"].as_str().expect("view");
            let cs = m["callers"].as_array().expect("callers").iter().filter_map(|c| c.as_str()).collect();
            (v, cs)
        })
        .collect();
    assert_eq!(
        by_path_pairs,
        vec![
            ("create_item", vec!["frontend/src/components/Items/AddItem.tsx"]),
            ("read_items", vec!["frontend/src/routes/_layout/items.tsx"]),
        ]
    );

    // Nonexistent views still report a miss.
    let missing = query(&scratch.path, &["callers", "does_not_exist_view", "--json"]);
    assert_eq!(missing.status.code(), Some(0));
    let missing_val: serde_json::Value = serde_json::from_slice(&missing.stdout).expect("missing json");
    assert!(
        missing_val["message"]
            .as_str()
            .is_some_and(|m| m.contains("no route in the index names this view 'does_not_exist_view'")),
        "missing view message: {missing_val}"
    );
}

#[test]
fn type_only_ts_cycles_are_excluded_by_default_and_included_with_flag() {
    let scratch = Scratch::new("type-only-cycles");
    write_file(
        &scratch.path.join("src/constants.ts"),
        "import type { Config } from './types';\nexport const DEF = 1;\nexport type Seen = Config;\n",
    );
    write_file(
        &scratch.path.join("src/types.ts"),
        "import type { DEF } from './constants';\nexport interface Config { n: typeof DEF; }\n",
    );
    write_file(&scratch.path.join(".codearch.toml"), "max_cycles = 0\n");
    index(&scratch.path);

    let cyc = query(&scratch.path, &["cycles", "--json"]);
    assert_eq!(cyc.status.code(), Some(0));
    let cyc_val: serde_json::Value = serde_json::from_slice(&cyc.stdout).expect("cycles json");
    assert_eq!(cyc_val["count"], 0);

    let chk = query(&scratch.path, &["check", "--json"]);
    assert_eq!(chk.status.code(), Some(0), "check should ignore type-only cycles by default: {}", stderr_text(&chk));
    let chk_val: serde_json::Value = serde_json::from_slice(&chk.stdout).expect("check json");
    assert_eq!(chk_val["ok"], true);

    let cyc_types = query(&scratch.path, &["cycles", "--include-types", "--json"]);
    assert_eq!(cyc_types.status.code(), Some(0));
    let cyc_types_val: serde_json::Value = serde_json::from_slice(&cyc_types.stdout).expect("cycles include-types json");
    assert_eq!(cyc_types_val["count"], 1);

    let chk_types = query(&scratch.path, &["check", "--include-types", "--json"]);
    assert_eq!(chk_types.status.code(), Some(1));
    let chk_types_val: serde_json::Value = serde_json::from_slice(&chk_types.stdout).expect("check include-types json");
    assert_eq!(chk_types_val["ok"], false);
    assert_eq!(chk_types_val["cycle_limit_exceeded"], true);
}

#[test]
fn help_lists_non_empty_descriptions_for_every_subcommand() {
    let out = codearch(&["--help".into()]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).expect("help utf8");
    for sub in ["importers", "deps", "callers", "impact", "cycles", "check", "broken-imports", "api-mismatches", "mcp", "setup", "agents"] {
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with(sub) && l.trim_start()[sub.len()..].starts_with(' '))
            .unwrap_or_else(|| panic!("missing subcommand '{sub}' description in:\n{text}"));
        assert!(
            line.trim_start()[sub.len()..].trim().len() >= 10,
            "subcommand '{sub}' has empty/too-short description: '{line}'"
        );
    }
}

#[test]
fn go_gin_chi_net_http_routes_imports_and_symbol_callers() {
    let scratch = Scratch::new("go-fullstack");
    write_file(
        &scratch.path.join("go.mod"),
        "module github.com/acme/shop\n\ngo 1.22\n\nrequire (\n\tgithub.com/gin-gonic/gin v1.10.0\n\tgithub.com/go-chi/chi/v5 v5.1.0\n)\n",
    );
    write_file(
        &scratch.path.join("internal/auth/token.go"),
        "package auth\n\nfunc VerifyToken(tok string) bool { return tok != \"\" }\n",
    );
    write_file(
        &scratch.path.join("internal/auth/roles.go"),
        "package auth\n\nfunc IsAdmin(role string) bool { return role == \"admin\" }\n",
    );
    write_file(
        &scratch.path.join("internal/auth/token_test.go"),
        "package auth\n\nimport \"testing\"\n\nfunc TestVerifyToken(t *testing.T) { _ = VerifyToken(\"ok\") }\n",
    );
    write_file(
        &scratch.path.join("internal/handlers/items.go"),
        "package handlers\n\nimport \"github.com/acme/shop/internal/auth\"\n\n\
         func ListItems() { _ = auth.VerifyToken(\"x\") }\n\
         func CreateItem() {}\n\
         func UpdateItem() {}\n\
         func DeleteItem() {}\n\
         func ListOrders() {}\n\
         func HealthCheck() {}\n",
    );
    write_file(
        &scratch.path.join("cmd/server/main.go"),
        "package main\n\nimport (\n\t\"net/http\"\n\t\"github.com/acme/shop/internal/handlers\"\n\t\"github.com/gin-gonic/gin\"\n\t\"github.com/go-chi/chi/v5\"\n)\n\n\
         func main() {\n\
           r := gin.Default()\n\
           v1 := r.Group(\"/api/v1\")\n\
           items := v1.Group(\"/items\")\n\
           items.GET(\"/\", handlers.ListItems)\n\
           items.POST(\"/\", handlers.CreateItem)\n\
           items.PUT(\"/:id\", handlers.UpdateItem)\n\
           items.DELETE(\"/:id\", handlers.DeleteItem)\n\
           mux := http.NewServeMux()\n\
           mux.HandleFunc(\"GET /api/v1/health\", handlers.HealthCheck)\n\
           cr := chi.NewRouter()\n\
           cr.Route(\"/api/v1/orders\", func(r chi.Router) {\n\
             r.Get(\"/\", handlers.ListOrders)\n\
           })\n\
         }\n",
    );
    write_file(
        &scratch.path.join("web/src/items.ts"),
        "export const loadItems = () => fetch('/api/v1/items/');\n",
    );
    write_file(
        &scratch.path.join("web/src/addItem.ts"),
        "export const addItem = (body: any) => fetch('/api/v1/items/', { method: 'POST', body });\n",
    );
    write_file(
        &scratch.path.join("web/src/editItem.ts"),
        "export const editItem = (id: string) => fetch(`/api/v1/items/${id}`, { method: 'PUT' });\n",
    );
    write_file(
        &scratch.path.join("web/src/orders.ts"),
        "export const loadOrders = () => fetch('/api/v1/orders/');\n",
    );
    index(&scratch.path);

    // Symbol-targeted Go package import: `handlers/items.go` uses `auth.VerifyToken` (token.go), NOT roles.go.
    let tok_imp = query(&scratch.path, &["importers", "internal/auth/token.go", "--symbol", "VerifyToken", "--json"]);
    assert_eq!(tok_imp.status.code(), Some(0), "go token importers: {}", stderr_text(&tok_imp));
    let tok_val: serde_json::Value = serde_json::from_slice(&tok_imp.stdout).expect("go token json");
    let tok_paths: Vec<&str> = tok_val["importers"].as_array().expect("arr").iter().filter_map(|i| i["path"].as_str()).collect();
    assert!(tok_paths.contains(&"internal/handlers/items.go"), "missing handler importer: {tok_val}");

    let roles_imp = query(&scratch.path, &["importers", "internal/auth/roles.go", "--json"]);
    let roles_val: serde_json::Value = serde_json::from_slice(&roles_imp.stdout).expect("go roles json");
    let roles_paths: Vec<&str> = roles_val["importers"].as_array().expect("arr").iter().filter_map(|i| i["path"].as_str()).collect();
    assert!(!roles_paths.contains(&"internal/handlers/items.go"), "roles.go should not be falsely imported by items.go: {roles_val}");

    // White-box Go test impact.
    let imp = query(&scratch.path, &["impact", "internal/auth/token.go", "--tests-only"]);
    assert_eq!(imp.status.code(), Some(0), "go impact: {}", stderr_text(&imp));
    assert_eq!(imp.stdout, b"internal/auth/token_test.go\n");

    // Cross-language Go -> TS route callers across Gin, Chi, and net/http (including zero-caller retention).
    for (view, expected) in [
        ("ListItems", vec!["web/src/items.ts"]),
        ("CreateItem", vec!["web/src/addItem.ts"]),
        ("UpdateItem", vec!["web/src/editItem.ts"]),
        ("DeleteItem", vec![]),
        ("ListOrders", vec!["web/src/orders.ts"]),
        ("HealthCheck", vec![]),
    ] {
        let out = query(&scratch.path, &["callers", view, "--json"]);
        assert_eq!(out.status.code(), Some(0), "go {view}: {}", stderr_text(&out));
        let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("go callers json");
        assert_eq!(val["matches"].as_array().expect("matches").len(), 1, "go {view}: {val}");
        assert_eq!(json_callers(&val), expected, "go {view} callers: {val}");
    }

    let by_path = query(&scratch.path, &["callers", "--path", "/api/v1/items/", "--json"]);
    assert_eq!(by_path.status.code(), Some(0), "go by_path: {}", stderr_text(&by_path));
    let by_path_val: serde_json::Value = serde_json::from_slice(&by_path.stdout).expect("go by_path json");
    let views: Vec<&str> = by_path_val["matches"].as_array().expect("m").iter().filter_map(|m| m["view"].as_str()).collect();
    assert_eq!(views, vec!["CreateItem", "ListItems"]);
}

#[test]
fn rust_axum_actix_routes_and_pub_use_barrel_importers() {
    let scratch = Scratch::new("rust-fullstack");
    write_file(
        &scratch.path.join("Cargo.toml"),
        "[package]\nname = \"shop-api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\naxum = \"0.8\"\nactix-web = \"4\"\n",
    );
    write_file(
        &scratch.path.join("src/models/item.rs"),
        "pub struct Item { pub id: u64 }\n",
    );
    write_file(
        &scratch.path.join("src/models/mod.rs"),
        "mod item;\npub use item::Item;\n",
    );
    write_file(
        &scratch.path.join("src/routes/items.rs"),
        "use axum::{Router, routing::{get, put}};\nuse crate::models::Item;\n\n\
         pub async fn read_items() -> Vec<Item> { Vec::new() }\n\
         pub async fn create_item() {}\n\
         pub async fn update_item() {}\n\
         pub async fn delete_item() {}\n\n\
         #[get(\"/api/v1/status\")]\n\
         pub async fn status() {}\n\n\
         pub fn router() -> Router {\n\
           Router::new()\n\
             .route(\"/\", get(read_items).post(create_item))\n\
             .route(\"/{id}\", put(update_item).delete(delete_item))\n\
         }\n",
    );
    write_file(
        &scratch.path.join("src/routes/mod.rs"),
        "pub mod items;\n",
    );
    write_file(
        &scratch.path.join("src/lib.rs"),
        "pub mod models;\npub mod routes;\n\n\
         pub fn app() -> axum::Router {\n\
           axum::Router::new().nest(\"/api/v1/items\", routes::items::router())\n\
         }\n",
    );
    write_file(
        &scratch.path.join("tests/api_test.rs"),
        "use shop_api::models::Item;\n\n#[test]\nfn builds() { let _ = Item { id: 1 }; }\n",
    );
    write_file(
        &scratch.path.join("web/items.ts"),
        "export const list = () => fetch('/api/v1/items/');\n",
    );
    write_file(
        &scratch.path.join("web/create.ts"),
        "export const create = () => fetch('/api/v1/items/', { method: 'POST' });\n",
    );
    write_file(
        &scratch.path.join("web/update.ts"),
        "export const update = (id: string) => fetch(`/api/v1/items/${id}`, { method: 'PUT' });\n",
    );
    write_file(
        &scratch.path.join("web/status.ts"),
        "export const checkStatus = () => fetch('/api/v1/status');\n",
    );
    index(&scratch.path);

    // Rust `pub use` barrel tracing: `src/models/item.rs::Item` -> `src/models/mod.rs` -> `src/routes/items.rs` & `tests/api_test.rs`.
    let sym = query(&scratch.path, &["importers", "src/models/item.rs", "--symbol", "Item", "--json"]);
    assert_eq!(sym.status.code(), Some(0), "rust sym importers: {}", stderr_text(&sym));
    let sym_val: serde_json::Value = serde_json::from_slice(&sym.stdout).expect("rust sym json");
    let sym_paths: Vec<&str> = sym_val["importers"].as_array().expect("arr").iter().filter_map(|i| i["path"].as_str()).collect();
    assert!(sym_paths.contains(&"src/models/mod.rs"), "missing barrel: {sym_val}");
    assert!(sym_paths.contains(&"src/routes/items.rs"), "missing route consumer: {sym_val}");
    assert!(sym_paths.contains(&"tests/api_test.rs"), "missing integration test: {sym_val}");

    // Impact reaches integration test through crate-name import (`shop_api::models::Item`).
    let imp = query(&scratch.path, &["impact", "src/models/item.rs", "--tests-only"]);
    assert_eq!(imp.status.code(), Some(0), "rust impact: {}", stderr_text(&imp));
    assert_eq!(imp.stdout, b"tests/api_test.rs\n");

    // Cross-language Rust (Axum nested + Actix attribute) -> TS callers.
    for (view, expected) in [
        ("read_items", vec!["web/items.ts"]),
        ("create_item", vec!["web/create.ts"]),
        ("update_item", vec!["web/update.ts"]),
        ("delete_item", vec![]),
        ("status", vec!["web/status.ts"]),
    ] {
        let out = query(&scratch.path, &["callers", view, "--json"]);
        assert_eq!(out.status.code(), Some(0), "rust {view}: {}", stderr_text(&out));
        let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("rust callers json");
        assert_eq!(val["matches"].as_array().expect("matches").len(), 1, "rust {view}: {val}");
        assert_eq!(json_callers(&val), expected, "rust {view} callers: {val}");
    }
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn commit_all(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);
}

fn json_of(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("json: {e}; stdout: {}; stderr: {}", String::from_utf8_lossy(&out.stdout), stderr_text(out)))
}

fn paths_at(value: &serde_json::Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("missing {key} in {value}"))
        .iter()
        .map(|item| item["path"].as_str().expect("path").to_string())
        .collect()
}

#[test]
fn impact_reports_importers_of_deleted_files_in_every_language() {
    let scratch = Scratch::new("deleted");
    let root = &scratch.path;
    write_file(&root.join("web/util.ts"), "export const hot = 1;\n");
    write_file(&root.join("web/a.ts"), "import { hot } from './util';\nexport const a = hot;\n");
    write_file(&root.join("web/a.test.ts"), "import { a } from './a';\nexport const check = a;\n");
    write_file(&root.join("web/util.test.ts"), "import { hot } from './util';\nexport const check = hot;\n");
    write_file(&root.join("helper.py"), "def run():\n    return 1\n");
    write_file(&root.join("job.py"), "import helper\n\nhelper.run()\n");
    write_file(&root.join("pkg/__init__.py"), "");
    write_file(&root.join("pkg/member.py"), "VALUE = 1\n");
    write_file(&root.join("use_member.py"), "from pkg import member\n\nprint(member.VALUE)\n");
    write_file(&root.join("go.mod"), "module example.com/app\n\ngo 1.22\n");
    write_file(&root.join("store/store.go"), "package store\n\nfunc Open() int { return 1 }\n");
    write_file(&root.join("main.go"), "package main\n\nimport \"example.com/app/store\"\n\nfunc main() { store.Open() }\n");
    commit_all(root);
    index(root);

    for gone in ["web/util.ts", "web/util.test.ts", "helper.py", "pkg/member.py", "store/store.go"] {
        std::fs::remove_file(root.join(gone)).expect("remove");
    }

    let val = json_of(&query(root, &["impact", "--diff", "--refresh", "--json"]));
    assert_eq!(paths_at(&val, "affected_source"), ["job.py", "main.go", "use_member.py", "web/a.ts"], "{val}");
    assert_eq!(paths_at(&val, "affected_tests"), ["web/a.test.ts"], "a deleted test cannot be run: {val}");

    let explicit = json_of(&query(root, &["impact", "web/util.ts", "--refresh", "--json"]));
    assert_eq!(paths_at(&explicit, "affected_source"), ["web/a.ts"], "{explicit}");

    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "delete"]);
    let based = json_of(&query(root, &["impact", "--base", "HEAD~1", "--refresh", "--json"]));
    assert_eq!(paths_at(&based, "affected_source"), ["job.py", "main.go", "use_member.py", "web/a.ts"], "{based}");
}

#[test]
fn impact_reports_importers_left_on_the_old_name_after_a_rename() {
    let scratch = Scratch::new("renamed");
    let root = &scratch.path;
    write_file(&root.join("src/util.ts"), "export const hot = 1;\nexport const cold = 'a long enough line to be detected as a rename';\n");
    write_file(&root.join("src/a.ts"), "import { hot } from './util';\nexport const a = hot;\n");
    commit_all(root);
    index(root);
    git(root, &["mv", "src/util.ts", "src/helpers.ts"]);

    let val = json_of(&query(root, &["impact", "--diff", "--refresh", "--json"]));
    let changed = val["changed"].as_array().expect("changed");
    assert!(["src/helpers.ts", "src/util.ts"].iter().all(|p| changed.contains(&serde_json::json!(p))), "{val}");
    assert_eq!(paths_at(&val, "affected_source"), ["src/a.ts"], "{val}");
}

#[test]
fn impact_reports_frontend_callers_of_a_deleted_route_file() {
    let scratch = copy_fixture("xlang");
    let root = &scratch.path;
    commit_all(root);
    index(root);
    std::fs::remove_file(root.join("backend/server.py")).expect("remove");

    let val = json_of(&query(root, &["impact", "--diff", "--refresh", "--json"]));
    assert!(paths_at(&val, "affected_source").contains(&"frontend/api.ts".to_string()), "{val}");
    assert_eq!(val["affected_routes"][0]["view"], "users", "{val}");
}

#[test]
fn impact_refuses_to_call_an_unrecoverable_path_safe() {
    let scratch = Scratch::new("unknown-path");
    let root = &scratch.path;
    write_file(&root.join("src/a.ts"), "export const a = 1;\n");
    commit_all(root);
    index(root);

    let out = query(root, &["impact", "src/never-existed.ts", "--refresh", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr_text(&out));
    let val = json_of(&out);
    assert_eq!(val["not_analyzed"], serde_json::json!(["src/never-existed.ts"]));
    assert_eq!(val["in_index"], false);
}

#[test]
fn impact_diff_works_when_the_repo_argument_is_a_subdirectory_of_the_git_root() {
    let scratch = Scratch::new("subdir");
    let web = scratch.path.join("packages/web");
    write_file(&web.join("util.ts"), "export const hot = 1;\n");
    write_file(&web.join("a.ts"), "import { hot } from './util';\nexport const a = hot;\n");
    commit_all(&scratch.path);
    index(&web);
    write_file(&web.join("util.ts"), "export const hot = 22;\n");

    let val = json_of(&query(&web, &["impact", "--diff", "--refresh", "--json"]));
    assert_eq!(paths_at(&val, "affected_source"), ["a.ts"], "{val}");
}

#[test]
fn callers_path_survives_git_bash_path_rewriting() {
    let scratch = copy_fixture("xlang");
    index(&scratch.path);
    let shell = Scratch::new("msys-root");
    write_file(&shell.path.join("usr/bin/msys-2.0.dll"), "");
    let rewritten = format!("{}/api/users", shell.path.to_string_lossy().replace('\\', "/"));

    let val = json_of(&query(&scratch.path, &["callers", "--path", &rewritten, "--json"]));
    assert_eq!(val["path"], "api/users", "{val}");
    assert!(json_callers(&val).iter().any(|c| c == "frontend/api.ts"), "{val}");
}

#[test]
fn broken_imports_lists_dangling_imports_and_sets_the_exit_code() {
    let scratch = Scratch::new("broken");
    let root = &scratch.path;
    write_file(&root.join("src/util.ts"), "export const x = 1;\n");
    write_file(&root.join("src/a.ts"), "import fs from 'fs';\nimport { x } from './util';\nexport const a = [fs, x];\n");
    write_file(&root.join("src/b.ts"), "export { x } from './util';\n");
    write_file(&root.join("src/view.vue"), "<template />\n<script>\nimport { x } from './util';\n</script>\n");
    write_file(&root.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
    write_file(&root.join("src/lib.rs"), "pub mod store;\n");
    write_file(&root.join("src/store.rs"), "pub fn open() {}\n");
    write_file(&root.join("proj/__init__.py"), "");
    write_file(&root.join("proj/urls.py"), "from django.urls import include, path\nurlpatterns = [path('x/', include('thirdparty.urls'))]\n");

    let clean = query(root, &["broken-imports", "--refresh", "--json"]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr_text(&clean));
    assert_eq!(json_of(&clean)["count"], 0);

    std::fs::remove_file(root.join("src/util.ts")).expect("remove");
    std::fs::remove_file(root.join("src/store.rs")).expect("remove");
    let out = query(root, &["broken-imports", "--refresh", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr_text(&out));
    let val = json_of(&out);
    assert_eq!(val["count"], 4);
    assert_eq!(
        val["broken"],
        serde_json::json!([
            {"file": "src/a.ts", "line": 2, "specifier": "./util"},
            {"file": "src/b.ts", "line": 1, "specifier": "./util"},
            {"file": "src/lib.rs", "line": 1, "specifier": "mod store"},
            {"file": "src/view.vue", "line": 3, "specifier": "./util"},
        ])
    );

    let text = query(root, &["broken-imports", "src/a.ts"]);
    assert_eq!(text.stdout, b"src/a.ts:2  ./util\n");
    let capped = json_of(&query(root, &["broken-imports", "--limit", "1", "--json"]));
    assert_eq!((capped["count"].as_u64(), capped["truncated"].as_bool()), (Some(4), Some(true)));
    assert_eq!(capped["broken"].as_array().map(Vec::len), Some(1));
    let unknown = query(root, &["broken-imports", "src/nope.ts", "--json"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(json_of(&unknown)["in_index"], false);
}

#[test]
fn broken_imports_covers_base_url_and_lowercase_alias_paths() {
    let scratch = Scratch::new("broken-baseurl");
    let root = &scratch.path;
    write_file(&root.join(".gitignore"), "web/src/app/generated/\n");
    git(root, &["init", "-q"]);
    write_file(
        &root.join("web/tsconfig.json"),
        "{\"compilerOptions\": {\"baseUrl\": \"./\", \"paths\": {\"shared/*\": [\"src/shared/*\"], \"types\": [\"node_modules/types\"]}}}",
    );
    write_file(&root.join("package.json"), "{\"name\": \"root\", \"workspaces\": [\"web\"]}");
    write_file(&root.join("web/package.json"), "{\"name\": \"web\"}");
    write_file(&root.join("web/src/app/toast.ts"), "export const toast = 1;\n");
    write_file(&root.join("web/src/app/generated/api.ts"), "export const api = 1;\n");
    write_file(&root.join("web/src/shared/fmt.ts"), "export const fmt = 1;\n");
    write_file(&root.join("web/src/shared/keep.ts"), "export const keep = 1;\n");
    write_file(
        &root.join("web/src/app/main.ts"),
        "import { toast } from 'src/app/toast';\nimport { fmt } from 'shared/fmt';\nimport { map } from 'rxjs/operators';\nimport { api } from 'src/app/generated/api';\nimport data from 'src/app/data.json';\nimport t from 'types';\nexport const all = [toast, fmt, map, api, data, t];\n",
    );
    let clean = json_of(&query(root, &["broken-imports", "--refresh", "--json"]));
    assert_eq!(clean["count"], 0, "{clean}");

    std::fs::remove_file(root.join("web/src/app/toast.ts")).expect("remove");
    std::fs::remove_file(root.join("web/src/shared/fmt.ts")).expect("remove");
    let val = json_of(&query(root, &["broken-imports", "--refresh", "--json"]));
    assert_eq!(
        val["broken"],
        serde_json::json!([
            {"file": "web/src/app/main.ts", "line": 1, "specifier": "src/app/toast"},
            {"file": "web/src/app/main.ts", "line": 2, "specifier": "shared/fmt"},
        ])
    );
}

#[test]
fn api_mismatches_lists_calls_without_a_route_and_routes_without_a_caller() {
    let scratch = Scratch::new("api-mismatches");
    let root = &scratch.path;
    write_file(
        &root.join("api/app.py"),
        "from fastapi import FastAPI\napp = FastAPI()\n\n@app.get('/api/users')\ndef list_users(): ...\n\n@app.get('/api/users/{user_id}')\ndef get_user(user_id): ...\n\n@app.post('/api/orders')\ndef create_order(): ...\n\n@app.get('/api/health')\ndef health(): ...\n\n@app.get('/files/{name:path}')\ndef files(name): ...\n",
    );
    write_file(
        &root.join("web/client.ts"),
        "const API = import.meta.env.API;\n\
         export const ok1 = () => fetch('/api/users?page=2');\n\
         export const ok2 = (id: string) => fetch(`/api/users/${id}`);\n\
         export const ok3 = () => fetch(`${API}/api/orders`, { method: 'POST' });\n\
         export const ok4 = () => fetch('/files/a/b/c');\n\
         export const ok5 = () => axios.get('/users');\n\
         export const other = () => fetch('https://example.com/api/nope');\n\
         export const asset = () => fetch('/locales/en.json');\n\
         export const typo = () => fetch('/api/usrs');\n\
         export const verb = () => fetch('/api/orders', { method: 'DELETE' });\n\
         export const unknown = (host: string) => fetch(`${host}/charges/all`);\n\
         export const local = () => fetch('http://localhost:8000/api/gone');\n\
         export const known = () => fetch('http://localhost:8000/api/users');\n",
    );
    write_file(&root.join("web/Page.vue"), "<template/>\n<script setup lang=\"ts\">\nconst load = () => fetch('/api/reports');\n</script>\n");
    write_file(&root.join("web/client.test.ts"), "fetch('/api/only-in-test');\n");

    let out = query(root, &["api-mismatches", "--refresh", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr_text(&out));
    let val = json_of(&out);
    assert_eq!(
        val["calls_without_route"],
        serde_json::json!([
            {"file": "web/Page.vue", "line": 3, "method": "GET", "path": "/api/reports"},
            {"file": "web/client.ts", "line": 9, "method": "GET", "path": "/api/usrs"},
            {"file": "web/client.ts", "line": 10, "method": "DELETE", "path": "/api/orders", "accepts": ["POST"]},
            {"file": "web/client.ts", "line": 12, "method": "GET", "path": "http://localhost:8000/api/gone"},
        ])
    );
    assert_eq!(
        val["unchecked_calls"],
        serde_json::json!([{"file": "web/client.ts", "line": 11, "method": "GET", "path": "${host}/charges/all"}])
    );
    let uncalled: Vec<&str> = val["routes_without_caller"].as_array().expect("routes").iter().filter_map(|r| r["view"].as_str()).collect();
    assert_eq!(uncalled, vec!["health"]);
}

#[test]
fn api_mismatches_does_not_guess_below_open_ended_routes() {
    let scratch = Scratch::new("api-open");
    let root = &scratch.path;
    write_file(&root.join("proj/__init__.py"), "");
    write_file(
        &root.join("proj/urls.py"),
        "from django.urls import include, path\nfrom rest_framework.routers import DefaultRouter\nfrom proj.views import TaskViewSet, StatusView\nrouter = DefaultRouter()\nrouter.register(r'tasks', TaskViewSet)\nurlpatterns = [path('api/', include(router.urls)), path('api/status/', StatusView.as_view()), path('api/auth/', include('thirdparty.urls'))]\n",
    );
    write_file(&root.join("proj/views.py"), "class TaskViewSet: ...\nclass StatusView: ...\n");
    write_file(
        &root.join("web/api.ts"),
        "export const run = () => fetch('/api/tasks/5/run/');\nexport const login = () => fetch('/api/auth/login/');\nexport const status = () => fetch('/api/status/');\nexport const typo = () => fetch('/api/statuss/');\n",
    );
    let val = json_of(&query(root, &["api-mismatches", "--refresh", "--json"]));
    assert_eq!(val["calls_without_route"], serde_json::json!([{"file": "web/api.ts", "line": 4, "method": "GET", "path": "/api/statuss/"}]), "{val}");

    let no_backend = Scratch::new("api-frontend-only");
    write_file(&no_backend.path.join("a.ts"), "fetch('/api/x/y');\n");
    let out = query(&no_backend.path, &["api-mismatches", "--refresh"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stderr_text(&out).contains("no backend routes"), "{}", stderr_text(&out));
}

#[test]
fn callers_finds_calls_that_start_with_a_base_url_variable() {
    let scratch = Scratch::new("base-url-callers");
    let root = &scratch.path;
    write_file(&root.join("api/app.py"), "from fastapi import FastAPI\napp = FastAPI()\n\n@app.get('/api/users/{user_id}')\ndef get_user(user_id): ...\n\n@app.get('/api/users')\ndef list_users(): ...\n");
    write_file(&root.join("web/one.ts"), "const API = process.env.API;\nexport const one = (id: string) => fetch(`${API}/api/users/${id}`);\n");
    write_file(&root.join("web/all.ts"), "const API = process.env.API;\nexport const all = () => fetch(`${API}/api/users`);\n");
    let one = json_of(&query(root, &["callers", "get_user", "--refresh", "--json"]));
    let all = json_of(&query(root, &["callers", "list_users", "--json"]));
    assert!(one.to_string().contains("web/one.ts") && !one.to_string().contains("web/all.ts"), "{one}");
    assert!(all.to_string().contains("web/all.ts") && !all.to_string().contains("web/one.ts"), "{all}");
}

#[test]
fn api_mismatches_follows_mounted_routers_and_static_folders() {
    let scratch = Scratch::new("api-mounts");
    let root = &scratch.path;
    let server = |orders: &str| {
        format!("import express from 'express';\nimport {{ orders }} from './orders';\nconst app = express();\napp.use('{orders}', orders);\napp.use('/static', express.static('public'));\napp.get('/api/session', (req, res) => res.json({{}}));\n")
    };
    write_file(&root.join("server/index.ts"), &server("/api/orders"));
    write_file(&root.join("server/orders.ts"), "import { Router } from 'express';\nexport const orders = Router();\norders.get('/:id', (req, res) => res.json({}));\norders.post('/', (req, res) => res.json({}));\n");
    write_file(&root.join("py/main.py"), "from fastapi import FastAPI\napp = FastAPI()\napp.mount('/media', StaticFiles(directory='m'), name='m')\n\n@app.get('/py/ping')\ndef ping(): ...\n");
    write_file(
        &root.join("web/api.ts"),
        "const BASE = import.meta.env.API;\nexport const one = (id: string) => axios.get(`${BASE}/orders/${id}`);\nexport const session = () => fetch(`${BASE}/session`);\nexport const logo = () => fetch('/static/logo/big');\nexport const media = () => fetch('/media/clip/one');\n",
    );
    let before = json_of(&query(root, &["api-mismatches", "--refresh", "--json"]));
    assert_eq!((&before["calls_without_route_count"], &before["unchecked_calls_count"]), (&serde_json::json!(0), &serde_json::json!(0)), "{before}");

    write_file(&root.join("server/index.ts"), &server("/api/purchases"));
    let after = json_of(&query(root, &["api-mismatches", "--refresh", "--json"]));
    assert_eq!(after["calls_without_route"], serde_json::json!([{"file": "web/api.ts", "line": 2, "method": "GET", "path": "${BASE}/orders/${id}"}]), "{after}");
}

#[test]
fn importers_answers_for_packages_in_every_language() {
    let scratch = Scratch::new("package-importers");
    let root = &scratch.path;
    write_file(&root.join("web/dates.ts"), "import { format } from 'date-fns';\nimport get from 'lodash/get';\nimport { x } from '@acme/kit/button';\nimport fs from 'node:fs';\nexport const d = [format, get, x, fs];\n");
    write_file(&root.join("web/page.ts"), "import { d } from './dates';\nexport const p = d;\n");
    write_file(&root.join("py/app.py"), "import yaml\nfrom sqlalchemy.orm import Session\n");
    write_file(&root.join("go/go.mod"), "module example.com/demo\n\ngo 1.22\n");
    write_file(&root.join("go/main.go"), "package main\n\nimport \"github.com/gin-gonic/gin\"\n\nfunc main() { gin.Default() }\n");
    write_file(&root.join("go/api/api.go"), "package api\n\nimport \"github.com/gin-gonic/gin/binding\"\n\nvar X = binding.JSON\n");
    write_file(&root.join("rs/Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
    write_file(&root.join("rs/src/lib.rs"), "use serde_json::Value;\npub fn f(_: Value) {}\n");
    query(root, &["importers", "web/page.ts", "--refresh"]);
    let users = |name: &str, depth: &str| paths_at(&json_of(&query(root, &["importers", name, "--depth", depth, "--json"])), "importers");
    for (name, path) in [
        ("lodash", "web/dates.ts"),
        ("lodash/get", "web/dates.ts"),
        ("@acme/kit", "web/dates.ts"),
        ("node:fs", "web/dates.ts"),
        ("yaml", "py/app.py"),
        ("sqlalchemy.orm", "py/app.py"),
        ("github.com/gin-gonic/gin/binding", "go/api/api.go"),
        ("serde-json", "rs/src/lib.rs"),
    ] {
        assert_eq!(users(name, "1"), vec![path], "{name}");
    }
    assert_eq!(users("date-fns", "2"), vec!["web/dates.ts", "web/page.ts"]);
    assert_eq!(users("github.com/gin-gonic/gin", "1"), vec!["go/api/api.go", "go/main.go"]);
    for wrong_path in ["lodash.get", "lodash/nope", "lodash.ts", "yaml.py", "yaml.config.ts", "github.com/gin-gonic/gin/render"] {
        assert_eq!(query(root, &["importers", wrong_path]).status.code(), Some(1), "{wrong_path}");
    }
    let symbol = query(root, &["importers", "date-fns", "--symbol", "format"]);
    assert_eq!(symbol.status.code(), Some(2));
    assert!(stderr_text(&symbol).contains("is a package"), "{}", stderr_text(&symbol));
    let unknown = query(root, &["importers", "left-pad", "--json"]);
    assert_eq!((unknown.status.code(), &json_of(&unknown)["in_index"]), (Some(1), &serde_json::json!(false)));
}

#[test]
fn check_baseline_counts_two_rules_with_the_same_paths() {
    let scratch = Scratch::new("check-baseline-duplicate-rules");
    let root = &scratch.path;
    let rule = |reason: &str| format!("[[deny]]\nfrom = \"ui/**\"\nto = \"db/**\"\nreason = \"{reason}\"\n");
    write_file(&root.join(".codearch.toml"), &(rule("layers") + &rule("security")));
    write_file(&root.join("db/p.ts"), "export const p = 1;\n");
    write_file(&root.join("ui/a.ts"), "import { p } from '../db/p';\nexport const a = p;\n");
    assert_eq!(query(root, &["check", "--update-baseline", "--refresh"]).status.code(), Some(0));
    write_file(&root.join("ui/b.ts"), "import { p } from '../db/p';\nexport const b = p;\n");
    let out = query(root, &["check", "--refresh", "--json"]);
    let val = json_of(&out);
    assert_eq!((out.status.code(), val["violations"].as_array().map(Vec::len)), (Some(1), Some(2)), "{val}");
    assert_eq!(val["baseline"], serde_json::json!({"accepted_violations": 2, "accepted_cycles": 0, "fixed": 0}));
}

#[test]
fn check_baseline_accepts_old_problems_and_fails_on_new_ones() {
    let scratch = Scratch::new("check-baseline");
    let root = &scratch.path;
    let baseline = root.join(".codearch.baseline.json");
    let check = |extra: &[&str]| {
        let out = query(root, &[&["check", "--refresh", "--json"], extra].concat());
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), stderr_text(&out))
    };
    let checked = || {
        let (code, stdout, _) = check(&[]);
        (code, serde_json::from_str::<serde_json::Value>(&stdout).expect("json"))
    };
    write_file(&root.join(".codearch.toml"), "max_cycles = 0\n\n[[deny]]\nfrom = \"ui/**\"\nto = \"db/**\"\n");
    write_file(&root.join("db/pool.ts"), "export const pool = 1;\n");
    write_file(&root.join("ui/old.ts"), "import { pool } from '../db/pool';\nexport const old = pool;\n");
    write_file(&root.join("lib/a.ts"), "import { b } from './b';\nexport const a = b;\n");
    write_file(&root.join("lib/b.ts"), "import { a } from './a';\nexport const b = a;\n");
    write_file(&root.join("lib/c.ts"), "export const c = 1;\n");
    assert_eq!(check(&[]).0, Some(1));
    assert!(!baseline.exists());

    assert_eq!(check(&["--update-baseline"]).0, Some(0));
    let (code, val) = checked();
    assert_eq!((code, &val["ok"]), (Some(0), &serde_json::json!(true)));
    assert_eq!(val["baseline"], serde_json::json!({"accepted_violations": 1, "accepted_cycles": 1, "fixed": 0}));

    write_file(&root.join("ui/new.ts"), "import { pool } from '../db/pool';\nexport const fresh = pool;\n");
    let (code, val) = checked();
    assert_eq!((code, val["violations"].as_array().map(Vec::len)), (Some(1), Some(1)), "{val}");
    assert_eq!(val["violations"][0]["from"], "ui/new.ts");
    assert_eq!(val["cycle_limit_exceeded"], false);
    std::fs::remove_file(root.join("ui/new.ts")).unwrap();

    write_file(&root.join("lib/b.ts"), "import { c } from './c';\nexport const b = c;\n");
    write_file(&root.join("lib/c.ts"), "import { a } from './a';\nexport const c = a;\n");
    let (code, val) = checked();
    assert_eq!((code, &val["cycles"]), (Some(1), &serde_json::json!([["lib/a.ts", "lib/b.ts", "lib/c.ts", "lib/a.ts"]])), "{val}");

    write_file(&root.join("lib/c.ts"), "export const c = 1;\n");
    write_file(&root.join("ui/old.ts"), "export const old = 1;\n");
    let (code, val) = checked();
    assert_eq!((code, &val["baseline"]["fixed"]), (Some(0), &serde_json::json!(3)), "{val}");

    write_file(&root.join("lib/a.ts"), "import { b } from './b';\nimport { c } from './c';\nexport const a = [b, c];\n");
    write_file(&root.join("lib/b.ts"), "import { a } from './a';\nimport { c } from './c';\nexport const b = [a, c];\n");
    write_file(&root.join("lib/c.ts"), "import { a } from './a';\nexport const c = a;\n");
    assert_eq!(check(&["--update-baseline"]).0, Some(0));
    write_file(&root.join("lib/b.ts"), "import { c } from './c';\nexport const b = c;\n");
    write_file(&root.join("lib/a.ts"), "import { b } from './b';\nexport const a = b;\n");
    let (code, val) = checked();
    assert_eq!((code, &val["cycles"]), (Some(0), &serde_json::json!([])), "removing imports must not fail: {val}");
    write_file(&root.join("lib/c.ts"), "import { a } from './a';\nimport { b } from './b';\nexport const c = [a, b];\n");
    let (code, val) = checked();
    assert_eq!((code, &val["cycles"]), (Some(1), &serde_json::json!([["lib/b.ts", "lib/c.ts", "lib/b.ts"]])), "{val}");

    write_file(&baseline, "{\"violations\": 3}");
    let (code, _, stderr) = check(&[]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("not a valid baseline"), "{stderr}");
}

#[test]
fn broken_imports_finds_deleted_python_modules() {
    let scratch = Scratch::new("deleted-python");
    let root = &scratch.path;
    write_file(&root.join("helper.py"), "def run(): ...\n");
    write_file(&root.join("job.py"), "import os\nimport requests\nimport helper\n");
    write_file(&root.join("tools/near.py"), "X = 1\n");
    write_file(&root.join("tools/run.py"), "from near import X\n");
    write_file(&root.join("pkg/__init__.py"), "def kept(): ...\n");
    write_file(&root.join("pkg/member.py"), "VALUE = 1\n");
    write_file(&root.join("pkg/kept.py"), "VALUE = 1\n");
    write_file(&root.join("pkg/inside.py"), "from . import member\n");
    write_file(&root.join("use_member.py"), "from pkg import (\n    member,\n)\nfrom pkg import kept\n");
    write_file(&root.join("moved.py"), "X = 1\n");
    write_file(&root.join("use_moved.py"), "import moved\n");
    write_file(&root.join("space/__init__.py"), "");
    write_file(&root.join("space/part.py"), "X = 1\n");
    write_file(&root.join("use_space.py"), "import space\nfrom space import part\n");
    commit_all(root);
    let broken = |extra: &[&str]| {
        let out = query(root, &[&["broken-imports", "--refresh", "--json"], extra].concat());
        (out.status.code(), json_of(&out)["broken"].clone())
    };
    assert_eq!(broken(&[]), (Some(0), serde_json::json!([])));

    for gone in ["helper.py", "tools/near.py", "pkg/member.py", "pkg/kept.py", "moved.py", "space/__init__.py"] {
        std::fs::remove_file(root.join(gone)).expect("remove");
    }
    write_file(&root.join("moved/__init__.py"), "X = 1\n");
    let expected = serde_json::json!([
        {"file": "job.py", "line": 3, "specifier": "helper"},
        {"file": "pkg/inside.py", "line": 1, "specifier": ".member"},
        {"file": "tools/run.py", "line": 1, "specifier": "near"},
        {"file": "use_member.py", "line": 1, "specifier": "pkg.member"},
    ]);
    assert_eq!(broken(&[]), (Some(1), expected.clone()));
    assert_eq!(broken(&["job.py"]).1, serde_json::json!([expected[0]]));

    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "delete"]);
    assert_eq!(broken(&["--base", "HEAD~1"]), (Some(1), expected));
    assert_eq!(query(root, &["broken-imports", "--base", "nope"]).status.code(), Some(2));
}

#[test]
fn broken_imports_skips_python_modules_replaced_by_packages() {
    let scratch = Scratch::new("replaced-python");
    let root = &scratch.path;
    let modules = ["six.py", "tomllib.py", "gone.py", "platform/__init__.py", "platform/db.py", "platform/kept.py", "yaml/__init__.py", "yaml/nodes.py"];
    for module in modules {
        write_file(&root.join(module), "X = 1\n");
    }
    write_file(&root.join("job.py"), "import six\nimport tomllib\nimport gone\nfrom platform.db import X\nfrom yaml import nodes\nimport yaml.nodes\n");
    commit_all(root);
    write_file(&root.join("requirements.txt"), "six==1.16\nPyYAML>=6\n");
    for module in modules.iter().filter(|m| !m.starts_with("platform") || m.ends_with("db.py")) {
        std::fs::remove_file(root.join(module)).expect("remove");
    }
    let val = json_of(&query(root, &["broken-imports", "--refresh", "--json"]));
    assert_eq!(
        val["broken"],
        serde_json::json!([{"file": "job.py", "line": 3, "specifier": "gone"}, {"file": "job.py", "line": 4, "specifier": "platform.db"}]),
        "{val}"
    );
}

#[test]
fn base_that_is_a_git_option_is_refused() {
    let scratch = Scratch::new("base-option");
    let root = &scratch.path;
    write_file(&root.join("a.py"), "X = 1\n");
    write_file(&root.join("victim.txt"), "keep me");
    commit_all(root);
    write_file(&root.join("a.py"), "X = 2\n");
    let option = format!("--base=--output={}", root.join("victim.txt").display());
    for command in ["broken-imports", "impact"] {
        let out = query(root, &[command, "--refresh", &option]);
        assert_eq!(out.status.code(), Some(2), "{command}");
        assert!(stderr_text(&out).contains("must be a git ref"), "{command}: {}", stderr_text(&out));
        assert_eq!(std::fs::read_to_string(root.join("victim.txt")).expect("victim"), "keep me", "{command}");
    }
}

fn api_report(name: &str, files: &[(&str, &str)]) -> (serde_json::Value, Vec<String>, Vec<String>) {
    let scratch = Scratch::new(&format!("api-{name}"));
    for (path, text) in files {
        write_file(&scratch.path.join(path), text);
    }
    let val = json_of(&query(&scratch.path, &["api-mismatches", "--refresh", "--json"]));
    let calls = |list: &str| {
        let list = val[list].as_array().unwrap_or_else(|| panic!("{name}: {val}"));
        list.iter().map(|c| format!("{} {}", c["method"].as_str().unwrap_or("ANY"), c["path"].as_str().unwrap_or_default())).collect::<Vec<_>>()
    };
    let (unmatched, unchecked) = (calls("calls_without_route"), calls("unchecked_calls"));
    (val, unmatched, unchecked)
}

fn own_strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

type ApiCase<'a> = (&'a str, String, String, &'a [&'a str], &'a [&'a str]);

const EXPRESS: &str = "import express from 'express';\nconst app = express();\napp.get('/api/me', (q, r) => r.json({}));\n";
const TYPO: &str = "export const typo = () => fetch('/api/typo');\n";

#[test]
fn api_mismatches_reads_prefixes_and_routes_with_parameters() {
    let member_call = "export const a = (o) => fetch(`/orgs/${o}/members/list`);\nexport const typo = (o) => fetch(`/orgs/${o}/members/typo`);\n";
    let backends: &[(&str, &[(&str, &str)])] = &[
        ("express", &[
            ("s/i.ts", "import express from 'express';\nimport { members } from './m';\nconst app = express();\napp.use('/orgs/:orgId/members', members);\n"),
            ("s/m.ts", "import { Router } from 'express';\nexport const members = Router();\nmembers.get('/list', (q, r) => r.json({}));\n"),
        ]),
        ("nest", &[("s/c.ts", "import { Controller, Get } from '@nestjs/common';\n@Controller('orgs/:orgId/members')\nexport class M { @Get('list') list() { return []; } }\n")]),
        ("fastapi", &[("p/main.py", "from fastapi import FastAPI, APIRouter\napp = FastAPI()\nr = APIRouter(prefix='/orgs/{org_id}/members')\n@r.get('/list')\ndef listing(): ...\napp.include_router(r)\n")]),
        ("django", &[
            ("p/__init__.py", ""),
            ("p/urls.py", "from django.urls import path, include\nurlpatterns = [path('orgs/<int:org>/', include('p.sub'))]\n"),
            ("p/sub.py", "from django.urls import path\nfrom .views import listing\nurlpatterns = [path('members/list', listing)]\n"),
            ("p/views.py", "def listing(r): ...\n"),
        ]),
        ("gin", &[
            ("go.mod", "module e.com/a\n\ngo 1.22\n"),
            ("main.go", "package main\nimport \"github.com/gin-gonic/gin\"\nfunc list(c *gin.Context) {}\nfunc main() { r := gin.Default(); g := r.Group(\"/orgs/:org/members\"); g.GET(\"/list\", list) }\n"),
        ]),
        ("axum", &[
            ("Cargo.toml", "[package]\nname = \"d\"\nversion = \"0.1.0\"\n"),
            ("src/main.rs", "use axum::{Router, routing::get};\nasync fn list() {}\nfn main() { let _a: Router = Router::new().nest(\"/orgs/{org}/members\", Router::new().route(\"/list\", get(list))); }\n"),
        ]),
    ];
    for (name, files) in backends {
        let files: Vec<(&str, &str)> = files.iter().copied().chain([("w/a.ts", member_call)]).collect();
        let (val, unmatched, _) = api_report(&format!("param-{name}"), &files);
        assert_eq!(unmatched, ["GET /orgs/${o}/members/typo"], "{name}: {val}");
        assert_eq!(val["routes_without_caller_count"], 0, "{name}: {val}");
    }

    let (val, unmatched, _) = api_report(
        "regex",
        &[
            ("p/__init__.py", ""),
            ("p/views.py", "def user(r): ...\ndef team(r): ...\n"),
            ("p/urls.py", "from django.urls import re_path\nfrom django.views.static import serve\nfrom .views import user, team\nurlpatterns = [re_path(r'^api/users/(?P<pk>\\d+)/$', user), re_path(r'^api/teams/(?P<slug>[^/]+)/detail/$', team), re_path(r'^api/opt/(?:(?P<n>\\d+)/)?$', user), re_path(r'^media/(?P<path>.*)$', serve)]\n"),
            ("w/a.ts", "export const a = (o) => fetch(`/api/users/${o}/`);\nexport const b = (o) => fetch(`/api/teams/${o}/detail/`);\nexport const c = () => fetch('/media/clips/one/two');\nexport const d = () => fetch('/api/opt/');\nexport const e = () => fetch('/api/opt/7/');\nexport const f = (o) => fetch(`/api/teams/${o}/`);\n"),
        ],
    );
    assert_eq!(unmatched, ["GET /api/teams/${o}/"], "{val}");

    let (val, unmatched, _) = api_report(
        "optional",
        &[
            ("s/i.ts", "import express from 'express';\nconst app = express();\napp.get('/api/users/:id?', (q, r) => r.json({}));\napp.get('/api/pets{/:id}', (q, r) => r.json({}));\n"),
            ("app/api/docs/[[...slug]]/route.ts", "export async function GET() { return Response.json({}) }\n"),
            ("w/a.ts", "export const a = () => fetch('/api/users');\nexport const b = () => fetch('/api/users/7');\nexport const c = () => fetch('/api/pets');\nexport const d = () => fetch('/api/docs');\nexport const e = () => fetch('/api/docs/one/two');\nexport const f = () => fetch('/api/users/7/8');\n"),
        ],
    );
    assert_eq!(unmatched, ["GET /api/users/7/8"], "{val}");
}

#[test]
fn api_mismatches_reads_every_way_to_declare_a_route() {
    let cases: &[(&str, &str, &str)] = &[
        ("s/i.ts", "app.get('/api/books', asyncHandler(async (q, r) => r.json({})));\n", "/api/books"),
        ("s/i.ts", "app.route('/api/books').post((q, r) => r.json({})).get((q, r) => r.json({}));\n", "/api/books"),
        ("s/i.ts", "app.route({ method: 'GET', url: '/api/books', handler: async () => ({}) });\n", "/api/books"),
        ("s/i.ts", "app.on(['GET', 'PUT'], '/api/books', (c) => c.json({}));\n", "/api/books"),
        ("s/i.ts", "app.use('/health', (req, res) => res.send('ok'));\n", "/health"),
        ("server/api/posts.get.ts", "export default defineEventHandler(() => []);\n", "/api/posts"),
        ("src/routes/api/likes/+server.ts", "export const GET = () => new Response('');\n", "/api/likes"),
    ];
    for (i, (file, route, path)) in cases.iter().enumerate() {
        let server = if *file == "s/i.ts" { format!("{EXPRESS}{route}") } else { EXPRESS.to_string() };
        let calls = format!("export const a = () => fetch('{path}');\n{TYPO}");
        let (val, unmatched, unchecked) = api_report(&format!("declare-{i}"), &[(*file, route), ("s/i.ts", &server), ("w/a.ts", &calls)]);
        assert_eq!((unmatched, unchecked), (vec!["GET /api/typo".to_string()], Vec::new()), "{route}: {val}");
    }

    let (val, unmatched, _) = api_report(
        "add-url-rule",
        &[
            ("p/app.py", "from flask import Flask\napp = Flask(__name__)\ndef books(): ...\napp.add_url_rule('/api/books', view_func=books, methods=['GET'])\n"),
            ("w/a.ts", "export const a = () => fetch('/api/books');\nexport const b = () => fetch('/api/books', { method: 'POST' });\n"),
        ],
    );
    assert_eq!(unmatched, ["POST /api/books"], "{val}");
    let (val, unmatched, _) = api_report(
        "path-prefix",
        &[
            ("go.mod", "module e.com/a\n\ngo 1.22\n"),
            ("main.go", "package main\nimport (\"net/http\"; \"github.com/gorilla/mux\")\nfunc ping(w http.ResponseWriter, r *http.Request) {}\nfunc main() { r := mux.NewRouter(); r.HandleFunc(\"/api/ping\", ping); r.PathPrefix(\"/static/\").Handler(http.FileServer(http.Dir(\".\"))) }\n"),
            ("w/a.ts", "export const a = () => fetch('/api/ping');\nexport const b = () => fetch('/static/logo/big');\nexport const c = () => fetch('/statics/logo');\n"),
        ],
    );
    assert_eq!(unmatched, ["GET /statics/logo"], "{val}");
}

#[test]
fn api_mismatches_does_not_report_calls_that_another_server_or_router_may_answer() {
    let own = "export const a = () => fetch('/api/me');\n";
    let cases: &[ApiCase<'_>] = &[
        ("external-router", format!("import {{ createAuth }} from 'auth-kit';\n{EXPRESS}app.use('/api', createAuth({{}}));\n"), format!("{own}{TYPO}"), &[], &["GET /api/typo"]),
        ("external-const", format!("import {{ betterAuth }} from 'auth-kit';\nconst auth = betterAuth({{}});\n{EXPRESS}app.use('/api', auth.handler);\n"), format!("{own}{TYPO}"), &[], &["GET /api/typo"]),
        ("middleware", format!("import cors from 'cors';\nimport rateLimit from 'express-rate-limit';\nconst limiter = rateLimit({{}});\n{EXPRESS}app.use('/api', cors());\napp.use('/api', limiter);\napp.use('/api', (req, res, next) => next());\n"), format!("{own}{TYPO}"), &["GET /api/typo"], &[]),
        ("other-port", EXPRESS.to_string(), format!("{own}export const b = () => fetch('http://localhost:11434/v1/generate/text');\n"), &[], &["GET http://localhost:11434/v1/generate/text"]),
        ("other-host-client", EXPRESS.to_string(), format!("import axios from 'axios';\nconst githubApi = axios.create({{ baseURL: 'https://api.github.com' }});\n{own}export const b = () => githubApi.get('/user/repos');\n"), &[], &[]),
        ("unknown-client", EXPRESS.to_string(), format!("import {{ billingApi }} from './billing';\n{own}export const b = () => billingApi.get('/invoices/all');\n"), &[], &["GET /invoices/all"]),
        ("own-client", EXPRESS.to_string(), "import { api } from './api';\nexport const a = () => api.get('/api/me');\nexport const b = () => api.get('/api/typo');\n".to_string(), &["GET /api/typo"], &[]),
        ("chance-match", format!("{EXPRESS}app.get('/api/customers', (q, r) => r.json({{}}));\napp.get('/:slug', (q, r) => r.json({{}}));\n"), format!("const STRIPE = process.env.STRIPE;\nconst CMS = process.env.CMS;\n{own}export const b = () => fetch(`${{STRIPE}}/customers`, {{ method: 'POST' }});\nexport const c = () => fetch(`${{STRIPE}}/refunds/all`);\nexport const d = () => fetch(`${{CMS}}/health`);\nexport const e = () => fetch(`${{CMS}}/content/posts/latest`);\n"), &[], &["POST ${STRIPE}/customers", "GET ${STRIPE}/refunds/all", "GET ${CMS}/content/posts/latest"]),
        ("computed-method", format!("{EXPRESS}app.post('/api/items', (q, r) => r.json({{}}));\napp.put('/api/items', (q, r) => r.json({{}}));\n"), format!("{own}export const b = (isNew) => fetch('/api/items', {{ method: isNew ? 'POST' : 'PUT' }});\nexport const c = (method) => fetch('/api/items', {{ method }});\nexport const d = (o) => fetch('/api/items', {{ ...o }});\nexport const e = (o) => fetch('/api/items', {{ ...o, method: 'DELETE' }});\n"), &["DELETE /api/items"], &[]),
        ("mock-handlers", EXPRESS.to_string(), "import { http, HttpResponse } from 'msw';\nexport const handlers = [http.get('/api/me', () => HttpResponse.json({})), http.get('/api/old/thing', () => HttpResponse.json({}))];\n".to_string(), &[], &[]),
    ];
    for (name, server, web, unmatched, unchecked) in cases {
        let (val, got_unmatched, got_unchecked) = api_report(name, &[("s/i.ts", server), ("w/a.ts", web)]);
        assert_eq!((got_unmatched.as_slice(), got_unchecked.as_slice()), (own_strings(unmatched).as_slice(), own_strings(unchecked).as_slice()), "{name}: {val}");
        if *name == "mock-handlers" {
            assert_eq!(val["routes_without_caller_count"], 1, "{val}");
        }
    }
}

#[test]
fn routes_md_has_only_served_paths_and_only_their_real_callers() {
    let (val, unmatched, _) = api_report(
        "nested-mounts",
        &[
            ("s/i.ts", "import express from 'express';\nimport { api } from './api';\nconst app = express();\napp.use('/api', api);\n"),
            ("s/api.ts", "import { Router } from 'express';\nimport { orders } from './orders';\nexport const api = Router();\napi.use('/orders', orders);\n"),
            ("s/orders.ts", "import { Router } from 'express';\nexport const orders = Router();\norders.get('/:id/items', (q, r) => r.json({}));\norders.get('/:id/notes', (q, r) => r.json({}));\n"),
            ("w/a.ts", "export const a = () => fetch('/api/orders/7/items');\nexport const b = () => fetch('/legacy/items');\n"),
        ],
    );
    assert_eq!(unmatched, ["GET /legacy/items"], "{val}");
    assert_eq!(val["routes_without_caller"], serde_json::json!([{"view": "GET /api/orders/notes", "file": "s/orders.ts", "routes": ["api/orders/*/notes"]}]));

    let scratch = Scratch::new("open-route-callers");
    let root = &scratch.path;
    write_file(&root.join("p/__init__.py"), "");
    write_file(&root.join("p/views.py"), "class UserViewSet: ...\nclass GroupViewSet: ...\n");
    write_file(&root.join("p/urls.py"), "from rest_framework.routers import DefaultRouter\nfrom .views import UserViewSet, GroupViewSet\nrouter = DefaultRouter()\nrouter.register('users', UserViewSet)\nrouter.register('groups', GroupViewSet)\nurlpatterns = router.urls\n");
    write_file(&root.join("w/groups.ts"), "export const a = (g) => fetch(`/api/groups/${g}/users/`);\n");
    write_file(&root.join("w/users.ts"), "export const a = (u) => fetch(`/api/users/${u}/activate/`);\n");
    let users = json_of(&query(root, &["callers", "UserViewSet", "--refresh", "--json"]));
    assert_eq!(json_callers(&users), ["w/users.ts"], "{users}");
}
