//! The skills the binary ships: init seeds each (unless `--graph-only`),
//! and `skills add <slug>` adds one later.

/// The workflow skill, as the binary ships it.
pub const WORKFLOW_SLUG: &str = "mdkg-workflow";
pub const WORKFLOW_SKILL: &str = include_str!("../workflow_skill.md");
pub const WORKFLOW_PATH: &str = ".mdkg/skills/mdkg-workflow/SKILL.md";
/// The capability advisor skill, seeded beside it.
pub const CAPABILITY_SLUG: &str = "mdkg-capability-advisor";
pub const CAPABILITY_SKILL: &str = include_str!("../capability_skill.md");
pub const CAPABILITY_PATH: &str = ".mdkg/skills/mdkg-capability-advisor/SKILL.md";

/// A skill the binary ships: its slug, its SKILL.md text, and where init
/// and `skills add` write it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShippedSkill {
    pub slug: &'static str,
    pub text: &'static str,
    pub path: &'static str,
}

/// Every skill the binary ships, in the order init seeds them.
pub const SHIPPED_SKILLS: [ShippedSkill; 2] = [
    ShippedSkill {
        slug: WORKFLOW_SLUG,
        text: WORKFLOW_SKILL,
        path: WORKFLOW_PATH,
    },
    ShippedSkill {
        slug: CAPABILITY_SLUG,
        text: CAPABILITY_SKILL,
        path: CAPABILITY_PATH,
    },
];

/// The shipped skill with this slug, if the binary ships one.
pub fn shipped_skill(slug: &str) -> Option<&'static ShippedSkill> {
    SHIPPED_SKILLS.iter().find(|s| s.slug == slug)
}

/// The shipped skill init seeds at this root-relative path, if any.
pub(super) fn shipped_at(rel: &str) -> Option<&'static ShippedSkill> {
    SHIPPED_SKILLS.iter().find(|s| s.path == rel)
}

/// The shipped skill a staging file in folder `here` was for: skills
/// stage a folder up, outside the skill (publish_new), as
/// `<slug>.SKILL.md`, so only a shipped skill's slug there is init's.
pub(super) fn staged_skill(here: &str, target: Option<&str>) -> Option<&'static ShippedSkill> {
    target
        .filter(|_| here == ".mdkg/skills")
        .and_then(|t| t.strip_suffix(".SKILL.md"))
        .and_then(shipped_skill)
}
