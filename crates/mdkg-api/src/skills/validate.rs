//! `skills.validate`: every skill (or one) checked, its body's links and
//! commands too, and the mirrors against the skills.

use std::collections::BTreeSet;
use std::path::Path;

use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError, config};
use mdkg_ops::Report;
use mdkg_session::install::skill_md;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Folder, folders, not_found, read_skill, rel};
use crate::Call;
use crate::leases::graph::RefMode;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SkillsValidateData {
    /// How many skill folders were checked.
    pub checked: usize,
    pub errors: usize,
    pub warnings: usize,
    /// The one skill checked, when a slug was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// `skills validate`'s request: only this skill, when named.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ValidateRequest {
    pub slug: Option<String>,
}

/// `skills.validate`: the graph's own skill files checked (the graph ref's
/// cache in ref mode, the checkout's files otherwise, so an author's edit
/// is checked before it merges), and the mirrors against them.
pub(crate) fn validate(call: &Call, req: &ValidateRequest) -> Report<SkillsValidateData> {
    (|| {
        let mode = super::ref_mode(call)?;
        let commands = command_words(call.host().launcher_ops);
        checked(
            call.files()?,
            mode.as_deref(),
            req.slug.as_deref(),
            &commands,
        )
    })()
    .unwrap_or_else(crate::op::failed)
}

/// The commands a skill's body may name: the first words of the kernel's
/// operations and of the host's launcher's ([`crate::Options::launcher_ops`]),
/// each excluded command's, the aliases and `help`.
fn command_words(launcher: &[crate::OpSpec]) -> std::collections::BTreeSet<&'static str> {
    let ops: Vec<crate::OpSpec> = crate::registry::OPS
        .iter()
        .chain(launcher)
        .copied()
        .collect();
    mdkg_ops::registry::command_words(&ops)
}

fn checked(
    root: &Path,
    mode: Option<&RefMode>,
    slug: Option<&str>,
    commands: &std::collections::BTreeSet<&'static str>,
) -> Result<Report<SkillsValidateData>, GraphError> {
    let config = config::load(root)?;
    let mut all = folders(root)?;
    if let Some(slug) = slug {
        all.retain(|f| f.slug == slug);
        if all.is_empty() {
            return Err(not_found());
        }
    }
    let mut diags = Vec::new();
    let mut graph = skill_md::Graph::at(root);
    // What each review skill's SKILL.md says, for the rules it cites.
    let mut review: Vec<String> = Vec::new();
    for f in &all {
        check_includes(root, f, &mut graph, &mut diags);
        match read_skill(root, &config, f, true, &mut diags) {
            Some((skill, body)) => {
                if skill.tags.iter().any(|t| t == "stage:review") {
                    review.extend(std::fs::read_to_string(f.dir.join("SKILL.md")));
                }
                check_body(f, &skill.path, &body, commands, &mut diags)
            }
            None => diags.push(
                Diagnostic::warning(
                    Code::SkillInvalid,
                    "`skills list` omits this skill until the error above is fixed",
                )
                .at(rel(root, &f.dir), None),
            ),
        }
    }
    // Every rule against every skill: only when all are checked.
    if slug.is_none() {
        diags.extend(uncited_rules(&review, &mut graph));
    }
    diags.extend(super::mirrors::mirror_check(root, mode, &config, slug));
    let count = |s: mdkg_format::Severity| diags.iter().filter(|d| d.severity == s).count();
    let errors = count(mdkg_format::Severity::Error);
    let data = SkillsValidateData {
        checked: all.len(),
        errors,
        warnings: count(mdkg_format::Severity::Warning),
        target: slug.map(String::from),
    };
    Ok(Report {
        data: Some(data),
        diagnostics: diags,
        failure: (errors > 0).then_some(ErrorKind::Validation),
        busy: false,
    })
}

/// Warnings for what a skill's body names but nothing has: a relative
/// link or a `../<skill>/SKILL.md` reference that doesn't resolve from
/// the skill's folder, and an `mdkg <command>` in its code with no such
/// command. Warnings, so a body written for another version still loads.
fn check_body(
    f: &Folder,
    shown: &str,
    body: &str,
    commands: &BTreeSet<&str>,
    diags: &mut Vec<Diagnostic>,
) {
    let mut seen = BTreeSet::new();
    for target in body_links(body).into_iter().chain(skill_refs(body)) {
        // Followed, so a link to a dangling symlink counts as broken.
        if seen.insert(target.clone()) && std::fs::metadata(f.dir.join(&target)).is_err() {
            diags.push(
                Diagnostic::warning(
                    Code::SkillLinkBroken,
                    format!("{target} doesn't resolve from the skill's folder"),
                )
                .at(shown, None),
            );
        }
    }
    let mut named = BTreeSet::new();
    for name in mdkg_commands(body) {
        if !commands.contains(name.as_str()) && named.insert(name.clone()) {
            diags.push(
                Diagnostic::warning(
                    Code::SkillUnknownCommand,
                    format!("`{BIN} {name}` names no {BIN} command"),
                )
                .at(shown, None),
            );
        }
    }
}

/// The relative file targets of a body's Markdown links and link
/// definitions, outside fenced code: without a fragment, query or title,
/// and never a URL, an absolute path or a bare `#anchor`.
fn body_links(body: &str) -> Vec<String> {
    let mut raw = Vec::new();
    let mut fence = None;
    for line in body.lines() {
        if fence_line(line, &mut fence) {
            continue;
        }
        let fenced = fence.is_some();
        if fenced {
            continue;
        }
        let def = line.trim_start();
        if def.starts_with('[')
            && let Some(end) = def.find("]:")
        {
            raw.push(def[end + 2..].trim().to_string());
        }
        let mut rest = line;
        while let Some(at) = rest.find("](") {
            rest = &rest[at + 2..];
            if let Some(close) = rest.find(')') {
                raw.push(rest[..close].trim().to_string());
                rest = &rest[close + 1..];
            }
        }
    }
    raw.into_iter()
        .filter_map(|t| {
            let t = match t.strip_prefix('<') {
                Some(inner) => inner.split('>').next().unwrap_or_default().to_string(),
                None => t.split_whitespace().next().unwrap_or_default().to_string(),
            };
            let t = t.split(['#', '?']).next().unwrap_or_default();
            let external = t.contains("://") || t.starts_with("mailto:") || t.starts_with('/');
            (!t.is_empty() && !external).then(|| t.to_string())
        })
        .collect()
}

/// Whether a line opens or closes a fenced code block (three or more
/// backticks or tildes), updating the open fence: a fence closes only on
/// a run of its own character at least as long as the one that opened it.
fn fence_line(line: &str, fence: &mut Option<(char, usize)>) -> bool {
    let t = line.trim_start();
    let Some(c) = t.chars().next().filter(|c| matches!(c, '`' | '~')) else {
        return false;
    };
    let run = t.chars().take_while(|&x| x == c).count();
    if run < 3 {
        return false;
    }
    match *fence {
        None => *fence = Some((c, run)),
        Some((open, len)) if open == c && run >= len && t[run..].trim().is_empty() => *fence = None,
        Some(_) => return false,
    }
    true
}

/// Each `../<skill>/SKILL.md` a body names, anywhere in it.
fn skill_refs(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find("../") {
        rest = &rest[at + 3..];
        let slug: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
            .collect();
        if !slug.is_empty() && rest[slug.len()..].starts_with("/SKILL.md") {
            out.push(format!("../{slug}/SKILL.md"));
        }
    }
    out
}

/// The word after each `mdkg` (or this binary's own name) in a body's
/// code (fenced blocks and inline spans) that could be a command: lowercase, never a flag or a
/// placeholder like `<command>`.
fn mdkg_commands(body: &str) -> Vec<String> {
    let mut code = Vec::new();
    let mut fence = None;
    for line in body.lines() {
        if fence_line(line, &mut fence) {
            continue;
        }
        let fenced = fence.is_some();
        if fenced {
            code.push(line.to_string());
        } else {
            code.extend(line.split('`').skip(1).step_by(2).map(String::from));
        }
    }
    let mut out = Vec::new();
    for text in &code {
        // Shell punctuation around a word, as in `id=$(mdkg new x)` or
        // `mdkg sync;`, doesn't hide it.
        let words: Vec<&str> = text
            .split(|c: char| c.is_whitespace() || "$()=;|&".contains(c))
            .map(|w| w.trim_matches(&[',', '.', ':', '"', '\''][..]))
            .filter(|w| !w.is_empty())
            .collect();
        for pair in words.windows(2) {
            let next = pair[1];
            let command = next.starts_with(|c: char| c.is_ascii_lowercase())
                && next
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
            if (pair[0] == "mdkg" || BIN == pair[0]) && command {
                out.push(next.to_string());
            }
        }
    }
    out
}

/// Each include in `f`'s SKILL.md that doesn't resolve, as an error at its
/// line (the mirrors keep it as a marker).
fn check_includes(
    root: &Path,
    f: &Folder,
    graph: &mut skill_md::Graph,
    diags: &mut Vec<Diagnostic>,
) {
    let file = f.dir.join("SKILL.md");
    let Ok(text) = std::fs::read_to_string(&file) else {
        return;
    };
    for include in skill_md::includes(&text) {
        if let Err(why) = graph.section(&include) {
            diags.push(
                Diagnostic::error(
                    Code::SkillIncludeUnresolved,
                    format!(
                        "the include of {}#{} can't be filled: {why}",
                        include.node, include.section
                    ),
                )
                .at(rel(root, &file), Some(include.line))
                .with_hint(
                    "name an accepted node by its id or a unique id prefix, and a heading it has",
                ),
            );
        }
    }
}

/// The rule handles a text names: `rule-` and the id characters after it,
/// at least eight of them.
fn rule_handles(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("rule-") {
        let before = rest[..at].chars().next_back();
        let tail = &rest[at + 5..];
        let n = tail
            .find(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
            .unwrap_or(tail.len());
        let handle = tail[..n].trim_end_matches('-');
        if before.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            && handle.chars().filter(char::is_ascii_hexdigit).count() >= 8
        {
            out.push(format!("rule-{}", handle.to_ascii_lowercase()));
        }
        rest = &tail[n..];
    }
    out
}

/// A warning for each accepted boundary rule (a `rule` node tagged
/// `boundary`) that no skill tagged `stage:review` links or includes: review
/// would never apply it. A link is the rule's id, or an id prefix no other
/// node shares, in the skill's text outside code fences and HTML comments;
/// an include counts when it can be filled.
fn uncited_rules(review: &[String], graph: &mut skill_md::Graph) -> Vec<Diagnostic> {
    if graph.index_nodes().is_err() {
        return Vec::new();
    }
    let mut cited = std::collections::HashSet::new();
    for text in review {
        for include in skill_md::includes(text) {
            if graph.section(&include).is_ok() {
                cited.extend(graph.node(&include.node).ok().map(|n| n.id.clone()));
            }
        }
        for handle in rule_handles(&skill_md::prose(text)) {
            cited.extend(graph.node(&handle).ok().map(|n| n.id.clone()));
        }
    }
    let Ok(index) = graph.index_nodes() else {
        return Vec::new();
    };
    index
        .iter()
        .filter(|n| {
            n.node_type == "rule"
                && n.tags.iter().any(|t| t == "boundary")
                && n.status.as_deref().is_none_or(|s| s == "accepted")
        })
        .filter(|n| !cited.contains(&n.id))
        .map(|n| {
            Diagnostic::warning(
                Code::SkillRuleUncited,
                format!(
                    "no skill tagged stage:review links or includes {} ({})",
                    n.id, n.title
                ),
            )
            .at(n.path.clone(), None)
            .with_hint(
                "name the rule by its id, or a prefix only it has, in a review skill outside code and comments, or include its section there",
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_references_are_found_outside_code_and_commands_inside_it() {
        let body = "[a](x.md) [b](<y z.md> \"t\") [c](http://e/x) [d](/abs) [e](#f)\n\
                    [g]: refs/g.md#h\n```\n[no](code.md) mdkg alpha\n```\n\
                    `mdkg beta --x` mdkg gamma `mdkg -v` `mdkg <cmd>` see ../k-s/SKILL.md";
        assert_eq!(body_links(body), ["x.md", "y z.md", "refs/g.md"]);
        assert_eq!(skill_refs(body), ["../k-s/SKILL.md"]);
        assert_eq!(mdkg_commands(body), ["alpha", "beta"]);
    }

    #[test]
    fn tilde_fences_and_shell_punctuation_are_code() {
        let body = "~~~sh\nmdkg obsolete;\n```\n[no](inside.md)\n~~~\n\
                    `x=$(mdkg gone)` [yes](out.md)\n````\n```\nmdkg still\n````\n";
        assert_eq!(body_links(body), ["out.md"]);
        assert_eq!(mdkg_commands(body), ["obsolete", "gone", "still"]);
    }

    /// The commands a body may name are the registry's: each operation's
    /// (the kernel's and the launcher's) and each excluded command's first
    /// word, the aliases and `help`.
    #[test]
    fn the_command_words_are_the_registrys() {
        let words = command_words(&[]);
        for word in ["skills", "skill", "hooks", "hook", "help", "claim", "room"] {
            assert!(words.contains(word), "{word}");
        }
        assert!(!words.contains("obsolete"));
        // A launcher's command (`install`, the CLI's launcher row) is the
        // host's to name.
        assert!(!words.contains("install"));
        let launcher = [crate::OpSpec {
            cli: &["install"],
            ..crate::registry::OPS[0]
        }];
        assert!(command_words(&launcher).contains("install"));
    }
}
