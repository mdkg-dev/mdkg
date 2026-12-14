//! The skills in `.mdkg/skills/`: each a folder holding a `SKILL.md` whose
//! frontmatter names it and says what it's for, as in mdkg 0.6.0. `list`
//! and `show` read them, with no process started; `validate` checks them
//! and the mirrors agents read (`.agents/skills/`, `.claude/skills/`),
//! which are the launcher's (mdkg-run) to write: `sync` and `add` leave
//! the writing to its installer. One implementation for every interface
//! (`skills.list`, `skills.show`, `skills.validate`, `skills.add`,
//! `skills.sync`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{Config, ErrorKind, GraphError, config};
use mdkg_ops::Report;
use mdkg_session::install::skill_md;
use mdkg_session::install::source::{SkillBlob, SkillFiles, SkillsSource};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::Call;
use crate::leases::graph::RefMode;

pub mod add;
pub mod mirrors;
pub mod validate;

/// Where skills live, relative to the root.
pub const SKILLS_DIR: &str = ".mdkg/skills";

/// One skill, as its SKILL.md frontmatter has it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SkillRecord {
    /// Its folder's name, which nodes' `skills` lists use.
    pub slug: String,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub authors: Vec<String>,
    pub links: Vec<String>,
    /// The SKILL.md, relative to the root.
    pub path: String,
    /// Whether the skill has a `scripts/` folder.
    pub has_scripts: bool,
    /// Whether the skill has a `references/` folder.
    pub has_references: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SkillsListData {
    /// How many skills are listed.
    pub count: usize,
    pub skills: Vec<SkillRecord>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SkillShowData {
    pub skill: SkillRecord,
    /// The SKILL.md body after the frontmatter; absent with `--meta`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Where the skill was read from.
    pub source: SkillSource,
}

/// Where `skills show` read a skill from: the worktree's own files, or,
/// in a linked worktree not on the branch work settles on, that branch's
/// committed skills.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SkillSource {
    /// `worktree` or `committed`.
    pub kind: String,
    /// The branch the skills were committed on, for `committed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// That branch's commit they were read from, for `committed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// A skill folder, before its SKILL.md is read.
#[derive(Debug)]
pub struct Folder {
    pub slug: String,
    pub dir: PathBuf,
}

pub fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Whether a slug is kebab-case, as 0.6.0 requires.
pub fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// The skill folders under `.mdkg/skills/`, by slug. A link is not a skill
/// folder: the mirrors copy only skills whose files are in the project.
pub fn folders(root: &Path) -> Result<Vec<Folder>, GraphError> {
    let dir = root.join(SKILLS_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(GraphError::failure(
                Code::IoReadFailed,
                format!("can't list {SKILLS_DIR}: {e}"),
            )
            .at(SKILLS_DIR, None));
        }
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_dir {
            continue;
        }
        let slug = entry.file_name().to_string_lossy().into_owned();
        found.push(Folder {
            slug,
            dir: entry.path(),
        });
    }
    found.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(found)
}

/// Skill folders from the selected checkout or the settle commit.
fn source_folders(source: &SkillsSource) -> Result<Vec<Folder>, GraphError> {
    let Some(committed) = &source.committed else {
        return folders(&source.dir);
    };
    let base = source.dir.join(SKILLS_DIR);
    Ok(committed
        .folders
        .keys()
        .map(|slug| Folder {
            slug: slug.clone(),
            dir: base.join(slug),
        })
        .collect())
}

fn committed_folder_link(slug: &str, code: Code, severity: Severity) -> Diagnostic {
    Diagnostic::new(code, severity, "the committed skill folder is a symlink")
        .at(format!("{SKILLS_DIR}/{slug}"), None)
}

/// A skill folder's SKILL.md (or the legacy SKILLS.md), with layout
/// errors and warnings.
fn skill_file(
    root: &Path,
    f: &Folder,
    committed: Option<&SkillFiles>,
    diags: &mut Vec<Diagnostic>,
) -> Option<PathBuf> {
    let canonical = f.dir.join("SKILL.md");
    let legacy = f.dir.join("SKILLS.md");
    let at = rel(root, &f.dir);
    let mut present = [false; 2];
    for (exists, file) in present.iter_mut().zip([&canonical, &legacy]) {
        *exists = match committed {
            Some(files) => match files.get(Path::new(file.file_name()?)) {
                Some(SkillBlob::Symlink) => {
                    diags.push(
                        Diagnostic::error(
                            Code::IoReadFailed,
                            "the committed skill file is a symlink",
                        )
                        .at(rel(root, file), None),
                    );
                    return None;
                }
                Some(SkillBlob::Regular { .. }) => true,
                None => false,
            },
            None => file.is_file(),
        };
    }
    match present {
        [true, true] => {
            diags.push(
                Diagnostic::error(Code::SkillBothFiles, "both SKILL.md and SKILLS.md exist")
                    .at(at, None),
            );
            None
        }
        [true, false] => Some(canonical),
        [false, true] => {
            diags.push(
                Diagnostic::warning(
                    Code::SkillLegacyFile,
                    "using the legacy SKILLS.md file name",
                )
                .at(rel(root, &legacy), None)
                .with_hint("rename the file to SKILL.md"),
            );
            Some(legacy)
        }
        [false, false] => {
            diags.push(Diagnostic::error(Code::SkillMissingFile, "missing SKILL.md").at(at, None));
            None
        }
    }
}

pub fn has_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// Reads one skill: its record and its body, or the errors that stop it.
pub fn read_skill(
    root: &Path,
    config: &Config,
    f: &Folder,
    lint: bool,
    diags: &mut Vec<Diagnostic>,
) -> Option<(SkillRecord, String)> {
    read_skill_from(root, config, f, None, lint, diags)
}

fn read_skill_from(
    root: &Path,
    config: &Config,
    f: &Folder,
    committed: Option<&SkillFiles>,
    lint: bool,
    diags: &mut Vec<Diagnostic>,
) -> Option<(SkillRecord, String)> {
    if !is_slug(&f.slug) {
        diags.push(
            Diagnostic::error(
                Code::NodeBadSkillSlug,
                "a skill's folder name must be kebab-case",
            )
            .at(rel(root, &f.dir), None),
        );
        return None;
    }
    let file = skill_file(root, f, committed, diags)?;
    let shown = rel(root, &file);
    let blob = match committed {
        Some(files) => Some(files.get(Path::new(file.file_name()?))?.bytes()?),
        None => None,
    };
    let len = blob
        .map(|bytes| bytes.len() as u64)
        .or_else(|| std::fs::metadata(&file).ok().map(|m| m.len()));
    let too_big = len.is_some_and(|len| len > config.limits.max_file_bytes);
    if too_big {
        diags.push(
            Diagnostic::error(
                Code::IndexLimitExceeded,
                format!(
                    "the file is over index.limits.max_file_bytes ({})",
                    config.limits.max_file_bytes
                ),
            )
            .at(shown, None),
        );
        return None;
    }
    let raw_text = match blob {
        Some(bytes) => std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(std::io::Error::other),
        None => std::fs::read_to_string(&file),
    };
    let raw_text = match raw_text {
        Ok(t) => t,
        Err(e) => {
            diags.push(
                Diagnostic::error(Code::IoReadFailed, format!("can't read the file: {e}"))
                    .at(shown, None),
            );
            return None;
        }
    };
    // Hyphenated Agent Skills keys read as their mdkg form, with a warning,
    // so such a skill is listed rather than refused.
    let (text, renamed) = mdkg_session::install::skill_md::canonical(&raw_text);
    for t in &renamed {
        let (from, to) = (&t.from, &t.to);
        let (message, hint) = if t.dropped {
            (
                format!("`{from}` is left out: the file also sets `{to}`"),
                format!("remove `{from}`, or `{to}`"),
            )
        } else {
            (
                format!("`{from}` reads as `{to}`"),
                format!("write `{to}` to say it in mdkg's own form"),
            )
        };
        diags.push(
            Diagnostic::warning(Code::SkillKeyTranslated, message)
                .at(shown.clone(), None)
                .with_hint(hint),
        );
    }
    let parsed = if lint {
        match skill_md::yaml::parse_frontmatter(&text) {
            Ok(p) => p,
            Err(e) => {
                let mut diag = Diagnostic::error(e.code, e.message).at(shown, Some(e.line));
                if let Some(shipped) = crate::init::shipped_skill(&f.slug) {
                    diag = diag.with_hint(format!(
                        "quote the value, or refresh the shipped skill with `{BIN} skills add {} --replace`",
                        shipped.slug
                    ));
                }
                diags.push(diag);
                return None;
            }
        }
    } else {
        match skill_md::yaml::parse_frontmatter_lenient(&text) {
            Ok(p) => p,
            Err(e) => {
                diags.push(Diagnostic::error(e.code, e.message).at(shown, Some(e.line)));
                return None;
            }
        }
    };
    let mut problems = Vec::new();
    if lint {
        for (line_no, key) in &parsed.unquoted_list_colons {
            diags.push(
                Diagnostic::warning(
                    Code::SkillInvalid,
                    format!(
                        "{key}: unquoted ':' in a flow list item fails older or strict YAML parsers (such as macOS Ruby Psych)"
                    ),
                )
                .at(shown.clone(), Some(*line_no))
                .with_hint(
                    "quote flow-list items containing ':' (for example [\"stage:plan\"])",
                ),
            );
        }
    }
    let mut text_field = |key: &str, required: bool| -> Option<String> {
        match parsed.get(key) {
            Some(skill_md::yaml::SkillValue::String(v)) if !v.trim().is_empty() => Some(v.clone()),
            Some(skill_md::yaml::SkillValue::String(_)) => {
                problems.push(format!("{key} must be a non-empty string"));
                None
            }
            Some(skill_md::yaml::SkillValue::Null) => {
                problems.push(format!(
                    "{key} parsed as YAML null; wrap it in quotes if it should be text"
                ));
                None
            }
            Some(skill_md::yaml::SkillValue::Bool(_)) => {
                problems.push(format!(
                    "{key} parsed as YAML boolean; wrap it in quotes if it should be text"
                ));
                None
            }
            Some(skill_md::yaml::SkillValue::Number(_)) => {
                problems.push(format!(
                    "{key} parsed as YAML number; wrap it in quotes if it should be text"
                ));
                None
            }
            None if !required => None,
            _ => {
                problems.push(if required {
                    format!("{key} is required and must be a non-empty string")
                } else {
                    format!("{key} must be a non-empty string when set")
                });
                None
            }
        }
    };
    let name = text_field("name", true);
    let description = text_field("description", true);
    let version = text_field("version", false);
    let mut list = |key: &str| -> Vec<String> {
        match parsed.get(key) {
            None => Vec::new(),
            Some(skill_md::yaml::SkillValue::List(items)) => items.clone(),
            Some(_) => {
                problems.push(format!("{key} must be a list"));
                Vec::new()
            }
        }
    };
    let tags: Vec<String> = list("tags").iter().map(|t| t.to_lowercase()).collect();
    let authors: Vec<String> = list("authors").iter().map(|a| a.to_lowercase()).collect();
    let links = list("links");
    list("scripts");
    match parsed.get("invocation") {
        None => {}
        Some(skill_md::yaml::SkillValue::String(s)) if s == "auto" || s == "explicit" => {}
        Some(_) => problems.push("invocation must be auto or explicit".into()),
    }
    // A projection that would have to choose (two keys for one mirror key,
    // or `invocation` against Claude's own key) is refused, so the author
    // chooses.
    // Checked for the configured mirrors, or both standard ones when none
    // is configured.
    let standard = [".claude/skills".to_string(), ".agents/skills".to_string()];
    let targets = if config.skill_mirror_targets.is_empty() {
        &standard[..]
    } else {
        &config.skill_mirror_targets[..]
    };
    let mirrors: Vec<_> = targets
        .iter()
        .map(|m| mdkg_session::install::skill_md::mirror_harnesses(root, m))
        .collect();
    problems.extend(mdkg_session::install::skill_md::conflicts(&text, &mirrors));
    if lint {
        diags.extend(key_warnings(&parsed, &shown));
    }
    if !problems.is_empty() {
        diags.push(Diagnostic::error(Code::SkillInvalid, problems.join("; ")).at(shown, None));
        return None;
    }
    let (Some(name), Some(description)) = (name, description) else {
        return None;
    };
    let has_subfolder = |name: &str| match committed {
        Some(files) => files
            .keys()
            .any(|path| path != Path::new(name) && path.starts_with(name)),
        None => has_dir(&f.dir.join(name)),
    };
    Some((
        SkillRecord {
            slug: f.slug.clone(),
            name,
            description,
            tags,
            version,
            authors,
            links,
            path: shown,
            has_scripts: has_subfolder("scripts"),
            has_references: has_subfolder("references"),
        },
        parsed.body,
    ))
}

/// The keys mdkg reads from a SKILL.md.
const SKILL_KEYS: &[&str] = &[
    "name",
    "description",
    "tags",
    "version",
    "authors",
    "links",
    "invocation",
    "scripts",
];

/// A warning for each frontmatter key mdkg doesn't keep: another core key
/// (mirrors carry it as written, and mdkg ignores it), and a harness key
/// with more than one field (no mirror carries it). Other extension keys
/// are data, carried as written.
fn key_warnings(fm: &skill_md::yaml::ParsedSkill, shown: &str) -> Vec<Diagnostic> {
    use mdkg_session::install::skill_md::{harness_key, projected_key};
    let mut out = Vec::new();
    for key in fm.keys() {
        let message = if SKILL_KEYS.contains(&key) || projected_key(key) {
            continue;
        } else if harness_key(key) {
            format!("`{key}` has more than one field after its harness, so no mirror carries it")
        } else if key.starts_with("x-") {
            continue;
        } else {
            format!(
                "`{key}` isn't a skill key mdkg keeps: it ignores it, and every mirror carries \
                 it as written"
            )
        };
        out.push(
            Diagnostic::warning(Code::SkillKeyIgnored, message)
                .at(shown, None)
                .with_hint(
                    "for one harness, write it as x-claude.<field>, x-codex.<field> or \
                     x-opencode.<field>; mdkg's own keys are name, description, tags, version, \
                     authors, links, invocation and scripts",
                ),
        );
    }
    out
}

pub fn not_found() -> GraphError {
    // The slug is typed text, so it isn't echoed in an error.
    GraphError::not_found(
        Code::SkillNotFound,
        format!("no such skill in {SKILLS_DIR}"),
    )
    .with_hint(format!("`{BIN} skills list` lists the skills"))
}

/// Whether a listed skill needs any or all of the wanted tags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TagsMode {
    #[default]
    Any,
    All,
}

/// `skills list`'s request: the tags to filter by, and how.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// Tags (such as `stage:plan`), as a list or one comma-separated text.
    #[serde(default, deserialize_with = "comma_list")]
    #[schemars(with = "TagList")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub tags_mode: Option<TagsMode>,
}

/// `skills show`'s request: the skill's slug, and whether to leave out
/// its body.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    pub slug: String,
    #[serde(default)]
    pub meta: bool,
}

/// A list given as an array of texts, or as one text of comma-separated
/// values (a query's form).
#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum TagList {
    One(String),
    Many(Vec<String>),
}

fn comma_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match TagList::deserialize(d)? {
        TagList::One(s) => s.split(',').map(str::to_owned).collect(),
        TagList::Many(v) => v,
    })
}

/// A refusal as a report.
fn failed<T>(e: GraphError) -> Report<T> {
    Report::refused(e.kind, *e.diagnostic)
}

/// The graph ref the call's interface bound with the graph's files, in
/// ref mode; `None` on a checkout's graph.
fn ref_mode(call: &Call) -> Result<Option<Arc<RefMode>>, GraphError> {
    Ok(crate::leases::inputs::Inputs::of(call)?.ref_context)
}

/// A launcher error as the skills operations report it.
fn run_error(e: mdkg_session::RunError) -> GraphError {
    let kind = match e.kind {
        mdkg_session::ErrorKind::Usage => ErrorKind::Usage,
        mdkg_session::ErrorKind::NotFound => ErrorKind::NotFound,
        mdkg_session::ErrorKind::Failure => ErrorKind::Failure,
        mdkg_session::ErrorKind::Conflict => ErrorKind::Conflict,
    };
    let mut d = Diagnostic::error(
        Code::parse(&e.code).unwrap_or(Code::IoWriteFailed),
        e.message,
    );
    d.hint = e.hint;
    d.path = e.path;
    GraphError::new(kind, d)
}

/// The folder whose `.mdkg/skills/` `list`, `show` and the mirror check
/// read, and the graph their includes are filled from, for the graph files
/// at `root`: in ref mode `root` itself (the graph cache); in checkout mode
/// the kernel's one rule, which sync projects from
/// ([`mdkg_session::install::source::skills_source`]). `validate` checks `root`'s own
/// files, so an author's edit is checked before it merges.
fn source(root: &Path, ref_mode: bool) -> Result<SkillsSource, GraphError> {
    if ref_mode {
        return Ok(SkillsSource::worktree(root));
    }
    mdkg_session::install::source::skills_source(root).map_err(run_error)
}

/// `skills.list`: the skills, filtered by the request's tags ([`list_at`]).
pub(crate) fn list(call: &Call, req: &ListRequest) -> Report<SkillsListData> {
    let found = (|| {
        let root = call.files()?;
        Ok((root, source(root, ref_mode(call)?.is_some())?))
    })();
    match found {
        Ok((root, source)) => list_at(root, &source, req),
        Err(e) => failed(e),
    }
}

/// `skills.show`: one skill, and where it was read from ([`show_at`]).
pub(crate) fn show(call: &Call, req: &ShowRequest) -> Report<SkillShowData> {
    let found = (|| {
        let root = call.files()?;
        Ok((root, source(root, ref_mode(call)?.is_some())?))
    })();
    let (root, source) = match found {
        Ok(found) => found,
        Err(e) => return failed(e),
    };
    let from = match &source.committed {
        Some(c) => SkillSource {
            kind: "committed".into(),
            branch: Some(c.branch.clone()),
            commit: Some(c.commit.clone()),
        },
        None => SkillSource {
            kind: "worktree".into(),
            branch: None,
            commit: None,
        },
    };
    show_at(root, &source, from, req)
}

/// The skills in the selected source, using the graph's config at `root`,
/// filtered by the request's tags. A
/// skill that can't be read is skipped, with its problem as a warning: `skills
/// validate` is where it fails.
fn list_at(root: &Path, source: &SkillsSource, req: &ListRequest) -> Report<SkillsListData> {
    let config = match config::load(root) {
        Ok(c) => c,
        Err(e) => return failed(e),
    };
    let wanted: Vec<String> = req
        .tags
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let all = req.tags_mode == Some(TagsMode::All);
    let mut diags = Vec::new();
    if let Some(committed) = &source.committed {
        diags.extend(
            committed
                .linked_folders
                .iter()
                .map(|slug| committed_folder_link(slug, Code::IoReadFailed, Severity::Warning)),
        );
    }
    let mut skills = Vec::new();
    let found = match source_folders(source) {
        Ok(f) => f,
        Err(e) => return failed(e),
    };
    for f in found {
        let committed = source.committed.as_ref().map(|c| &c.folders[&f.slug]);
        if let Some((skill, _)) = read_skill_from(root, &config, &f, committed, false, &mut diags) {
            let has = |t: &String| skill.tags.contains(t);
            let keep = wanted.is_empty()
                || if all {
                    wanted.iter().all(has)
                } else {
                    wanted.iter().any(has)
                };
            if keep {
                skills.push(skill);
            }
        }
    }
    let mut report = Report::ok(SkillsListData {
        count: skills.len(),
        skills,
    });
    report.diagnostics.extend(diags.into_iter().map(|mut d| {
        d.severity = Severity::Warning;
        d
    }));
    report
}

/// One skill from the selected source: its record, body unless `meta`,
/// and provenance.
fn show_at(
    root: &Path,
    source: &SkillsSource,
    from: SkillSource,
    req: &ShowRequest,
) -> Report<SkillShowData> {
    let config = match config::load(root) {
        Ok(c) => c,
        Err(e) => return failed(e),
    };
    if source
        .committed
        .as_ref()
        .is_some_and(|c| c.linked_folders.contains(&req.slug))
    {
        return Report::refused(
            ErrorKind::Validation,
            committed_folder_link(&req.slug, Code::IoReadFailed, Severity::Error),
        );
    }
    let found = match source_folders(source) {
        Ok(f) => f.into_iter().find(|f| f.slug == req.slug),
        Err(e) => return failed(e),
    };
    let Some(f) = found else {
        return failed(not_found());
    };
    let mut diags = Vec::new();
    let committed = source.committed.as_ref().map(|c| &c.folders[&f.slug]);
    match read_skill_from(root, &config, &f, committed, false, &mut diags) {
        Some((skill, body)) => {
            let mut report = Report::ok(SkillShowData {
                skill,
                body: (!req.meta).then_some(body),
                source: from,
            });
            report.diagnostics = diags;
            report
        }
        None => Report {
            data: None,
            diagnostics: diags,
            failure: Some(ErrorKind::Validation),
            busy: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_session::install::skill_md::yaml::{
        decode_scalar, parse_flow_list, parse_frontmatter,
    };

    /// A quoted value reads as YAML reads it; anything else as written.
    #[test]
    fn quoted_values_are_decoded_once() {
        assert_eq!(decode_scalar("plain \"text\"").unwrap(), "plain \"text\"");
        assert_eq!(
            decode_scalar("\"a \\\"b\\\" \\n\\t\\u00e9\\x41\\\\\"").unwrap(),
            "a \"b\" \n\t\u{e9}A\\"
        );
        assert_eq!(decode_scalar("'it''s'").unwrap(), "it's");
        assert_eq!(decode_scalar("\"\\\\u0041\"").unwrap(), "\\u0041");
        assert!(decode_scalar("\"bad \\q\"").is_err());
        assert!(decode_scalar("\"a \" b\"").is_err());
        assert!(decode_scalar("'a ' b'").is_err());
        assert!(decode_scalar("\"\\u00g1\"").is_err());
        assert!(decode_scalar("\"").is_err());
        assert!(decode_scalar("'").is_err());
        // Unquoted `: `, trailing `:`, and leading YAML indicators fail.
        assert!(decode_scalar("whatever the agent: mdkg").is_err());
        assert!(decode_scalar("ends with:").is_err());
        assert!(decode_scalar("`code`").is_err());
        assert!(decode_scalar("@mention").is_err());
        assert!(decode_scalar("- item").is_err());
        assert_eq!(
            decode_scalar("\"whatever the agent: mdkg\"").unwrap(),
            "whatever the agent: mdkg"
        );
        // Flow lists decode quoted items (including embedded commas/escapes) and flag unquoted colons.
        assert_eq!(
            parse_flow_list(r#"["stage:plan", "stage:execute", "mdkg"]"#).unwrap(),
            (
                vec!["stage:plan".into(), "stage:execute".into(), "mdkg".into()],
                false
            )
        );
        assert_eq!(
            parse_flow_list(r#"["one,,two", "scripts/it\"s.sh"]"#).unwrap(),
            (vec!["one,,two".into(), "scripts/it\"s.sh".into()], false)
        );
        assert_eq!(
            parse_flow_list("[stage:plan, mdkg]").unwrap(),
            (vec!["stage:plan".into(), "mdkg".into()], true)
        );
        assert!(parse_flow_list("[stage: plan]").is_err());
        assert!(parse_flow_list("[stage:]").is_err());
        assert!(parse_flow_list("[a[b]]").is_err());
        assert!(parse_flow_list("[\"unclosed]").is_err());
        // A comment ends the value, after a closing quote or in a plain one.
        assert_eq!(decode_scalar("\"a\\nb\" # why").unwrap(), "a\nb");
        assert_eq!(decode_scalar("'it''s'\t# why").unwrap(), "it's");
        assert_eq!(decode_scalar("plain # why").unwrap(), "plain");
        assert_eq!(decode_scalar("a#b c").unwrap(), "a#b c");
        assert!(decode_scalar("\"a\"# no space").is_err());
        assert!(decode_scalar("\"unclosed").is_err());
    }

    #[test]
    fn valid_yaml_constructs_and_indented_key_rejection() {
        let valid = "---\nname: sample\ndescription: >-\n  First line\n  second line\ntags: [\"one,,two\", \"stage:plan\"]\nx-example.options: {limit: 3}\n---\nBody\n";
        let parsed = parse_frontmatter(valid).expect("valid YAML frontmatter must parse");
        assert_eq!(parsed.get("name").and_then(|v| v.as_str()), Some("sample"));
        assert_eq!(
            parsed.get("description").and_then(|v| v.as_str()),
            Some("First line second line")
        );
        assert_eq!(
            parsed.get("tags").and_then(|v| v.as_list()),
            Some(&["one,,two".to_string(), "stage:plan".to_string()][..])
        );
        assert!(parsed.get("x-example.options").is_some());

        // Leading indentation on a top-level mapping key is invalid YAML and must fail.
        let indented = "---\nname: sample\n description: Fine\n---\nBody\n";
        let err = parse_frontmatter(indented).expect_err("indented top-level key must fail");
        assert_eq!(err.line, 3);
    }

    #[test]
    fn slugs_are_kebab_case() {
        assert!(is_slug("pursue-mdkg-goal"));
        assert!(is_slug("a1"));
        assert!(!is_slug(""));
        assert!(!is_slug("-a"));
        assert!(!is_slug("a--b"));
        assert!(!is_slug("A"));
        assert!(!is_slug("a_b"));
    }

    /// Every shipped skill, and each mirror projection of it, parses as
    /// strict YAML with no unquoted `:` in a flow-list item (which strict
    /// loaders such as Ruby Psych reject), keeps the canonical tags, has
    /// no key mdkg would warn about, and passes [`strict_shape`].
    #[test]
    fn shipped_skills_and_mirrors_pass_strict_yaml_check() {
        use mdkg_session::Harness;
        for shipped in &crate::init::SHIPPED_SKILLS {
            let canonical = shipped.text;
            let projected = |harnesses: &[Harness]| {
                String::from_utf8(skill_md::project(canonical.as_bytes(), harnesses)).expect("utf8")
            };
            let tags = parse_frontmatter(canonical)
                .expect("canonical parses")
                .get("tags")
                .and_then(|v| v.as_list())
                .map(<[String]>::to_vec)
                .unwrap_or_default();
            assert!(!tags.is_empty(), "{}: no tags", shipped.slug);
            for (label, text) in [
                ("canonical", canonical.to_string()),
                ("claude", projected(&[Harness::Claude])),
                (
                    "codex-opencode",
                    projected(&[Harness::Codex, Harness::OpenCode]),
                ),
                ("joined", projected(&Harness::ALL)),
            ] {
                let label = format!("{} {label}", shipped.slug);
                let parsed = parse_frontmatter(&text)
                    .unwrap_or_else(|e| panic!("{label}: unexpected YAML parse error: {e:?}"));
                assert!(
                    parsed.unquoted_list_colons.is_empty(),
                    "{label}: {:?}",
                    parsed.unquoted_list_colons
                );
                assert_eq!(
                    parsed.get("tags").and_then(|v| v.as_list()),
                    Some(&tags[..]),
                    "{label}"
                );
                assert_eq!(strict_shape(&text), Ok(()), "{label}");
                if label.ends_with("canonical") {
                    let warnings = key_warnings(&parsed, shipped.path);
                    assert!(warnings.is_empty(), "{label}: {warnings:?}");
                }
            }
        }
    }

    /// A shape check of a SKILL.md frontmatter that holds for any strict
    /// YAML loader, independent of mdkg's own parser: only printable
    /// characters and LF (no tab, no other control character, no BOM or
    /// Unicode line separator), each line a top-level `key: value`, every
    /// flow list `[...]` with each item a plain `[a-z0-9-]` word or a
    /// double-quoted string with no escape, and every other value either
    /// such a plain word, a dotted version, or such a quoted string.
    fn strict_shape(text: &str) -> Result<(), String> {
        let body = text.strip_prefix("---\n").ok_or("no opening ---")?;
        let (fm, _) = body.split_once("\n---\n").ok_or("no closing ---")?;
        if let Some(c) = fm.chars().find(|c| {
            (c.is_control() && *c != '\n')
                || matches!(
                    c,
                    '\u{feff}' | '\u{fffe}' | '\u{ffff}' | '\u{2028}' | '\u{2029}'
                )
        }) {
            return Err(format!("character U+{:04X}", u32::from(c)));
        }
        let plain = |s: &str| {
            !s.is_empty()
                && s != "-"
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        };
        let quoted = |s: &str| {
            s.len() >= 2
                && s.starts_with('"')
                && s.ends_with('"')
                && !s[1..s.len() - 1].contains(['"', '\\'])
        };
        let mut seen = std::collections::BTreeSet::new();
        for line in fm.lines() {
            let (key, value) = line
                .split_once(": ")
                .ok_or(format!("not `key: value`: {line}"))?;
            if !plain(key) {
                return Err(format!("key {key:?}"));
            }
            if !seen.insert(key) {
                return Err(format!("key {key} twice"));
            }
            let ok = match value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                Some(items) => items.split(", ").all(|i| plain(i) || quoted(i)),
                None => plain(value) || quoted(value),
            };
            if !ok {
                return Err(format!("value of {key}: {value}"));
            }
        }
        Ok(())
    }

    /// The shape check catches what mdkg's lenient reading lets through:
    /// a vertical tab inside a quoted item, an unquoted `:` item, an
    /// escaped quote, a bare `-` value, the non-characters U+FFFE and
    /// U+FFFF, and a duplicate top-level key.
    #[test]
    fn strict_shape_refuses_what_strict_loaders_refuse() {
        let ok = "---\nname: a\ndescription: \"d: x\"\ntags: [\"stage:plan\", b]\nversion: 0.1.0\n---\nbody\n";
        assert_eq!(strict_shape(ok), Ok(()));
        for bad in [
            ok.replace("[\"stage:plan\", b]", "[\"stage:plan\", \"a\u{0B}b\"]"),
            ok.replace("[\"stage:plan\", b]", "[stage:plan, b]"),
            ok.replace("\"d: x\"", "\"d \\\" x\""),
            ok.replace("name: a", "name:\ta"),
            ok.replace("name: a", "name: -"),
            ok.replace("[\"stage:plan\", b]", "[\"stage:plan\", -]"),
            ok.replace("\"d: x\"", "\"d\u{fffe}\""),
            ok.replace("\"d: x\"", "\"d\u{ffff}\""),
            ok.replace("version: 0.1.0", "version: 0.1.0\nname: b"),
        ] {
            assert!(strict_shape(&bad).is_err(), "{bad:?}");
        }
    }
}
