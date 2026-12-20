//! Mechanical drift guards: ensure MCP `tools/list`, `src/agents.rs::block()`,
//! `skills/codearch/SKILL.md`, and mirrored verification skills stay in exact lockstep.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::Path;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn mcp_tools_list() -> Vec<serde_json::Value> {
    let srv = codearch::mcp::Server::auto(None, None);
    let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let mut out = Vec::new();
    srv.serve(Cursor::new(format!("{req}\n").into_bytes()), &mut out);
    let reply: serde_json::Value = serde_json::from_slice(&out).expect("valid tools/list JSON");
    reply["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone()
}

#[test]
fn mcp_tools_agents_block_and_skill_md_describe_the_same_tool_set_and_params() {
    let tools = mcp_tools_list();
    let mcp_names: BTreeSet<String> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name").to_string())
        .collect();
    assert_eq!(mcp_names.len(), 6, "expected 6 MCP tools, got {mcp_names:?}");

    let agents_block = codearch::agents::block(true);
    let skill_md =
        std::fs::read_to_string(repo_root().join("skills/codearch/SKILL.md")).expect("read SKILL.md");

    // 1. Every MCP tool name must appear in both `agents::block(true)` and `skills/codearch/SKILL.md`.
    for name in &mcp_names {
        assert!(
            agents_block.contains(&format!("`{name}`")),
            "src/agents.rs::block(true) is missing MCP tool `{name}`"
        );
        let bullet_prefix = format!("- `{name}(");
        let bullet = skill_md
            .lines()
            .find(|l| l.starts_with(&bullet_prefix))
            .unwrap_or_else(|| panic!("skills/codearch/SKILL.md is missing bullet `{bullet_prefix}`"));

        // 2. Every parameter in MCP `inputSchema.properties` (except global `repo`, documented in header)
        // must be explicitly listed in that tool's signature in `skills/codearch/SKILL.md`.
        let tool = tools
            .iter()
            .find(|t| t["name"].as_str() == Some(name.as_str()))
            .expect("tool present");
        let props = tool["inputSchema"]["properties"].as_object().expect("properties object");
        for prop in props.keys() {
            if prop == "repo" {
                assert!(
                    skill_md.contains("`repo`"),
                    "skills/codearch/SKILL.md header must document global `repo` parameter"
                );
                continue;
            }
            assert!(
                bullet.contains(prop.as_str()),
                "skills/codearch/SKILL.md bullet for `{name}` is missing parameter `{prop}`: {bullet}"
            );
        }
    }

    // 3. No stale/phantom tool bullets in `skills/codearch/SKILL.md`.
    for line in skill_md.lines() {
        if let Some(rest) = line.strip_prefix("- `")
            && !rest.starts_with("codearch ")
            && let Some((tool_name, _)) = rest.split_once('(')
        {
            assert!(
                mcp_names.contains(tool_name),
                "skills/codearch/SKILL.md lists unknown MCP tool `{tool_name}` not in tools/list"
            );
        }
    }
}

#[test]
fn mirrored_verification_skills_stay_identical_to_canonical_skills() {
    let root = repo_root();
    let pairs = [
        ("skills/verify-codearch/SKILL.md", ".agent/skills/verify-codearch/SKILL.md"),
        ("skills/verify-codearch/SKILL.md", ".claude/skills/verify-codearch/SKILL.md"),
        ("skills/verify-freshness-formal/SKILL.md", ".agent/skills/verify-freshness-formal/SKILL.md"),
        ("skills/verify-freshness-formal/SKILL.md", ".claude/skills/verify-freshness-formal/SKILL.md"),
    ];
    for (canon, mirror) in pairs {
        let a = std::fs::read_to_string(root.join(canon))
            .unwrap_or_else(|e| panic!("read {canon}: {e}"))
            .replace("\r\n", "\n");
        let b = std::fs::read_to_string(root.join(mirror))
            .unwrap_or_else(|e| panic!("read {mirror}: {e}"))
            .replace("\r\n", "\n");
        assert_eq!(a, b, "mirror {mirror} drifted from canonical {canon}");
    }
}
