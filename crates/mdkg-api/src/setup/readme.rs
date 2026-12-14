//! Disposable ref-mode projection snapshot and stock `.mdkg/README.md`
//! conversion helpers for `setup`.

use std::path::{Path, PathBuf};

use mdkg_format::program::BIN;
use mdkg_graph::GraphError;

use super::{Setup, Source, git_some, io, refused};

/// Private, disposable view of the selected commit's projection inputs.
/// No shared cache, ref or configuration is changed for setup preflight or
/// read-only `doctor` checks.
pub(crate) struct ProjectionSource(pub(super) PathBuf, pub(super) Vec<PathBuf>);

impl Drop for ProjectionSource {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

impl ProjectionSource {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn read(top: &Path, tip: &str) -> Result<Self, GraphError> {
        use std::io::Write as _;
        // This process's own scratch folder (TMPDIR), never the caller's:
        // a private folder it writes and removes, not an input.
        let path =
            std::env::temp_dir().join(format!("mdkg-install-preview-{}", uuid::Uuid::now_v7()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&path).map_err(io)?;
        let mut source = Self(path, Vec::new());
        let mut objects = mdkg_git::ObjectReader::open(top).map_err(io)?;
        let mut stack = vec![(format!("{tip}:.mdkg"), PathBuf::from(".mdkg"), 0usize)];
        let mut bytes = 0u64;
        let mut entries = 0usize;
        while let Some((oid, prefix, depth)) = stack.pop() {
            if depth > 128 || bytes >= mdkg_graph::cache::MAX_REFRESH_BYTES {
                return Err(refused(
                    "install.unmergeable",
                    "projection source exceeds its preview limit",
                ));
            }
            let (info, children) = objects
                .tree(
                    &oid,
                    (4 << 20).min(mdkg_graph::cache::MAX_REFRESH_BYTES - bytes),
                )
                .map_err(io)?
                .ok_or_else(|| {
                    refused("install.unmergeable", "projection source tree is missing")
                })?;
            bytes += info.size;
            for child in children {
                entries += 1;
                if entries > 100_000 {
                    return Err(refused(
                        "install.unmergeable",
                        "projection source has too many entries",
                    ));
                }
                let name = std::str::from_utf8(&child.name).map_err(|_| {
                    refused("install.unmergeable", "projection source name is not UTF-8")
                })?;
                if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '\0'])
                {
                    return Err(refused(
                        "install.unmergeable",
                        "projection source has an invalid name",
                    ));
                }
                if depth == 0 && !matches!(name, "config.json" | "README.md" | "skills" | "hooks") {
                    continue;
                }
                let rel = prefix.join(name);
                if rel.as_os_str().len() > 4096 {
                    return Err(refused(
                        "install.unmergeable",
                        "projection source path is too long",
                    ));
                }
                match child.mode.as_str() {
                    "40000" => stack.push((child.oid, rel, depth + 1)),
                    "100644" | "100755" => {
                        let cap = mdkg_graph::cache::MAX_FILE_BYTES
                            .min(mdkg_graph::cache::MAX_REFRESH_BYTES.saturating_sub(bytes));
                        let (info, data) = objects
                            .contents(&child.oid, cap)
                            .map_err(io)?
                            .ok_or_else(|| {
                                refused("install.unmergeable", "projection source blob is missing")
                            })?;
                        if info.kind != "blob" {
                            return Err(refused(
                                "install.unmergeable",
                                "projection source is not a blob",
                            ));
                        }
                        bytes += info.size;
                        let out = source.0.join(rel);
                        if let Some(parent) = out.parent() {
                            std::fs::create_dir_all(parent).map_err(io)?;
                        }
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&out)
                            .map_err(io)?;
                        file.write_all(&data).map_err(io)?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt as _;
                            let mode = if child.mode == "100755" { 0o555 } else { 0o444 };
                            file.set_permissions(std::fs::Permissions::from_mode(mode))
                                .map_err(io)?;
                        }
                    }
                    // Omitted by the real cache, but not absent from Git.
                    _ => source.1.push(rel),
                }
            }
        }
        Ok(source)
    }
}

/// What conversion or adoption in ref mode should do with `.mdkg/README.md` on
/// the graph ref: replace an unchanged stock checkout guide,
/// note a stock ref guide written for a different setup, flag a customized
/// guide for review, or leave it as-is.
pub(super) enum ReadmeUpdate {
    Replace(String),
    SetupMismatch { guide_is_professional: bool },
    Customized,
    Keep,
}

impl ReadmeUpdate {
    pub(super) fn replacement(&self) -> Option<&str> {
        match self {
            Self::Replace(guide) => Some(guide.as_str()),
            Self::SetupMismatch { .. } | Self::Customized | Self::Keep => None,
        }
    }
}

pub(super) fn read_blob_text(top: &Path, rev: &str, path: &str) -> Option<String> {
    let mut objects = mdkg_git::ObjectReader::open(top).ok()?;
    blob_text(&mut objects, rev, path)
}

fn blob_text(objects: &mut mdkg_git::ObjectReader, rev: &str, path: &str) -> Option<String> {
    let spec = format!("{rev}:{path}");
    let (info, bytes) = objects.contents(&spec, 1 << 20).ok()??;
    if info.kind != "blob" {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Whether `rev` holds the shipped workflow skill, under SKILL.md or the
/// legacy SKILLS.md the skill reader still takes. An object store it
/// can't read counts as holding it, which keeps the full ref guide, the
/// choice before the skill was checked.
fn has_workflow_skill(objects: &mut mdkg_git::ObjectReader, rev: &str) -> bool {
    let canonical = crate::init::WORKFLOW_PATH;
    let legacy = canonical.replace("/SKILL.md", "/SKILLS.md");
    [canonical, legacy.as_str()].into_iter().any(|path| {
        match objects.info(&format!("{rev}:{path}")) {
            Ok(found) => found.is_some_and(|info| info.kind == "blob"),
            Err(_) => true,
        }
    })
}

pub(super) fn classify_readme(top: &Path, rev: &str, setup: Setup) -> ReadmeUpdate {
    let Ok(mut objects) = mdkg_git::ObjectReader::open(top) else {
        return ReadmeUpdate::Keep;
    };
    let Some(text) = blob_text(&mut objects, rev, crate::init::README_PATH) else {
        if matches!(
            objects.info(&format!("{rev}:{}", crate::init::README_PATH)),
            Ok(Some(_))
        ) {
            return ReadmeUpdate::Customized;
        }
        return ReadmeUpdate::Keep;
    };
    let normalized = text.replace("\r\n", "\n");
    // A graph-only init's guide becomes the graph-only ref guide, which
    // still tells how to add the skills it left out. Before 0.7.9 both
    // inits wrote one guide, so the source commit's workflow skill tells
    // them apart: the full ref guide opens by showing it.
    let graph_only = crate::init::converts_to_graph_only_ref_guide(&normalized, || {
        has_workflow_skill(&mut objects, rev)
    });
    let target = crate::init::ref_readme_for_init(Some(setup), graph_only);
    if normalized == target {
        return ReadmeUpdate::Keep;
    }
    // The recognizer also accepts CRLF for comparisons. Only the exact
    // bytes init wrote authorize replacing the file.
    if text == normalized && crate::init::is_stock_checkout_readme(&text) {
        return ReadmeUpdate::Replace(target);
    }
    if let Some(kind) = crate::init::stock_ref_guide(&normalized) {
        let guide_is_professional = kind == crate::init::StockRefGuide::Professional;
        let setup_is_professional = setup == Setup::Professional;
        if guide_is_professional != setup_is_professional {
            return ReadmeUpdate::SetupMismatch {
                guide_is_professional,
            };
        }
        return ReadmeUpdate::Keep;
    }
    ReadmeUpdate::Customized
}

/// A kept or adopted graph keeps its history. Use the classified tip as
/// the write base so a concurrent edit to the guide refuses the update.
pub(super) fn refresh(
    top: &Path,
    name: &str,
    tip: &str,
    guide: String,
    lock: &mdkg_graph::refwrite::GraphLock,
) -> Result<(), GraphError> {
    use crate::leases::graph::{from_ref, from_write};
    use mdkg_graph::refwrite::{Change, LockMode, Request};

    let graph = mdkg_graph::graphref::resolve(top)
        .map_err(from_ref)?
        .filter(|graph| graph.name == name)
        .ok_or_else(|| refused("graph.write_stale", "the graph ref changed during install"))?;
    let writer = graph.writer(top, LockMode::Local).map_err(from_ref)?;
    let request = Request {
        id: format!("install-{}", uuid::Uuid::now_v7()),
        base: Some(writer.snapshot_at(tip).map_err(from_write)?),
        changes: vec![Change::Put {
            path: crate::init::README_PATH.into(),
            bytes: guide.into_bytes(),
        }],
        message: "refresh the ref-mode guide".into(),
        trailers: Vec::new(),
    };
    let prepared = writer.prepare(lock, &request).map_err(from_write)?;
    let updated = writer.publish(lock, &prepared).map_err(from_write)?;
    writer.unpin(lock, &prepared).map_err(from_write)?;

    // Keep a clean managed view at the tip for doctor and checkout rollback.
    if let Some(view) = super::primary_slot(top)
        && super::checkout::admin_name(&graph.common, &view).is_some()
        && matches!(mdkg_git::symbolic_ref(&view, "HEAD"), Ok(None))
        && super::commit_of(&view, "HEAD").as_deref() == Some(tip)
        && !super::has_edits(&view)
    {
        super::git_ok(
            &view,
            &[
                "checkout",
                "-q",
                "--no-overwrite-ignore",
                "--detach",
                &updated.commit,
            ],
        )?;
    }
    Ok(())
}

/// Whether `commit` on the graph ref differs from `HEAD` under `paths` solely
/// by replacing an unchanged stock checkout README (current or prior release)
/// with a stock ref-mode README.
pub(super) fn stock_readme_diff_matches(
    top: &Path,
    commit: &str,
    paths: &[String],
    head_has_stock_readme: bool,
) -> bool {
    if !head_has_stock_readme {
        return false;
    }
    let mut diff = vec!["diff-tree", "-r", "-z", "--name-only", "HEAD", commit, "--"];
    diff.extend(paths.iter().map(String::as_str));
    let Some(out) = git_some(top, &diff) else {
        return false;
    };
    let changed: Vec<&str> = out.split('\0').filter(|s| !s.is_empty()).collect();
    if changed != [crate::init::README_PATH] {
        return false;
    }
    read_blob_text(top, commit, crate::init::README_PATH)
        .is_some_and(|t| crate::init::is_stock_ref_readme(&t))
}

pub(super) fn readme_note(
    src: &Source,
    update: &ReadmeUpdate,
    name: &str,
    setup: Setup,
    show_setup_notes: bool,
    dry_run: bool,
) -> Option<String> {
    let target_desc = match src {
        Source::Adopt { from, .. } => format!("adopted {from}"),
        Source::Keep(_) => format!("kept {name}"),
        Source::Create(_) | Source::Init => name.to_owned(),
    };
    match (src, update) {
        (_, ReadmeUpdate::Replace(_)) if dry_run => Some(format!(
            "would attempt to update {} on {name} to the ref-mode guide ({})",
            crate::init::README_PATH,
            setup.name()
        )),
        (_, ReadmeUpdate::Replace(_)) => Some(format!(
            "{} on {name} updated to the ref-mode guide ({})",
            crate::init::README_PATH,
            setup.name()
        )),
        (Source::Keep(_), _) if !show_setup_notes => None,
        (
            Source::Keep(_) | Source::Adopt { .. },
            ReadmeUpdate::SetupMismatch {
                guide_is_professional,
            },
        ) => Some(if *guide_is_professional {
            format!(
                "{} on {target_desc} holds the professional ref-mode guide (local-only \
                 integrations), while this clone uses {} setup; review its integration guidance \
                 if needed",
                crate::init::README_PATH,
                setup.name()
            )
        } else {
            format!(
                "{} on {target_desc} holds the local/personal ref-mode guide (committing shared \
                 integrations), while this clone uses professional setup (all projected \
                 integrations stay local via `.git/info/exclude`); review its integration \
                 guidance if needed",
                crate::init::README_PATH
            )
        }),
        (Source::Create(_), ReadmeUpdate::Customized) => Some(format!(
            "{} was customized, so conversion kept it on {name}; review it for ref mode \
             (`{BIN} install` refreshes mirrors instead of `{BIN} skills sync`, and there is no \
             `.worktrees/graph` checkout)",
            crate::init::README_PATH
        )),
        (Source::Keep(_) | Source::Adopt { .. }, ReadmeUpdate::Customized) => Some(format!(
            "{} on {target_desc} is customized; review it for ref mode (`{BIN} install` \
             refreshes mirrors instead of `{BIN} skills sync`, and there is no \
             `.worktrees/graph` checkout)",
            crate::init::README_PATH
        )),
        _ => None,
    }
}
