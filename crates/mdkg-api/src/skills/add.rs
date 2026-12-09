//! `skills.add` and `skills.sync`: a skill the binary ships written into
//! `.mdkg/skills/` under an exact lease on its SKILL.md, and the mirrors
//! synced. The writing of mirrors is the launcher's installer (mdkg-run),
//! the one place they're written.

use std::path::{Path, PathBuf};

use mdkg_coord::{Command, Mode, Outcome, Scope, Source};
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::git as raw;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{GraphError, config};
use mdkg_ops::Report;
use mdkg_session::RunError;
use mdkg_session::install::{Action, Change, InstallReport};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::SKILLS_DIR;
use crate::leases::graph::graph_error;
use crate::leases::inputs::Inputs;
use crate::leases::repo::Repo;
use crate::store::store_error;
use crate::{Call, GraphRef as _};

/// `skills add`'s request: the shipped skill's slug, and whether to take
/// the shipped copy over one that differs.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddRequest {
    pub slug: String,
    #[serde(default)]
    pub replace: bool,
}

/// `skills sync`'s request: with `dry_run`, what would change, and
/// nothing written.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyncRequest {
    pub dry_run: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SkillAddData {
    pub slug: String,
    /// The SKILL.md written, relative to the root.
    pub path: String,
    /// `created`, `replaced` (with `--replace`), or `kept` when it was
    /// already there as shipped.
    pub action: String,
    /// The mirror files the sync wrote (none in ref mode, where `install`
    /// mirrors the graph ref's skills).
    pub mirrored: Vec<Change>,
    /// The commit that recorded the change: on the graph ref in ref mode,
    /// on the checkout's branch in checkout mode (absent when nothing
    /// changed, and outside git).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The changesets that commit recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changesets: Vec<String>,
}

/// `skills.sync`: `.mdkg/skills/` copied into the mirror folders agents
/// read. In ref mode the skills are on the graph ref and the checkout has
/// no `.mdkg/skills/`: sync would remove every mirror install wrote, so it
/// refuses before touching a file; install refreshes the mirrors, and
/// `skills add` publishes to the graph ref.
pub(crate) fn sync(call: &Call, req: &SyncRequest) -> Report<InstallReport> {
    (|| {
        refuse_in_ref_mode(call, "skills sync")?;
        // A dry run writes nothing, so a read-only call may make one.
        if !req.dry_run {
            writable(call, "skills sync")?;
        }
        sync_report(call.files()?, &Inputs::of(call)?, req.dry_run)
    })()
    .map_or_else(crate::op::failed, Report::ok)
}

/// A read-only call writes nothing: `command` writes the skills or their
/// mirrors, so it's refused before anything is read.
fn writable(call: &Call, command: &str) -> Result<(), GraphError> {
    if !call.read_only() {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::StoreReadOnly,
        format!("{command} writes, and the call is read-only; nothing was written"),
    )
    .with_hint(format!("run {command} on a call opened for writes")))
}

fn refuse_in_ref_mode(call: &Call, command: &str) -> Result<(), GraphError> {
    let Some(mode) = super::ref_mode(call)? else {
        return Ok(());
    };
    Err(GraphError::usage(
        Code::SkillRefMode,
        format!(
            "`{BIN} {command}` works on a checkout-mode graph, and this repository's graph is on {}",
            mode.graph.name
        ),
    )
    .with_hint(format!(
        "in ref mode, `{BIN} install` refreshes the skill mirrors from the graph ref, and \
         `{BIN} skills add` publishes a shipped skill there"
    )))
}

/// Install's undo folder for the checkout `top`, or `None` outside git:
/// what `skills sync` changes is recorded there, so `install --undo` still
/// puts every file back as it was before install first changed it.
fn install_undo_dir(top: &Path) -> Option<PathBuf> {
    let common = raw::common_dir(top).and_then(std::fs::canonicalize).ok()?;
    Some(mdkg_session::install::record::undo_dir(
        &common.join("mdkg").join("install"),
        top,
    ))
}

/// The installer's skill-mirror sync, after checking the config's mirror
/// folders are the two it writes.
fn sync_report(root: &Path, inputs: &Inputs, dry_run: bool) -> Result<InstallReport, GraphError> {
    let config = config::load(root)?;
    // A config that lists its projections names only mirrors sync writes
    // (`skills:.agents/skills`, `skills:.claude/skills`), any of them.
    let declared = mdkg_session::projection::Projections::read(root)
        .map_err(super::run_error)?
        .declared();
    // Without the list, the installer writes these two only; a config
    // naming others would have sync succeed while the folders it names
    // stay missing.
    let mut targets: Vec<&str> = config
        .skill_mirror_targets
        .iter()
        .map(|t| t.trim_end_matches('/'))
        .collect();
    targets.sort_unstable();
    targets.dedup();
    if !declared && targets != [".agents/skills", ".claude/skills"] {
        return Err(GraphError::usage(
            Code::SkillMirrorTargetsUnsupported,
            "skills sync writes .agents/skills and .claude/skills, and customization.skill_mirrors.targets names other folders",
        )
        .at(config::CONFIG_PATH, None)
        .with_hint("set customization.skill_mirrors.targets to [\".agents/skills\", \".claude/skills\"], or copy the skills yourself"));
    }
    let repo = inputs.repo(root)?;
    // As install: the mirrors sit beside the graph at the worktree's top.
    refuse_below_top(&repo)?;
    // The mirrors are written under the graph writers' lock in the shared
    // graph checkout: the CLI holds it from before its first read, and so
    // does `skills add`; any other writer takes it here. Dry-run previews
    // inspect the checkout without taking locks or recovering journals.
    let _writer = if dry_run {
        let _ = mdkg_session::install::worktree::inspect_graph_writable(&repo.top)
            .map_err(RunError::into_graph_error)?;
        None
    } else {
        mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
            .map_err(RunError::into_graph_error)?
    };
    mdkg_session::install::mirrors::sync_skills(
        &repo.top,
        dry_run,
        install_undo_dir(&repo.top).as_deref(),
    )
    .map_err(super::run_error)
}

/// Mirrors need the graph at the worktree's top.
fn refuse_below_top(repo: &Repo) -> Result<(), GraphError> {
    if repo.prefix.is_empty() {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::InstallUnsupportedLayout,
        format!(
            "the graph is in {} below the worktree's top; skill mirrors need it at the top",
            repo.prefix.trim_end_matches('/')
        ),
    ))
}

/// The skills the binary ships, by slug.
fn bundled(slug: &str) -> Option<&'static str> {
    crate::init::shipped_skill(slug).map(|s| s.text)
}

/// The shipped skills' slugs, for a hint: `a, b`.
fn shipped_slugs() -> String {
    crate::init::SHIPPED_SKILLS
        .iter()
        .map(|s| s.slug)
        .collect::<Vec<_>>()
        .join(", ")
}

/// How a shipped skill meets the copy already there.
fn add_action(
    have: Option<&[u8]>,
    text: &str,
    replace: bool,
    rel: &str,
) -> Result<&'static str, GraphError> {
    match have {
        None => Ok("created"),
        Some(have) if have == text.as_bytes() => Ok("kept"),
        Some(_) if replace => Ok("replaced"),
        Some(_) => Err(GraphError::usage(
            Code::SkillExists,
            "the skill is already here, changed from what the binary ships",
        )
        .at(rel.to_owned(), None)
        .with_hint(format!(
            "edit it in place, or take the shipped copy with `{BIN} skills add <slug> --replace` (it replaces the project's own changes)"
        ))),
    }
}

/// The skill's current bytes at `path`, `None` when there's none; a link
/// or folder there is refused, never followed.
fn current_skill(path: &Path, rel: &str) -> Result<Option<Vec<u8>>, GraphError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => std::fs::read(path)
            .map(Some)
            .map_err(|e| GraphError::failure(Code::IoReadFailed, format!("can't read {rel}: {e}"))),
        Ok(_) => Err(GraphError::usage(
            Code::SkillExists,
            "the skill's SKILL.md isn't a regular file",
        )
        .at(rel.to_owned(), None)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(GraphError::failure(
            Code::IoReadFailed,
            format!("can't read {rel}: {e}"),
        )),
    }
}

/// `skills.add`: writes a skill the binary ships into `.mdkg/skills/`,
/// then syncs the mirrors. An existing SKILL.md that differs is the
/// project's own, so it's refused unless `replace` says to take the
/// shipped copy. In ref mode the skill is published on the graph ref under
/// an exact lease on its SKILL.md, and `install` mirrors it; in a
/// checkout-mode git checkout it's committed on the checkout's branch
/// under that lease, as `config set` commits the config. Outside git, or
/// before the branch's first commit, it's written in place.
pub(crate) fn add(call: &Call, req: &AddRequest) -> Report<SkillAddData> {
    let mut notices = Vec::new();
    let mut report = added(call, req, &mut notices).unwrap_or_else(crate::op::failed);
    notices.append(&mut report.diagnostics);
    report.diagnostics = notices;
    report
}

fn added(
    call: &Call,
    req: &AddRequest,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<SkillAddData>, GraphError> {
    // Every branch below writes, the in-place one outside git included.
    writable(call, "skills add")?;
    let root = call.files()?;
    let config = config::load(root)?;
    let slug = req.slug.as_str();
    let Some(text) = bundled(slug) else {
        return Err(GraphError::not_found(
            Code::SkillNotFound,
            "the binary ships no skill by that name",
        )
        .with_hint(format!("shipped skills: {}", shipped_slugs())));
    };
    let rel = format!("{SKILLS_DIR}/{slug}/SKILL.md");
    let inputs = Inputs::of(call)?;
    let ref_mode = inputs.ref_context.is_some();
    // In ref mode, and in a checkout-mode git checkout, the skill is
    // committed under an exact lease; outside git, or on a branch with no
    // commit yet (fresh `init`), it's written in place, as init writes it.
    let committed = || inputs.repo(root).is_ok_and(|r| raw::head(&r.top).is_ok());
    if ref_mode || committed() {
        let repo = inputs.repo(root)?;
        if !ref_mode {
            // Mirrors need the graph at the worktree's top: refused before
            // anything is committed.
            refuse_below_top(&repo)?;
        }
        // In the shared graph checkout the skill is committed, and the
        // mirrors synced, under the graph writers' lock: the CLI holds it
        // from before its first read; any other caller takes it here.
        let _writer = match repo.mode {
            None => mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
                .map_err(RunError::into_graph_error)?,
            Some(_) => None,
        };
        let what = (format!("skills add {slug}"), "skills");
        let (action, published, note) =
            record_graph_file(call, &inputs, &repo, &rel, &what, notices, |path| {
                // Read in the cache at the tip, under the lease.
                let have = current_skill(path, &rel)?;
                let action = add_action(have.as_deref(), text, req.replace, &rel)?;
                // The shipped bytes even when kept: in checkout mode a
                // copy left uncommitted by a stopped run still needs its
                // commit, which the helper judges against HEAD.
                Ok((Some(text.as_bytes().to_vec()), action))
            })?;
        // A copy already in place but committed only now was left by
        // a stopped run: it's this run's addition.
        let action = if action == "kept" && published.is_some() {
            "created"
        } else {
            action
        };
        let (commit, changesets) = published.unzip();
        // Checkout mode mirrors here; in ref mode install mirrors the
        // graph ref's skills.
        let mirrored = if ref_mode {
            Vec::new()
        } else {
            changed(
                sync_report(root, &inputs, false).map_err(|e| match &commit {
                    Some(c) => e.with_hint(format!(
                        "the skill is committed ({c}); fix the mirrors, then run `{BIN} skills sync`"
                    )),
                    None => e,
                })?,
            )
        };
        let mut report = Report::ok(SkillAddData {
            slug: slug.into(),
            path: rel,
            action: action.into(),
            mirrored,
            commit,
            changesets: changesets.unwrap_or_default(),
        });
        if ref_mode && action != "kept" && !config.skill_mirror_targets.is_empty() {
            report.diagnostics.push(Diagnostic::warning(
                Code::SkillMirrorDrift,
                format!("the skill is on the graph ref; run `{BIN} install` to mirror it"),
            ));
        }
        report.diagnostics.extend(note);
        return Ok(report);
    }
    let path = root.join(&rel);
    let action = add_action(
        current_skill(&path, &rel)?.as_deref(),
        text,
        req.replace,
        &rel,
    )?;
    if action == "replaced" {
        // Parent folders are checked, never followed; the file itself
        // is a regular file (`current_skill`), so the shipped copy
        // replaces it in one rename.
        crate::record::edits::refuse_linked_folders(root, &rel)?;
        crate::record::edits::atomic_write(&path, text.as_bytes()).map_err(|e| {
            GraphError::failure(Code::IoWriteFailed, format!("can't write {rel}: {e}"))
        })?;
    } else if action == "created" && !crate::init::publish_new(root, &rel, text)? {
        return Err(
            GraphError::conflict(Code::SkillExists, "the skill appeared while add ran")
                .at(rel, None),
        );
    }
    let synced = sync_report(root, &inputs, false)?;
    Ok(Report::ok(SkillAddData {
        slug: slug.into(),
        path: rel,
        action: action.into(),
        mirrored: changed(synced),
        commit: None,
        changesets: Vec::new(),
    }))
}

/// The files a sync changed.
fn changed(report: InstallReport) -> Vec<Change> {
    report
        .changes
        .into_iter()
        .filter(|c| c.action != Action::Unchanged)
        .collect()
}

/// What [`record_graph_file`] did: the caller's value, the published
/// commit and its changesets (`None` when nothing changed), and the
/// authority-hold release note.
type RecordedFile<T> = (T, Made, Option<Diagnostic>);

/// A recorded write's commit and changesets, `None` when nothing changed.
type Made = Option<(String, Vec<String>)>;

/// One graph file changed under an exact exclusive lease on it, as `config
/// set` changes the config: the lease is taken when the actor holds none
/// (and released again when nothing changed, or the write fails), and
/// `decide` reads the file and returns the bytes to write (`None`: leave
/// it) with its own value. In ref mode the file is read in the cache at
/// the tip under the exclusive graph lock and published on the graph ref;
/// in a checkout-mode git checkout it's written in place and committed on
/// the checkout's branch (a refresh inside `.worktrees/graph` lands on the
/// graph branch, never leaving it dirty), and put back if the commit fails
/// before it's made. `what` is the commit's message and the publish's
/// operation. Returns that value, the commit and its changesets (`None`
/// when nothing changed), and the authority-hold release note.
fn record_graph_file<T>(
    call: &Call,
    inputs: &Inputs,
    repo: &Repo,
    rel: &str,
    what: &(String, &str),
    notices: &mut Vec<Diagnostic>,
    decide: impl FnOnce(&Path) -> Result<(Option<Vec<u8>>, T), GraphError>,
) -> Result<RecordedFile<T>, GraphError> {
    use crate::leases::cap::claim_within_cap;
    use crate::leases::model::{covering_lease, refusal};
    use crate::leases::repo::{check_scope_text, require_writable};
    use crate::record::publish::{Effects, Publish, RequestIds, Wrote, prepare_record_publish};

    let (message, op) = (what.0.as_str(), what.1);
    let (clock, env) = (inputs.clock, &inputs.env);
    let now = clock.now_ms;
    require_writable(&repo.top, repo.mode.is_some())?;
    crate::record::edits::refuse_linked_folders(&repo.root, rel)?;
    let scope = repo.leaf(rel)?;
    check_scope_text(&scope)?;
    let actor = repo.actor(inputs.actor.clone());
    crate::mail::check_actor_mailbox(&actor, true)?;
    let held = crate::leases::holds::require_authority_hold(
        repo, &actor, &scope, None, clock, env, notices,
    )?;
    let mut store = opened_store(call, repo, notices)?;
    repo.observe(&mut store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    // The actor's lease covering the file, reused and then committed: refused
    // when another session than the call's holds it, before anything is
    // written.
    let existing = covering_lease(&state, &actor, &scope);
    if let Some(l) = existing {
        crate::leases::engine::check_session(l, env.session.as_deref())?;
    }
    let taken = existing.is_none();
    let lease = if let Some(lease) = existing {
        if lease.scope != scope || lease.mode != Mode::Exclusive {
            return Err(GraphError::conflict(
                Code::CoordLeaseHeld,
                format!("changing {rel} needs an exclusive lease on that file"),
            )
            .with_hint("release the covering or shared lease, then retry"));
        }
        lease.id.clone()
    } else {
        let claim = Command::Claim {
            owner: actor.clone(),
            scope: scope.clone(),
            mode: Mode::Exclusive,
            now,
            request: None,
            node: None,
            branch: None,
        };
        match claim_within_cap(repo, &mut store, claim)? {
            Outcome::Lease { lease } => lease,
            Outcome::Refused { error } => return Err(refusal(&error)),
            _ => {
                return Err(GraphError::failure(
                    Code::IoWriteFailed,
                    format!("the lease on {rel} wasn't granted"),
                ));
            }
        }
    };
    let release = |store: &mut Store| -> Result<(), GraphError> {
        let outcome = store
            .execute(&Command::Release {
                owner: actor.clone(),
                lease: lease.clone(),
                now,
            })
            .map_err(store_error)?;
        if let Outcome::Refused { error } = outcome {
            return Err(refusal(&error));
        }
        Ok(())
    };
    let released = |made: &Made| {
        // As `config set`: the authority's lease is released only when the
        // change was committed; a no-op leaves the actor holding it.
        made.as_ref().and_then(|_| {
            crate::record::done::release_at_authority(repo, &actor, &scope, held.as_ref(), env)
        })
    };
    let Some(mode) = repo.mode.clone() else {
        let out = record_checkout_file(
            call, repo, &mut store, &actor, rel, &scope, &lease, message, now, decide,
        );
        let out = match out {
            Ok((value, None)) => {
                if taken {
                    release(&mut store)?;
                }
                (value, None)
            }
            Ok((value, Some(made))) => (value, Some(made)),
            // A made commit keeps the lease (its error says so).
            Err((e, true)) => return Err(e),
            Err((e, false)) => {
                if taken {
                    let _ = release(&mut store);
                }
                return Err(e);
            }
        };
        let note = released(&out.1);
        return Ok((out.0, out.1, note));
    };
    let graph = mode.graph.name.clone();
    let mut changesets = Vec::new();
    let fault = |step: &str| call.fault(step);
    let clock_now = || now;
    let mut fx = Effects {
        fault: &fault,
        notices: Vec::new(),
        lease_ttl_ms: clock.lease_ttl_ms,
        requests: RequestIds::default(),
        clock: &clock_now,
        session: env.session.clone(),
    };
    let request = fx.requests.next_id();
    let wrote = prepare_record_publish(
        &mode,
        &mut store,
        (&request, op, &actor),
        |w, _| {
            // The cache is at the tip, under the exclusive lock; nothing is
            // written there but through `w`.
            let (bytes, value) = decide(&repo.root.join(rel))?;
            if let Some(bytes) = &bytes {
                w.write(scope.as_str(), bytes)?;
            }
            Ok((
                Publish {
                    message: message.to_owned(),
                    leases: vec![lease.to_string()],
                    allowed: vec![scope.clone()],
                    trailers: Vec::new(),
                },
                value,
            ))
        },
        |store, prepared| {
            let source = Source {
                commit: prepared.commit.clone(),
                branch: graph.clone(),
            };
            changesets = crate::record::edits::record_changesets(
                repo,
                store,
                &actor,
                &[(lease.to_string(), scope.clone())],
                &[],
                &source,
                now,
                None,
                None,
            )?;
            Ok(())
        },
        &mut fx,
    );
    notices.append(&mut fx.notices);
    let out = match wrote {
        Ok(Wrote::Done(value, Some(written))) => {
            (value, Some((written.receipt.commit, changesets)))
        }
        Ok(Wrote::Done(value, None)) => {
            // Nothing changed: no changeset holds the lease, and only one
            // this call took is released.
            if taken {
                release(&mut store)?;
            }
            (value, None)
        }
        // Request ids are minted per call, so a replay of this one can't
        // be found here.
        Ok(Wrote::Already(_)) => {
            if taken {
                let _ = release(&mut store);
            }
            return Err(GraphError::failure(
                Code::IoWriteFailed,
                "this change's request was already published",
            ));
        }
        Err(e) => {
            if taken {
                let _ = release(&mut store);
            }
            return Err(e);
        }
    };
    let note = released(&out.1);
    Ok((out.0, out.1, note))
}

/// The coordinator store, opened under the call's switches, with its
/// upgrade notices.
fn opened_store(
    call: &Call,
    repo: &Repo,
    notices: &mut Vec<Diagnostic>,
) -> Result<Store, GraphError> {
    let store = call.graph()?.open_store()?.ok_or_else(|| {
        crate::kernel::store_error(mdkg_coord_sqlite::StoreError::WritesForbidden, &repo.root)
    })?;
    notices.extend(crate::store::upgrade_notices(&store));
    Ok(repo.configure_store(store))
}

/// [`record_graph_file`] in checkout mode: `rel` written in place under the
/// lease, then committed and recorded; the earlier bytes are put back when
/// the commit fails before it's made (a made commit is never undone). Whether
/// to commit is judged against `HEAD`'s copy, not the working copy, so a
/// retry after a stop between the write and the commit still commits. A
/// staged change of the path is refused, never replaced. On `Err`, the flag
/// says a commit was made (the caller then keeps the lease, and the error
/// names the commit).
#[allow(clippy::too_many_arguments)]
fn record_checkout_file<T>(
    call: &Call,
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    rel: &str,
    scope: &Scope,
    lease: &mdkg_coord::LeaseId,
    message: &str,
    now: u64,
    decide: impl FnOnce(&Path) -> Result<(Option<Vec<u8>>, T), GraphError>,
) -> Result<(T, Made), (GraphError, bool)> {
    let before_commit = |e: GraphError| (e, false);
    let path = repo.root.join(rel);
    let failed = |e: std::io::Error| {
        GraphError::failure(Code::IoWriteFailed, format!("can't write {rel}: {e}"))
    };
    // Read only under the lease, never through a link.
    let before = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => Some(
            std::fs::read(&path)
                .map_err(failed)
                .map_err(before_commit)?,
        ),
        Ok(_) => {
            return Err(before_commit(GraphError::usage(
                Code::IoWriteFailed,
                format!("{rel} isn't a regular file"),
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(before_commit(failed(e))),
    };
    let git = |args: &[&str]| {
        raw::command(&repo.top)
            .args(["--literal-pathspecs"])
            .args(args)
            .run(None)
            .map_err(|e| graph_error("graph.io", e.to_string()))
    };
    // A staged version of its own would be replaced by the commit's
    // `git add`: refused, so it's never lost.
    let staged = git(&["diff", "--cached", "--quiet", "HEAD", "--", scope.as_str()])
        .map_err(before_commit)?;
    if staged.status.code() != Some(0) {
        return Err(before_commit(
            GraphError::conflict(
                Code::IoWriteFailed,
                format!("{rel} has staged changes, which this commit would replace"),
            )
            .with_hint(format!(
                "commit them, or unstage them (`git restore --staged -- {rel}`), then run it again"
            )),
        ));
    }
    let head = git(&["show", &format!("HEAD:{}", scope.as_str())]).map_err(before_commit)?;
    let head = head.status.success().then_some(head.stdout);
    let (bytes, value) = decide(&path).map_err(before_commit)?;
    let Some(bytes) = bytes else {
        return Ok((value, None));
    };
    // In the shared graph checkout, a crash from the write to the commit
    // would leave the file changed and freeze every graph writer: the
    // journal lets the next one put it back. It goes when this returns.
    let _journal = mdkg_session::install::worktree::journal_graph_write(
        &repo.top,
        &[mdkg_session::install::worktree::JournalChange {
            path: &path,
            old: before.as_deref(),
            new: Some(bytes.as_slice()),
        }],
    )
    .map_err(RunError::into_graph_error)
    .map_err(before_commit)?;
    if before.as_deref() != Some(bytes.as_slice()) {
        staged_write(&path, &bytes)
            .map_err(failed)
            .map_err(before_commit)?;
    }
    // History already holds these bytes: nothing to commit, and no old
    // commit is reported as this one's.
    if head.as_deref() == Some(bytes.as_slice()) {
        return Ok((value, None));
    }
    let recorded = call
        .fault(FILE_WRITTEN)
        .map_err(|e| (e, false))
        .and_then(|()| {
            crate::record::edits::commit_and_record(
                repo,
                store,
                actor,
                &[(lease.to_string(), scope.clone())],
                &[],
                message,
                now,
                None,
                None,
            )
        });
    match recorded {
        Ok(r) => Ok((value, Some((r.commit, r.changesets)))),
        Err((error, true)) => {
            let commit = raw::head(&repo.top).map(|h| h.commit).unwrap_or_default();
            Err((
                error.with_hint(format!(
                    "{rel} was committed ({commit}) but the coordinator didn't record it; \
                     your lease on it is kept so the commit stays protected: release it once \
                     the branch lands (`{BIN} release {rel}`)"
                )),
                true,
            ))
        }
        Err((error, false)) => {
            let restored = match &before {
                Some(old) => staged_write(&path, old),
                None => std::fs::remove_file(&path),
            };
            if let Err(restore) = restored {
                return Err(before_commit(GraphError::failure(
                    Code::IoWriteFailed,
                    format!(
                        "{}; putting {rel} back failed: {restore}",
                        error.diagnostic.message
                    ),
                )));
            }
            Err(before_commit(error))
        }
    }
}

/// The fault step ([`Call::fault`]) between a checkout-mode graph file's
/// write and its commit, so a test stops there as a crash would.
const FILE_WRITTEN: &str = "file_written";

/// Writes `bytes` to `path` through a temporary file staged a folder up
/// (beside the file's own folder), so a stop never leaves a stray file in
/// that folder, where a skill's mirror would copy it.
fn staged_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent folder"))?;
    std::fs::create_dir_all(parent)?;
    let stage = parent.parent().unwrap_or(parent);
    let name = format!(
        ".{}.{}.mdkg-tmp",
        parent.file_name().unwrap_or_default().to_string_lossy(),
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    let tmp = stage.join(name);
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        mdkg_format::fs::sync_dir(parent)
    })();
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::{CallInputs, Caller, Kernel, OpenOptions, Options, Request};

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A checkout-mode graph holding one skill, in a git repository with
    /// no commit yet (`init`'s state) unless `commit`; removed when dropped.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str, commit: bool) -> Self {
            let dir = std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("mdkg-skills-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
            std::fs::create_dir_all(dir.join(".mdkg/skills/demo")).unwrap();
            let config = serde_json::json!({
                "schema_version": 3, "format_version": "0.7",
                "graph_id": "01920000-0000-7000-8000-0000000000ac",
                "work": {"location": "git"}
            });
            std::fs::write(dir.join(".mdkg/config.json"), config.to_string()).unwrap();
            std::fs::write(
                dir.join(".mdkg/skills/demo/SKILL.md"),
                "---\nname: demo\ndescription: A demo skill.\n---\n\nBody.\n",
            )
            .unwrap();
            std::fs::write(dir.join(".gitignore"), ".mdkg/index/\n").unwrap();
            crate::test_git::init(&dir, "main");
            git(&dir, &["config", "user.name", "Test"]);
            git(&dir, &["config", "user.email", "test@example.invalid"]);
            if commit {
                git(&dir, &["add", "-A"]);
                git(&dir, &["commit", "-q", "-m", "seed"]);
            }
            Self(dir)
        }

        /// A call on `op`, opened as every interface opens one for it.
        fn call(&self, op: &str, read_only: bool) -> Call {
            let op = crate::registry::find(op).unwrap();
            let kernel = Kernel::new(Options::default());
            let options = OpenOptions::default().read_only(read_only);
            let graph = kernel
                .open_for(&self.0, options, op, &CallInputs::default())
                .unwrap();
            graph
                .call(Caller {
                    actor: Some("lane-a".into()),
                    ..Caller::this_process()
                })
                .unwrap()
        }

        /// `op` run on `body` through the handler the registry gives it,
        /// as every interface runs it.
        fn run(&self, op: &str, body: serde_json::Value, read_only: bool) -> Report {
            let call = self.call(op, read_only);
            let spec = crate::registry::find(op).unwrap();
            call.run(
                spec.name,
                &Request {
                    op: spec.name,
                    body,
                },
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A read-only call writes nothing: `skills sync` touches no mirror (a
    /// dry run still answers), and `skills add` on a checkout with no commit
    /// yet, which writes in place, writes no skill. The same calls opened for
    /// writes do write, so the refusal is the guard.
    #[test]
    fn a_read_only_call_writes_no_mirror_and_no_skill() {
        let f = Fixture::new("read-only", false);
        let mirror = f.0.join(".agents/skills/demo/SKILL.md");
        let shipped = f.0.join(".mdkg/skills/mdkg-workflow/SKILL.md");
        for (op, body) in [
            ("skills.sync", serde_json::json!({})),
            ("skills.add", serde_json::json!({"slug": "mdkg-workflow"})),
        ] {
            let report = f.run(op, body, true);
            assert_eq!(report.failure, Some(mdkg_graph::ErrorKind::Usage), "{op}");
            assert_eq!(report.diagnostics[0].code, Code::StoreReadOnly, "{op}");
        }
        assert!(!mirror.exists() && !shipped.exists(), "nothing was written");
        let dry = f.run("skills.sync", serde_json::json!({"dry_run": true}), true);
        assert_eq!(dry.failure, None, "{:?}", dry.diagnostics);
        assert!(!mirror.exists(), "a dry run writes nothing");
        let wrote = f.run("skills.sync", serde_json::json!({}), false);
        assert_eq!(wrote.failure, None, "{:?}", wrote.diagnostics);
        assert!(mirror.is_file(), "a writable call syncs");
        let added = f.run(
            "skills.add",
            serde_json::json!({"slug": "mdkg-workflow"}),
            false,
        );
        assert_eq!(added.failure, None, "{:?}", added.diagnostics);
        assert!(shipped.is_file(), "a writable call adds in place");
    }

    /// The reads need no actor: a graph outside git has no default one, and
    /// list, show and validate use none, as before the move. Nor do they open
    /// the coordinator store: none is made.
    #[test]
    fn the_reads_run_for_a_call_naming_no_actor() {
        let f = Fixture::new("no-actor", true);
        let kernel = Kernel::new(Options::default());
        for (op, body) in [
            ("skills.list", serde_json::json!({})),
            ("skills.show", serde_json::json!({"slug": "demo"})),
            ("skills.validate", serde_json::json!({})),
        ] {
            let spec = crate::registry::find(op).unwrap();
            let graph = kernel
                .open_for(&f.0, OpenOptions::default(), spec, &CallInputs::default())
                .unwrap();
            let call = graph
                .call(Caller {
                    actor: None,
                    ..Caller::this_process()
                })
                .unwrap();
            let report = call.run(
                spec.name,
                &Request {
                    op: spec.name,
                    body,
                },
            );
            assert_eq!(report.failure, None, "{op}: {:?}", report.diagnostics);
        }
        assert!(!f.0.join(".git/mdkg/coord.sqlite").exists(), "no store");
    }

    /// The JSON every interface gets from a skills handler decodes as the
    /// data the CLI's text printer takes (V1 F1: the CLI runs the handler
    /// and prints from its JSON).
    #[test]
    fn each_handler_s_json_decodes_for_the_cli_printer() {
        let f = Fixture::new("decode", true);
        fn decoded<T: serde::de::DeserializeOwned>(r: Report) -> T {
            assert_eq!(r.failure, None, "{:?}", r.diagnostics);
            serde_json::from_value(r.data.expect("data")).expect("decodes")
        }
        let list: super::super::SkillsListData =
            decoded(f.run("skills.list", serde_json::json!({}), false));
        assert_eq!(list.skills[0].slug, "demo");
        let show: super::super::SkillShowData =
            decoded(f.run("skills.show", serde_json::json!({"slug": "demo"}), false));
        assert_eq!(show.source.kind, "worktree");
        let sync: InstallReport = decoded(f.run("skills.sync", serde_json::json!({}), false));
        assert!(sync.changes.iter().any(|c| c.action == Action::Created));
        let checked = f.run("skills.validate", serde_json::json!({}), false);
        let checked: super::super::validate::SkillsValidateData =
            serde_json::from_value(checked.data.expect("data")).expect("decodes");
        assert_eq!(checked.checked, 1);
        let added: SkillAddData = decoded(f.run(
            "skills.add",
            serde_json::json!({"slug": "mdkg-workflow"}),
            false,
        ));
        assert_eq!(added.action, "created");
        assert!(added.commit.is_some());
    }
}
