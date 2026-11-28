//! The projections a repository already has, found in their files: what
//! `migrate` records for a config from before projections. The
//! projections' config parsing is [`mdkg_session::projection`]'s; this
//! reads the launcher's install markers and harness adapters.

use std::path::Path;

use mdkg_session::projection;
use serde_json::Value;

/// The projections `root` already has, by what's in their files: the
/// AGENTS.md block, an `mdkg` MCP server in each harness's config, and
/// each mirror mdkg manages (its `.mdkg-managed.json`). What `migrate`
/// records, so an upgraded repository keeps exactly what it had.
pub fn detect(root: &Path) -> Vec<&'static str> {
    let text = |rel: &str| std::fs::read_to_string(root.join(rel)).ok();
    let mut found = Vec::new();
    if text("AGENTS.md").is_some_and(|t| {
        t.contains(mdkg_session::projection::BLOCK_START)
            || t.contains("<!-- mdkg:harness:start -->")
    }) {
        found.push(projection::AGENTS_MD);
    }
    for adapter in crate::harness::adapters() {
        let mcp = adapter.mcp_projection();
        if mcp.present(root) {
            found.push(mcp.name);
        }
    }
    for m in projection::MIRRORS {
        if root
            .join(m)
            .join(mdkg_session::install::mirrors::MANAGED_LIST)
            .is_file()
        {
            found.push(if m == projection::MIRRORS[0] {
                "skills:.agents/skills"
            } else {
                "skills:.claude/skills"
            });
        }
    }
    found
}

/// What a config from before projections lists for a repository: what
/// [`detect`] finds, plus each mirror its `customization.skill_mirrors.targets`
/// names, which a sync would have written.
pub fn upgraded(root: &Path, config: &Value) -> Vec<&'static str> {
    let found = detect(root);
    let targets = projection::legacy_targets(config);
    projection::NAMES
        .iter()
        .copied()
        .filter(|n| {
            found.contains(n)
                || n.strip_prefix("skills:")
                    .is_some_and(|m| targets.contains(&m))
        })
        .collect()
}
