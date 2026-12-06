use super::*;

#[test]
fn instruction_files() {
    let dirs = vec![".mdkg".to_string()];
    let mirrors = vec![".claude/skills".to_string()];
    for yes in [
        "AGENTS.md",
        "sub/CLAUDE.md",
        ".mdkg/README.md",
        ".mdkg/skills/x/SKILL.md",
        ".claude/skills/x/SKILL.md",
        "scripts/check.sh",
    ] {
        assert!(is_instruction(yes, &dirs, &mirrors), "{yes}");
    }
    for no in [
        ".mdkg/work/task-1.md",
        ".mdkg/core/rule-1.md",
        ".mdkg/core/core.md",
        "README.md",
        "src/scripts/x.sh",
        "scriptsx/y",
    ] {
        assert!(!is_instruction(no, &dirs, &mirrors), "{no}");
    }
}
