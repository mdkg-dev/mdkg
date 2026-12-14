//! The node recording engine: edits written under their leases, one
//! commit of the leased scopes, and a changeset per lease recorded with
//! the commit that holds them. A graph-ref graph records through
//! [`crate::record::publish`].

use std::collections::BTreeMap;
use std::path::Path;

use mdkg_coord::{Changes, Command, Outcome, Scope};
use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::fence::{FenceRecovery, FenceScanner};
use mdkg_format::frontmatter::{self, Value as FmValue};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Digest};
use mdkg_graph::{Config, GraphError, IndexNode, config};

pub use crate::entries::settling::SettleCheck;
use crate::leases::cap::claim_within_cap;
use crate::leases::graph::git;
use crate::leases::model::*;
use crate::leases::repo::{Repo, check_scope_text};
use crate::place::is_store_scope;
use crate::record::publish::Effects;
use crate::store::{git_error, store_error};
use crate::view::is_role_or_turn;

/// `updated` never before `created` or the last `updated` (format 0.7,
/// section 3.4): a new node's `created` is its UUID's time, which may run a
/// little ahead of the clock, and the clock may step back.
pub fn not_before(stamp: &str, floors: &[&str]) -> String {
    use mdkg_format::node::{is_date, is_timestamp};
    if !is_timestamp(stamp) {
        return stamp.to_string();
    }
    // A date reads as its first millisecond, UTC.
    floors
        .iter()
        .filter_map(|f| {
            if is_timestamp(f) {
                Some((*f).to_string())
            } else if is_date(f) {
                Some(format!("{f}T00:00:00.000Z"))
            } else {
                None
            }
        })
        .fold(stamp.to_string(), |a, b| if b > a { b } else { a })
}

/// How a graph's node files are trimmed: format 0.7's ASCII rule, or
/// 0.6.0's (format 0.7, section 3.3).
pub fn lexical(config: &Config) -> frontmatter::Lexical {
    if config.format == mdkg_format::node::FormatVersion::V07 {
        frontmatter::Lexical::Ascii
    } else {
        frontmatter::Lexical::Js
    }
}

/// Refuses a link, or anything but a folder, on the way to `rel` under
/// `root`: a cloned repository can ship `.mdkg/work` or
/// `.mdkg/anchors` as a link out of itself, and nothing mdkg writes goes
/// through one. A folder that isn't there yet is fine: it's made as a real
/// one. A path outside the root (profile C's store folder, in the git
/// folder) isn't checked: no repository ships it.
pub fn refuse_linked_folders(root: &Path, rel: &str) -> Result<(), GraphError> {
    if Path::new(rel).is_absolute() {
        return Ok(());
    }
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    let mut at = root.to_path_buf();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                let shown = mdkg_graph::index::relative_path(root, &at);
                return Err(GraphError::failure(
                    Code::IoWriteFailed,
                    format!("{shown} is a link or a file, so nothing is written through it"),
                )
                .at(shown, None)
                .with_hint("make it a folder in the repository"));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(GraphError::failure(
                    Code::IoWriteFailed,
                    format!("can't check {}: {e}", at.display()),
                ));
            }
        }
    }
    Ok(())
}

/// One node to edit: its leaf and the frontmatter fields to set, or (for
/// `retype`) its whole new content, then the `changes` to its text.
#[derive(Debug)]
pub struct Edit {
    pub node: IndexNode,
    pub fields: Vec<(&'static str, FmValue)>,
    pub content: Option<String>,
    /// Applied in order after `fields`, to the node's text as it is under
    /// the lease (or in the write session), never to an earlier read.
    pub changes: Vec<Change>,
    /// The digest of the node's bytes as the caller read them before the
    /// lease, when `content` was computed from that read (`done`'s ledger
    /// section): a compare-and-swap on the node's blob. The edit is refused
    /// (`graph.write_stale`, a conflict, nothing written) when the file under
    /// the lease, or in the write session at the graph tip, holds anything
    /// else, so a change made since the read is never overwritten.
    pub expect: Option<Digest>,
}

/// A change to a node's text: a frontmatter field set, a list field's
/// values added or removed, or a body edit. [`apply_changes`] is the one
/// writer of these.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// Sets a frontmatter field, in place, as `fields` does.
    Set(String, FmValue),
    /// Adds each value missing from a list field, in order; a missing
    /// field becomes the list.
    Add(String, Vec<String>),
    /// Removes values from a list field.
    Remove(String, Vec<String>),
    /// Replaces the body's level-1 section `# <heading>`, up to the next
    /// level-1 heading, keeping its heading line; `None` removes the
    /// section, heading and all.
    Section(String, Option<String>),
    /// Replaces each occurrence of exact text in the body; refused when
    /// the body has none.
    Replace(String, String),
    /// Adds a paragraph at the end of the body.
    Append(String),
}

/// `content` with `changes` applied in order: frontmatter changes edit
/// their line in place, as [`frontmatter::set_field_with`] does, so the
/// rest of the file stays as it was; body changes edit the text after the
/// frontmatter.
pub fn apply_changes(
    content: &str,
    path: &str,
    changes: &[Change],
    lex: frontmatter::Lexical,
) -> Result<String, GraphError> {
    let format = |e: mdkg_format::FormatError| GraphError::from_format(&e, Path::new(""));
    let refused =
        |message: String| GraphError::usage(Code::UsageInvalidArguments, message).at(path, None);
    let mut content = content.to_owned();
    for change in changes {
        match change {
            Change::Set(key, value) => {
                content =
                    frontmatter::set_field_with(&content, path, key, value, lex).map_err(format)?;
            }
            Change::Add(key, values) | Change::Remove(key, values) => {
                let parsed = frontmatter::parse_with(&content, path, lex).map_err(format)?;
                let mut list: Vec<String> = match parsed.frontmatter.get(key) {
                    None => Vec::new(),
                    Some(v) => match v.as_list() {
                        Some(items) => items.to_vec(),
                        None => return Err(refused(format!("`{key}` isn't a list"))),
                    },
                };
                if matches!(change, Change::Add(..)) {
                    for v in values {
                        if !list.contains(v) {
                            list.push(v.clone());
                        }
                    }
                } else {
                    list.retain(|v| !values.contains(v));
                }
                content =
                    frontmatter::set_field_with(&content, path, key, &FmValue::List(list), lex)
                        .map_err(format)?;
            }
            Change::Section(..) | Change::Replace(..) | Change::Append(_) => {
                let bounds = frontmatter::source_bounds(&content, path).map_err(format)?;
                let (head, body) = content.split_at(bounds.body_start);
                let body = edited_body(body, change).map_err(refused)?;
                content = format!("{head}{body}");
            }
        }
    }
    Ok(content)
}

/// A body with one body change applied; the error names what's missing.
fn edited_body(body: &str, change: &Change) -> Result<String, String> {
    let ends = |text: &str| format!("{}\n", text.trim_end());
    match change {
        Change::Append(text) => Ok(format!("{}\n\n{}", body.trim_end(), ends(text.trim()))),
        Change::Replace(old, new) => {
            if old.is_empty() || !body.contains(old.as_str()) {
                return Err("the body doesn't hold the text to replace".to_owned());
            }
            Ok(ends(&body.replace(old.as_str(), new)))
        }
        Change::Section(heading, text) => {
            // The level-1 headings, by the format's one fenced-code-aware
            // scanner, and where each line starts.
            let starts: Vec<(usize, String)> = mdkg_format::source_anchor::heading_spans(body)
                .into_iter()
                .filter(|h| h.level == 1)
                .map(|h| (h.span.start, h.text))
                .collect();
            let Some(i) = starts.iter().position(|(_, h)| h == heading.trim()) else {
                return Err(format!("the body has no section `# {}`", heading.trim()));
            };
            // New text that leaves a fence open would make the sections
            // after it code.
            if let Some(replacement) = text {
                let reason = match FenceScanner::scan(replacement.trim()).recovery() {
                    FenceRecovery::Closed => None,
                    FenceRecovery::Unclosed(_) => Some("leaves a fenced code block open"),
                    FenceRecovery::DepthLimitExceeded => Some("exceeds the nesting limit"),
                };
                if let Some(reason) = reason {
                    let name = heading.trim();
                    return Err(format!("the new text of `# {name}` {reason}"));
                }
            }
            let start = starts[i].0;
            let end = starts.get(i + 1).map_or(body.len(), |(s, _)| *s);
            let section = match text {
                None => String::new(),
                Some(t) => format!("# {}\n\n{}\n", heading.trim(), t.trim()),
            };
            let (before, after) = (&body[..start], &body[end..]);
            let joined = match (section.is_empty(), after.is_empty()) {
                (true, _) => format!("{before}{after}"),
                (false, true) => format!("{before}{section}"),
                (false, false) => format!("{before}{section}\n{after}"),
            };
            Ok(ends(&joined))
        }
        _ => Ok(body.to_owned()),
    }
}

/// The outcome of edits recorded under leases.
#[derive(Debug)]
pub struct Recorded {
    pub commit: String,
    pub changesets: Vec<String>,
    /// Profile C: the `node:` leases the edits were written under, still
    /// held, so the caller records what it must (a `done` mark) before
    /// [`Recorded::release_store_leases`] ends them.
    pub store_leases: Vec<String>,
    /// The leases this call took itself, not ones the actor already held
    /// (`format` gives back only those it took).
    pub taken: Vec<String>,
}

impl Recorded {
    /// Ends the `work:` leases, once the caller has recorded everything.
    /// A failure leaves the edit and its records in place and the lease
    /// with its holder, who can release it or let it lapse.
    pub fn release_store_leases(
        &self,
        store: &mut Store,
        actor: &str,
        now: u64,
    ) -> Result<(), GraphError> {
        for lease in &self.store_leases {
            store
                .execute(&Command::Release {
                    owner: actor.to_string(),
                    lease: mdkg_coord::LeaseId(lease.clone()),
                    now,
                })
                .map_err(|e| {
                    store_error(e).with_hint(format!(
                        "the edit is written and recorded; your lease {lease} stays held: \
                         `{BIN} release {lease}`, or let it lapse"
                    ))
                })?;
        }
        Ok(())
    }
}

/// A node file to create with a set of edits, rendered and checked
/// already: [`record_with_new`] names and writes it.
#[derive(Debug, Clone)]
pub struct NewFile {
    /// The node's id, minted for it.
    pub id: String,
    /// Its folder under `.mdkg/`.
    pub folder: &'static str,
    /// Its file name without `.md`; `-2`, `-3`… are added on a clash.
    pub stem: String,
    pub content: String,
}

/// New node files and edits recorded as one commit: in checkout mode the
/// files are placed and committed with the edits (and removed again if
/// the recording fails before its commit); in ref mode they are written in
/// the edits' write session and published with them. Returns the record
/// and each new file's graph-relative path, in `new`'s order. Local work
/// (profile C) isn't created this way.
#[allow(clippy::too_many_arguments)]
pub fn record_with_new(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    new: &[NewFile],
    edits: &[Edit],
    message: &str,
    now: u64,
    fx: &mut Effects<'_>,
) -> Result<(Recorded, Vec<String>), GraphError> {
    record_edits_checked_with(
        repo,
        store,
        actor,
        new,
        edits,
        &[],
        message,
        now,
        &|_| Ok(()),
        None,
        None,
        fx,
    )
}

/// Takes (or reuses) a lease for each edited node, writes the fields, makes
/// one git commit of the leased scopes plus `created`, and records a
/// changeset per lease. Leases this call took are released if any is held
/// by someone else.
#[allow(clippy::too_many_arguments)]
pub fn record_edits(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    edits: &[Edit],
    created: &[String],
    message: &str,
    now: u64,
    fx: &mut Effects<'_>,
) -> Result<Recorded, GraphError> {
    record_edits_checked(
        repo,
        store,
        actor,
        edits,
        created,
        message,
        now,
        &|_| Ok(()),
        None,
        None,
        fx,
    )
}

pub type SettleHook<'h> = &'h mut dyn SettleCheck;

/// [`record_edits`] for one edit whose changeset `mark` records something
/// about (`done`'s done mark): the mark goes in the same coordinator
/// transaction as the changeset, so nothing can land between them, and a
/// refused mark leaves neither recorded. `new` files (`done`'s checkpoint
/// in ref mode) are written with the edit, as [`record_with_new`] writes
/// them, so a refused edit publishes none; their paths are returned.
#[allow(clippy::too_many_arguments)]
pub fn record_edits_marked(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    new: &[NewFile],
    edit: Edit,
    created: &[String],
    message: &str,
    now: u64,
    mark: &dyn Fn(mdkg_coord::ChangesetId) -> Command,
    settle: Option<SettleHook<'_>>,
    fx: &mut Effects<'_>,
) -> Result<(Recorded, Vec<String>), GraphError> {
    record_edits_checked_with(
        repo,
        store,
        actor,
        new,
        &[edit],
        created,
        message,
        now,
        &|_| Ok(()),
        Some(mark),
        settle,
        fx,
    )
}

/// [`record_edits`], running `check` once the leases are held and before
/// anything is written (`retype` checks there that nothing it read has
/// moved on).
#[allow(clippy::too_many_arguments)]
pub fn record_edits_checked(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    edits: &[Edit],
    created: &[String],
    message: &str,
    now: u64,
    check: &dyn Fn(&mut Store) -> Result<(), GraphError>,
    mark: Option<&dyn Fn(mdkg_coord::ChangesetId) -> Command>,
    settle: Option<SettleHook<'_>>,
    fx: &mut Effects<'_>,
) -> Result<Recorded, GraphError> {
    record_edits_checked_with(
        repo,
        store,
        actor,
        &[],
        edits,
        created,
        message,
        now,
        check,
        mark,
        settle,
        fx,
    )
    .map(|(recorded, _)| recorded)
}

/// [`record_edits_checked`] that also creates `new` files in the same
/// commit, returning their graph-relative paths in order. In checkout
/// mode their names are chosen under the leases and journaled as created
/// before any is placed, so a crash or a failure after a file is linked
/// always takes it back.
#[allow(clippy::too_many_arguments)]
fn record_edits_checked_with(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    new: &[NewFile],
    edits: &[Edit],
    created: &[String],
    message: &str,
    now: u64,
    check: &dyn Fn(&mut Store) -> Result<(), GraphError>,
    mark: Option<&dyn Fn(mdkg_coord::ChangesetId) -> Command>,
    settle: Option<SettleHook<'_>>,
    fx: &mut Effects<'_>,
) -> Result<(Recorded, Vec<String>), GraphError> {
    let fault = fx.fault;
    // Ref mode: the graph is the graph ref; its files change only inside a
    // write session, and reach it by prepare, record, publish.
    if let Some(mode) = repo.mode.clone() {
        return record_edits_ref_with(
            repo, &mode, store, actor, new, edits, created, message, now, check, mark, settle, fx,
        );
    }
    // The checkout's freeze gate; ref mode returned above.
    crate::leases::repo::require_writable(&repo.top, false)?;
    let mut taken: Vec<String> = Vec::new();
    // What this call has created: `created`, and each new file once it is
    // linked (never a file that was there before).
    let mut all_created: Vec<String> = created.to_vec();
    // A failure before the git commit puts the edited files back (from
    // snapshots taken once the leases are held, so nobody else's edit to a
    // shared file is overwritten), removes created ones, and only then
    // releases the leases this call took; after the commit, the work is in
    // git and stays.
    let undo = |store: &mut Store,
                taken: &[String],
                snapshots: &[(std::path::PathBuf, Option<Vec<u8>>)],
                created: &[String],
                remove_created: bool| {
        for (path, bytes) in snapshots {
            match bytes {
                Some(b) => {
                    atomic_write(path, b).ok();
                }
                None => {
                    std::fs::remove_file(path).ok();
                }
            }
        }
        if remove_created {
            // Never a published profile C node (a checkpoint `done` made):
            // another worktree may already depend on it, so it stays.
            for rel in created.iter().filter(|r| repo.store_scope(r).is_none()) {
                std::fs::remove_file(repo.root.join(rel)).ok();
            }
        }
        for id in taken {
            store
                .execute(&Command::Release {
                    owner: actor.to_string(),
                    lease: mdkg_coord::LeaseId(id.clone()),
                    now,
                })
                .ok();
        }
    };
    // Nothing is leased, written or put back through a linked folder out
    // of the repository; a file created for this edit (a
    // checkpoint) goes too.
    for e in edits {
        if let Err(err) = refuse_linked_folders(&repo.root, &e.node.path) {
            undo(store, &taken, &[], &all_created, true);
            return Err(err);
        }
    }
    let leases = match take_leases(
        repo,
        store,
        actor,
        fx.session.as_deref(),
        edits,
        now,
        &mut taken,
    ) {
        Ok(l) => l,
        Err(e) => {
            // Nothing was written yet, so only the created files go.
            undo(store, &taken, &[], &all_created, true);
            return Err(e);
        }
    };
    if let Err(e) = check(store).and_then(|()| fault("leased")) {
        undo(store, &taken, &[], &all_created, true);
        return Err(e);
    }
    // Before any snapshot: a refusal puts nothing back, so the node is
    // left exactly as it is.
    if let Err(e) = edits.iter().try_for_each(|e| require_unchanged(repo, e)) {
        undo(store, &taken, &[], &all_created, true);
        return Err(e);
    }
    // Each edited file as it is now, under the leases: a failure before
    // the git commit puts back exactly this, uncommitted edits included.
    let snapshots: Vec<(std::path::PathBuf, Option<Vec<u8>>)> = edits
        .iter()
        .map(|e| {
            let path = repo.root.join(&e.node.path);
            let bytes = std::fs::read(&path).ok();
            (path, bytes)
        })
        .collect();
    let contents = match edited_contents(repo, edits) {
        Ok(c) => c,
        Err(e) => {
            undo(store, &taken, &snapshots, &all_created, true);
            return Err(e);
        }
    };
    // In the shared graph checkout, a crash from here to the commit would
    // leave its files changed and freeze every graph writer: the journal
    // lets the next one put them back. It goes when this call returns.
    // The new files' names, free now and outside any other lease, all
    // journaled as created before the first is linked.
    let mut names: Vec<String> = Vec::with_capacity(new.len());
    for file in new {
        let named = crate::record::create::free_name(file.folder, &file.stem, |c| {
            repo.root.join(c).exists() || names.iter().any(|n| n.eq_ignore_ascii_case(c))
        })
        .and_then(|rel| {
            refuse_linked_folders(&repo.root, &rel)?;
            crate::record::create::check_new_file_lease(repo, store, actor, &rel, fx.clock)?;
            Ok(rel)
        });
        match named {
            Ok(rel) => names.push(rel),
            Err(e) => {
                undo(store, &taken, &[], &all_created, true);
                return Err(e);
            }
        }
    }
    // Each new file journaled with the bytes it will hold: it isn't there
    // yet, so recovery must know them to recognize it, linked or staged.
    let to_link: Vec<(String, &[u8])> = names
        .iter()
        .zip(new)
        .map(|(rel, file)| (rel.clone(), file.content.as_bytes()))
        .collect();
    let _journal = match journal_edits(repo, &snapshots, &contents, created, &to_link) {
        Ok(j) => j,
        Err(e) => {
            undo(store, &taken, &snapshots, &all_created, true);
            return Err(e);
        }
    };
    for (file, rel) in new.iter().zip(&names) {
        let placed = crate::record::create::place_at(repo, file, rel);
        if let Err((e, linked)) = placed {
            if linked {
                all_created.push(rel.clone());
            }
            undo(store, &taken, &snapshots, &all_created, true);
            return Err(e);
        }
        all_created.push(rel.clone());
        if let Err(e) = fault("placed") {
            undo(store, &taken, &snapshots, &all_created, true);
            return Err(e);
        }
    }
    if let Err(e) = write_contents(repo, &contents).and_then(|()| fault("written")) {
        undo(store, &taken, &snapshots, &all_created, true);
        return Err(e);
    }
    // Profile C: a node in the store's work folder is written in
    // place under its `work:` lease and never committed; its lease ends
    // here, as a commit ends a git one. Only the rest reaches git.
    let is_store = is_store_scope;
    let (store_leases, git_leases): (Vec<_>, Vec<_>) =
        leases.into_iter().partition(|(_, s)| is_store(s));
    let git_created: Vec<String> = all_created
        .iter()
        .filter(|p| repo.store_scope(p).is_none())
        .cloned()
        .collect();
    let mut recorded = if git_leases.is_empty() && git_created.is_empty() {
        Recorded {
            commit: String::new(),
            changesets: Vec::new(),
            store_leases: Vec::new(),
            taken: Vec::new(),
        }
    } else {
        match commit_and_record(
            repo,
            store,
            actor,
            &git_leases,
            &git_created,
            message,
            now,
            mark,
            settle,
        ) {
            Ok(r) => r,
            Err((e, committed)) => {
                if committed {
                    undo(store, &taken, &[], &all_created, false);
                } else {
                    undo(store, &taken, &snapshots, &all_created, true);
                }
                return Err(e);
            }
        }
    };
    recorded.store_leases = store_leases.into_iter().map(|(id, _)| id).collect();
    recorded.taken = taken;
    Ok((recorded, names))
}

/// [`record_edits_checked`] in ref mode: the leases and `check` as in
/// checkout mode; then one write session in which the edits are written to
/// the cache; the commit prepared on the graph tip; every changeset of the
/// request recorded with source `{commit: P, branch: graph.ref}` (`done`'s
/// mark and settle in the first lease's transaction, as the settling
/// transaction has them); then the publish. Local work (profile C) is written
/// in place, as before, and never reaches the graph ref. `created` paths are
/// already on the graph ref (ref mode's `create` publishes its file).
#[allow(clippy::too_many_arguments)]
pub fn record_edits_ref(
    repo: &Repo,
    mode: &crate::leases::graph::RefMode,
    store: &mut Store,
    actor: &str,
    edits: &[Edit],
    created: &[String],
    message: &str,
    now: u64,
    check: &dyn Fn(&mut Store) -> Result<(), GraphError>,
    mark: Option<&dyn Fn(mdkg_coord::ChangesetId) -> Command>,
    settle: Option<SettleHook<'_>>,
    fx: &mut Effects<'_>,
) -> Result<Recorded, GraphError> {
    record_edits_ref_with(
        repo,
        mode,
        store,
        actor,
        &[],
        edits,
        created,
        message,
        now,
        check,
        mark,
        settle,
        fx,
    )
    .map(|(recorded, _)| recorded)
}

/// [`record_edits_ref`] that also writes `new` files in its write session,
/// each under the first name free at the graph tip, in the same commit;
/// it returns their graph-relative paths in order.
#[allow(clippy::too_many_arguments)]
fn record_edits_ref_with(
    repo: &Repo,
    mode: &crate::leases::graph::RefMode,
    store: &mut Store,
    actor: &str,
    new: &[NewFile],
    edits: &[Edit],
    created: &[String],
    message: &str,
    now: u64,
    check: &dyn Fn(&mut Store) -> Result<(), GraphError>,
    mark: Option<&dyn Fn(mdkg_coord::ChangesetId) -> Command>,
    settle: Option<SettleHook<'_>>,
    fx: &mut Effects<'_>,
) -> Result<(Recorded, Vec<String>), GraphError> {
    let (fault, clock) = (fx.fault, fx.clock);
    use crate::record::publish::{Publish, Wrote, prepare_record_publish};
    let mut taken: Vec<String> = Vec::new();
    let release = |store: &mut Store, taken: &[String]| {
        for id in taken {
            store
                .execute(&Command::Release {
                    owner: actor.to_string(),
                    lease: mdkg_coord::LeaseId(id.clone()),
                    now,
                })
                .ok();
        }
    };
    let leases = match take_leases(
        repo,
        store,
        actor,
        fx.session.as_deref(),
        edits,
        now,
        &mut taken,
    ) {
        Ok(l) => l,
        Err(e) => {
            release(store, &taken);
            return Err(e);
        }
    };
    if let Err(e) = check(store).and_then(|()| fault("leased")) {
        release(store, &taken);
        return Err(e);
    }
    let (store_leases, graph_leases): (Vec<_>, Vec<_>) =
        leases.into_iter().partition(|(_, s)| is_store_scope(s));
    let (store_edits, graph_edits): (Vec<&Edit>, Vec<&Edit>) = edits
        .iter()
        .partition(|e| repo.store_scope(&e.node.path).is_some());
    // Local work: in place, as in checkout mode.
    if let Err(e) = store_edits
        .iter()
        .try_for_each(|e| require_unchanged(repo, e))
    {
        release(store, &taken);
        return Err(e);
    }
    if !store_edits.is_empty() {
        let owned: Vec<Edit> = store_edits
            .iter()
            .map(|e| Edit {
                node: e.node.clone(),
                fields: e.fields.clone(),
                content: e.content.clone(),
                changes: e.changes.clone(),
                expect: e.expect.clone(),
            })
            .collect();
        if let Err(e) = write_fields(repo, &owned).and_then(|()| fault("written")) {
            release(store, &taken);
            return Err(e);
        }
    }
    let mut recorded = Recorded {
        commit: String::new(),
        changesets: Vec::new(),
        store_leases: store_leases.into_iter().map(|(id, _)| id).collect(),
        taken: Vec::new(),
    };
    if graph_edits.is_empty() && new.is_empty() {
        recorded.taken = taken;
        return Ok((recorded, Vec::new()));
    }
    let lex = match config::load(&repo.root) {
        Ok(c) => lexical(&c),
        Err(e) => {
            release(store, &taken);
            return Err(e);
        }
    };
    let graph = mode.graph.name.clone();
    let lease_ids: Vec<String> = graph_leases.iter().map(|(id, _)| id.clone()).collect();
    let mut allowed: Vec<Scope> = graph_leases.iter().map(|(_, s)| s.clone()).collect();
    allowed.extend(created.iter().map(|p| repo.scope_for(p)));
    let subject = message.strip_prefix("mdkg: ").unwrap_or(message).to_owned();
    // Minted here, as the publish needs it, so a write refused before it
    // takes no id from the command's sequence.
    let request_id = fx.requests.next_id();
    // The new files' names, chosen in the session for the record step.
    let placed: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
    let wrote = prepare_record_publish(
        mode,
        store,
        (&request_id, "edit", actor),
        |w, store| {
            // At the graph tip, before the session writes anything.
            for edit in &graph_edits {
                require_unchanged(repo, edit)?;
            }
            let mut allowed = allowed.clone();
            let mut names: BTreeMap<&str, std::collections::BTreeSet<String>> = BTreeMap::new();
            for file in new {
                if !names.contains_key(file.folder) {
                    let taken = crate::record::create::names_at(mode, w.base(), file.folder)?;
                    names.insert(file.folder, taken);
                }
                let taken = names.get_mut(file.folder).expect("listed above");
                let rel = crate::record::create::free_name(file.folder, &file.stem, |c| {
                    taken.contains(&c.to_ascii_lowercase()) || mode.root().join(c).exists()
                })?;
                crate::record::create::check_new_file_lease(repo, store, actor, &rel, clock)?;
                let leaf = repo.scope_for(&rel);
                w.write(leaf.as_str(), file.content.as_bytes())?;
                taken.insert(rel.to_ascii_lowercase());
                allowed.push(leaf);
                placed.borrow_mut().push(rel);
            }
            for edit in &graph_edits {
                let content = edited_content(repo, lex, edit)?;
                let rel = repo.scope_for(&edit.node.path).to_string();
                w.write(&rel, content.as_bytes())?;
            }
            fault("written")?;
            Ok((
                Publish {
                    message: subject.clone(),
                    leases: lease_ids.clone(),
                    allowed,
                    trailers: Vec::new(),
                },
                (),
            ))
        },
        |store, prepared| {
            let source = mdkg_coord::Source {
                commit: prepared.commit.clone(),
                branch: graph.clone(),
            };
            let mut created = created.to_vec();
            created.extend(placed.borrow().iter().cloned());
            let ids = record_changesets(
                repo,
                store,
                actor,
                &graph_leases,
                &created,
                &source,
                now,
                mark,
                settle,
            )?;
            recorded.changesets = ids;
            Ok(())
        },
        fx,
    );
    match wrote {
        Ok(Wrote::Done((), written)) => {
            recorded.commit = written.map(|w| w.receipt.commit).unwrap_or_default();
            recorded.taken = taken;
            Ok((recorded, placed.into_inner()))
        }
        Ok(Wrote::Already(written)) => {
            recorded.commit = written.receipt.commit;
            recorded.taken = taken;
            Ok((recorded, placed.into_inner()))
        }
        Err(e) => {
            release(store, &taken);
            Err(e)
        }
    }
}

/// Records a ref-mode request's changesets, one per lease, at `source` (the
/// prepared commit). With a `mark` (`done`), the one lease's changeset, the
/// mark and the settle check share one transaction, as a-flow's settling
/// transaction requires; otherwise every changeset of the request is recorded
/// in one transaction.
#[allow(clippy::too_many_arguments)]
pub fn record_changesets(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    leases: &[(String, Scope)],
    created: &[String],
    source: &mdkg_coord::Source,
    now: u64,
    mark: Option<&dyn Fn(mdkg_coord::ChangesetId) -> Command>,
    mut settle: Option<SettleHook<'_>>,
) -> Result<Vec<String>, GraphError> {
    let seam = repo.graph_git();
    let state = store.coordinator().map_err(store_error)?;
    let current = state.leaves();
    let created_leaves: Vec<String> = created
        .iter()
        .map(|p| repo.scope_for(p).to_string())
        .collect();
    let mut commands = Vec::new();
    for (i, (lease, scope)) in leases.iter().enumerate() {
        let mut files: BTreeMap<Scope, String> = BTreeMap::new();
        for f in seam.files_under(scope.as_str()).map_err(git_error)? {
            check_scope_text(&Scope::new(f.as_str())).map_err(|e| e.at(f.clone(), None))?;
            files.entry(Scope::new(f.as_str())).or_insert(f);
        }
        let mut extra: Vec<String> = current
            .keys()
            .filter(|l| scope.contains(l))
            .map(ToString::to_string)
            .collect();
        if i == 0 {
            extra.extend(created_leaves.iter().cloned());
        }
        for f in extra {
            files.entry(Scope::new(f.as_str())).or_insert(f);
        }
        let mut changes = Changes::new();
        for (leaf, file) in files {
            let have = seam.file_digest(&file).map_err(git_error)?;
            if current.get(&leaf) != have.as_ref() {
                changes.insert(leaf, have);
            }
        }
        commands.push(Command::Commit {
            owner: actor.to_string(),
            lease: mdkg_coord::LeaseId(lease.clone()),
            changes,
            source: Some(source.clone()),
            now,
            landed: false,
        });
    }
    let refused = |e: &mdkg_coord::Error| {
        refusal(e).with_hint("the graph changed under your lease: re-read the node and retry")
    };
    if let Some(mark) = mark {
        let [commit] = commands.as_slice() else {
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                "a marked write records one lease",
            ));
        };
        let made = std::cell::Cell::new(None);
        if let Some(h) = settle.as_mut() {
            h.warm(store, &source.commit);
        }
        let mut check = |tx: &rusqlite::Connection| -> Result<bool, StoreError> {
            let changeset = made.get().map(|c: mdkg_coord::ChangesetId| c.to_string());
            match settle.as_mut() {
                Some(h) => h.check(tx, &source.commit, changeset.as_deref()),
                None => Ok(true),
            }
        };
        let chained = store
            .execute_then_checked(
                commit,
                |_, outcome| match outcome {
                    Outcome::Committed { changeset } => {
                        made.set(Some(*changeset));
                        Some(mark(*changeset))
                    }
                    _ => None,
                },
                Some(&mut check),
            )
            .map_err(store_error)?;
        if !chained.checked {
            return Err(GraphError::conflict(
                Code::EntryGateFailed,
                "the gate refused: nothing was recorded or published",
            ));
        }
        if !chained.recorded {
            return Err(chained
                .second
                .as_ref()
                .and_then(Outcome::error)
                .map(refused)
                .unwrap_or_else(|| {
                    GraphError::failure(Code::CoordStoreFailed, "the record was refused")
                }));
        }
        return match chained.first {
            Outcome::Committed { changeset } => Ok(vec![changeset.to_string()]),
            Outcome::Refused { error } => Err(refused(&error)),
            _ => Ok(Vec::new()),
        };
    }
    record_commit_chain(store, &commands)
}

/// Record all named file leases together after a native checkout commit.
pub(crate) fn record_commit_chain(
    store: &mut Store,
    commands: &[Command],
) -> Result<Vec<String>, GraphError> {
    let mut rest = commands.iter().skip(1).cloned();
    let Some(first) = commands.first() else {
        return Ok(Vec::new());
    };
    let chain = store
        .execute_chain(first, |_, _| rest.next())
        .map_err(store_error)?;
    let mut ids = Vec::new();
    for outcome in &chain.outcomes {
        match outcome {
            Outcome::Committed { changeset } => ids.push(changeset.to_string()),
            Outcome::Refused { error } => {
                return Err(refusal(error)
                    .with_hint("the graph changed under your lease: re-read the node and retry"));
            }
            _ => {}
        }
    }
    if !chain.recorded {
        return Err(GraphError::failure(
            Code::CoordStoreFailed,
            "the request's changesets were refused together",
        ));
    }
    Ok(ids)
}

/// Takes (or reuses) a lease for each edited node. Leases taken are pushed to
/// `taken` as they're granted, so a caller can release them on failure. A
/// lease of the actor's that another session than the caller's (`session`)
/// holds is never reused: the edit is refused with `coord.held_by_session`
/// before anything is written.
fn take_leases(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    session: Option<&str>,
    edits: &[Edit],
    now: u64,
    taken: &mut Vec<String>,
) -> Result<Vec<(String, Scope)>, GraphError> {
    // An owner name reaches other actors: the same rule as a claim's.
    crate::mail::check_actor_mailbox(actor, true)?;
    let mut leases: Vec<(String, Scope)> = Vec::new();
    for edit in edits {
        let leaf = repo.leaf(&edit.node.path)?;
        check_scope_text(&leaf)?;
        let state = store.coordinator().map_err(store_error)?;
        // The node held under another path (a file renamed in some
        // worktree) is held all the same: never edited around its holder.
        let key = repo.node_key(&leaf, &edit.node.qid);
        if let Some(h) = state
            .node_holder(&key)
            .filter(|h| h.scope != leaf && h.deadline > now)
        {
            return Err(held_elsewhere(&edit.node.qid, h, actor));
        }
        // The same rule as a claim: a role or a turn never covers a node.
        let existing = covering_lease(&state, actor, &leaf).filter(|l| l.deadline > now);
        if let Some(l) = existing {
            crate::leases::engine::check_session(l, session)
                .map_err(|e| e.at(l.scope.to_string(), None))?;
        }
        let existing = existing.map(|l| (l.id.to_string(), l.scope.clone()));
        if let Some(found) = existing {
            // Never under a lease an older build granted on a scope this
            // one refuses: it lapses instead.
            if !repo.lease_still_granted(&found.1) {
                return Err(GraphError::conflict(
                    Code::CoordLeaseHeld,
                    format!(
                        "your lease {} covers this, on a scope this build doesn't lease",
                        found.0
                    ),
                )
                .with_hint(format!(
                    "release it (`{BIN} release {}`) or let it lapse, then try again",
                    found.0
                )));
            }
            // Main moved past your lease only by your own commits: it's
            // settled as landed, together with a fresh lease on the same
            // scope, which this edit then uses.
            let node = (found.1 == leaf).then(|| key.clone());
            let lease = settle_landed(repo, store, actor, &found.0, &found.1, node, now)?;
            let found = match lease {
                Some(fresh) => {
                    taken.push(fresh.clone());
                    (fresh, found.1)
                }
                None => found,
            };
            // One folder lease covering several edits is committed once.
            if !leases.iter().any(|(id, _)| *id == found.0) {
                leases.push(found);
            }
            continue;
        }
        // The cap, read inside the claim's own transaction.
        let claim = Command::Claim {
            owner: actor.to_string(),
            scope: leaf.clone(),
            mode: mdkg_coord::Mode::Exclusive,
            now,
            request: None,
            node: Some(key.clone()),
            branch: None,
        };
        let outcome = claim_within_cap(repo, store, claim)?;
        match outcome {
            Outcome::Lease { lease } => {
                taken.push(lease.to_string());
                leases.push((lease.to_string(), leaf));
            }
            Outcome::Refused { error } => {
                let state = store.coordinator().map_err(store_error)?;
                let holder = state
                    .holders(&leaf)
                    .next()
                    .or_else(|| state.node_holder(&key))
                    .cloned();
                return Err(match holder {
                    Some(h) => held_elsewhere(&edit.node.qid, &h, actor),
                    None => refusal(&error),
                });
            }
            other => {
                return Err(GraphError::failure(
                    Code::CoordStoreFailed,
                    format!("unexpected outcome {other:?}"),
                ));
            }
        }
    }
    Ok(leases)
}

/// Settles your lease `id` on `scope` when main moved past its base only by
/// work this worktree already has: you committed on main itself, or your
/// branch merged, without losing any outside work. That holds when
/// (i) main's content under the scope is this worktree's HEAD's
/// and (ii) no commit on main that changed the scope is missing from HEAD:
/// then main holds exactly your version, and you have seen every change
/// main made there. The lease is committed `landed` with the scope's
/// content as main has it, from main's tip (so it settles at once), and a
/// fresh lease on the same scope (based on main as it is) is taken in the
/// same transaction, so nobody can claim in between. Returns the fresh
/// lease's id; `None` leaves the lease as it was, and a real change on
/// main under it still ends it in conflict at commit.
fn settle_landed(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    id: &str,
    scope: &Scope,
    node: Option<String>,
    now: u64,
) -> Result<Option<String>, GraphError> {
    if is_store_scope(scope) || is_role_or_turn(scope) {
        return Ok(None);
    }
    let state = store.coordinator().map_err(store_error)?;
    let lease_id = mdkg_coord::LeaseId(id.to_string());
    let Some(lease) = state.lease(&lease_id) else {
        return Ok(None);
    };
    if state.snapshot(scope) == lease.base {
        return Ok(None);
    }
    let mode = lease.mode;
    // The settle ref (main, or the graph ref) and the graph content's
    // commit (HEAD, or the cache's C) pinned to commits once: every check,
    // the content named and the source are of these, so a ref that moves
    // meanwhile can't slip an unseen change in.
    let seam = repo.graph_git();
    let branch = seam.settle_ref();
    let main = seam.commit_of(&branch).map_err(git_error)?;
    let head = seam.head().map_err(git_error)?.commit;
    let path = scope.as_str();
    if !seam.same_under(&main, &head, path).map_err(git_error)?
        || seam
            .touched_between(&head, &main, path)
            .map_err(git_error)?
    {
        return Ok(None);
    }
    // The scope's whole content as main has it: every file there, and
    // every leaf the coordinator holds there that main doesn't.
    let mut changes = Changes::new();
    for (leaf, content) in seam.leaves(&main, path).map_err(git_error)? {
        if scope.contains(&leaf) {
            changes.insert(leaf, Some(content));
        }
    }
    for leaf in state.leaves().into_keys().filter(|l| scope.contains(l)) {
        changes.entry(leaf).or_insert(None);
    }
    if changes.is_empty() {
        return Ok(None);
    }
    let source = mdkg_coord::Source {
        commit: main,
        branch: branch.clone(),
    };
    let commit = Command::Commit {
        owner: actor.to_string(),
        lease: lease_id,
        changes,
        source: Some(source),
        now,
        landed: true,
    };
    let chained = store
        .execute_then(&commit, |_, outcome| {
            matches!(outcome, Outcome::Committed { .. }).then(|| Command::Claim {
                owner: actor.to_string(),
                scope: scope.clone(),
                mode,
                now,
                request: None,
                node: node.clone(),
                branch: None,
            })
        })
        .map_err(store_error)?;
    // Refused: the settle ref moved under the lease after all (its content
    // isn't what was checked), which ends the lease in conflict, before
    // anything is written.
    if let Some(error) = chained.first.error() {
        return Err(refusal(error).with_hint(changed_under(repo, &branch, scope.as_str())));
    }
    Ok(match (chained.recorded, chained.second) {
        (true, Some(Outcome::Lease { lease })) => Some(lease.to_string()),
        _ => None,
    })
}

/// The hint for a change that reached the settle ref under a lease. In ref
/// mode it's the graph ref, which no branch merges: re-read and retry. In
/// checkout mode it's main (`branch`), merged into your branch.
pub fn changed_under(repo: &Repo, branch: &str, path: &str) -> String {
    if repo.mode.is_some() {
        format!(
            "the graph changed {} under your lease: re-read it and retry",
            crate::shown::shown(path)
        )
    } else {
        format!(
            "main changed {} under your lease: merge main into your branch (`git merge {}`), \
             resolve it, and commit",
            crate::shown::shown(path),
            crate::shown::shown(branch)
        )
    }
}

/// Another actor's lease on a node: its holder and scope as data, never in
/// the message, where a name another actor chose would read as ours.
pub fn held_elsewhere(qid: &str, h: &mdkg_coord::Lease, actor: &str) -> GraphError {
    // Your own lease under the node's old path (you moved the file, or a
    // move was merged): say so, and how to move the lease too.
    if h.owner == actor {
        return GraphError::new(
            mdkg_graph::ErrorKind::Conflict,
            mdkg_format::Diagnostic::error(
                Code::CoordLeaseHeld,
                format!(
                    "you hold {} under another path ({})",
                    crate::records::display_ref(qid),
                    h.id
                ),
            )
            .at(h.scope.to_string(), None)
            .for_node(qid.to_string())
            .with_hint(format!(
                "release that lease (`{BIN} release {}`), then claim the node again",
                h.id
            )),
        );
    }
    GraphError::new(
        mdkg_graph::ErrorKind::Conflict,
        mdkg_format::Diagnostic::error(
            Code::CoordLeaseHeld,
            format!(
                "{} is held by another lease {} ({})",
                crate::records::display_ref(qid),
                blocking_lease_term(h),
                h.id
            ),
        )
        .at(h.scope.to_string(), None)
        .held_by([h.owner.clone()])
        .for_node(qid.to_string())
        .with_hint("pick other work, or wait for the lease to end"),
    )
}

/// An edit's new content: its fields set in the node's current text (or
/// `retype`'s whole content).
pub(crate) fn edited_content(
    repo: &Repo,
    lex: frontmatter::Lexical,
    edit: &Edit,
) -> Result<String, GraphError> {
    let path = repo.root.join(&edit.node.path);
    let mut content = match &edit.content {
        Some(c) => c.clone(),
        None => std::fs::read_to_string(&path).map_err(|e| {
            GraphError::failure(
                Code::IoReadFailed,
                format!("can't read {}: {e}", edit.node.path),
            )
        })?,
    };
    for (key, value) in &edit.fields {
        let clamped;
        let value = match value {
            FmValue::String(v) if *key == "updated" => {
                clamped = FmValue::String(not_before(v, &[&edit.node.created, &edit.node.updated]));
                &clamped
            }
            _ => value,
        };
        content = frontmatter::set_field_with(&content, &edit.node.path, key, value, lex)
            .map_err(|e| GraphError::from_format(&e, &repo.root))?;
    }
    let after = apply_changes(&content, &edit.node.path, &edit.changes, lex)?;
    // Batch edits are rendered again under the writer's lock. Validate
    // those final bytes too, without changing format or journal replay.
    if lex == frontmatter::Lexical::Ascii && !edit.changes.is_empty() {
        mdkg_graph::validate::check_task_write(&after, &edit.node.path)?;
    }
    Ok(after)
}

/// [`Edit::expect`]'s compare-and-swap: the node's bytes now (under the
/// lease, or in the write session at the graph tip) are the ones the
/// caller read. Each writer runs it before anything of the edit is
/// written, snapshotted or put back, so a refusal leaves the file as it
/// is. A file missing or unreadable now counts as changed.
fn require_unchanged(repo: &Repo, edit: &Edit) -> Result<(), GraphError> {
    let Some(expect) = &edit.expect else {
        return Ok(());
    };
    let now = std::fs::read(repo.root.join(&edit.node.path))
        .ok()
        .map(|b| Digest::of_bytes(&b));
    if now.as_ref() == Some(expect) {
        Ok(())
    } else {
        Err(changed_since_read(&edit.node))
    }
}

/// The refusal of an edit whose node changed after the caller read it
/// ([`Edit::expect`]): a conflict, re-read and retry, as a graph write
/// that went stale is.
fn changed_since_read(node: &IndexNode) -> GraphError {
    GraphError::new(
        mdkg_graph::ErrorKind::Conflict,
        Diagnostic::error(
            Code::GraphWriteStale,
            format!(
                "{} changed after it was read and before it was written, so nothing was written",
                crate::records::display_ref(&node.qid)
            ),
        )
        .at(node.path.clone(), None)
        .for_node(node.qid.clone())
        .with_hint("run the same command again: it reads the node as it is now"),
    )
}

/// Writes each edit's frontmatter fields into its file.
fn write_fields(repo: &Repo, edits: &[Edit]) -> Result<(), GraphError> {
    write_contents(repo, &edited_contents(repo, edits)?)
}

/// Each edited file's path (under the graph root), its name as the edit
/// gives it, and its new content, before anything is written.
fn edited_contents(
    repo: &Repo,
    edits: &[Edit],
) -> Result<Vec<(std::path::PathBuf, String, String)>, GraphError> {
    let lex = lexical(&config::load(&repo.root)?);
    edits
        .iter()
        .map(|edit| {
            Ok((
                repo.root.join(&edit.node.path),
                edit.node.path.clone(),
                edited_content(repo, lex, edit)?,
            ))
        })
        .collect()
}

fn write_contents(
    repo: &Repo,
    contents: &[(std::path::PathBuf, String, String)],
) -> Result<(), GraphError> {
    for (path, rel, content) in contents {
        if repo.store_scope(rel).is_some() {
            let previous = std::fs::read(path).map_err(|e| {
                GraphError::failure(Code::IoReadFailed, format!("can't read {rel}: {e}"))
            })?;
            crate::validate::retire_local_task(repo, path, &previous, content.as_bytes())?;
        }
        atomic_write(path, content.as_bytes()).map_err(|e| {
            GraphError::failure(Code::IoWriteFailed, format!("can't write {rel}: {e}"))
        })?;
    }
    Ok(())
}

/// The graph checkout's crash journal for [`record_edits_checked`]: each
/// edited file that reaches git, from its snapshot to its new content,
/// each created one (absent before, as it is now after), and each file
/// about to be linked (absent before, `to_link`'s bytes after). `None`
/// outside the shared graph checkout. Local work (profile C) is never
/// committed, so it isn't journaled.
fn journal_edits(
    repo: &Repo,
    snapshots: &[(std::path::PathBuf, Option<Vec<u8>>)],
    contents: &[(std::path::PathBuf, String, String)],
    created: &[String],
    to_link: &[(String, &[u8])],
) -> Result<Option<mdkg_session::install::worktree::WriteJournal>, GraphError> {
    use mdkg_session::install::worktree::{JournalChange, journal_graph_write};
    let linking: Vec<(std::path::PathBuf, &[u8])> = to_link
        .iter()
        .filter(|(rel, _)| repo.store_scope(rel).is_none())
        .map(|(rel, bytes)| (repo.root.join(rel), *bytes))
        .collect();
    let created_now: Vec<(std::path::PathBuf, Option<Vec<u8>>)> = created
        .iter()
        .filter(|rel| repo.store_scope(rel).is_none())
        .map(|rel| {
            let path = repo.root.join(rel);
            let bytes = std::fs::read(&path).ok();
            (path, bytes)
        })
        .collect();
    let mut changes: Vec<JournalChange<'_>> = snapshots
        .iter()
        .zip(contents)
        .filter(|(_, (_, rel, _))| repo.store_scope(rel).is_none())
        .map(|((path, old), (_, _, new))| JournalChange {
            path,
            old: old.as_deref(),
            new: Some(new.as_bytes()),
        })
        .collect();
    changes.extend(created_now.iter().map(|(path, bytes)| JournalChange {
        path,
        old: None,
        new: bytes.as_deref(),
    }));
    changes.extend(linking.iter().map(|(path, bytes)| JournalChange {
        path,
        old: None,
        new: Some(bytes),
    }));
    journal_graph_write(&repo.top, &changes).map_err(mdkg_session::RunError::into_graph_error)
}

/// Replaces a file whole: the bytes go to a temporary file beside it, are
/// synced, and are renamed over it, so a crash leaves the old file or the
/// new one, never a partial one; then the folder is synced, so the rename
/// itself survives a power loss.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_with_sync(path, bytes, |dir| mdkg_format::fs::sync_dir_on_unix(dir))
}

/// Replace a file whole and run the caller's directory barrier after the rename.
pub(crate) fn atomic_write_with_sync(
    path: &Path,
    bytes: &[u8],
    sync: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(
        ".mdkg-write-{name}-{}.tmp",
        mdkg_format::Uuid7::now()
    ));
    // The file keeps its permissions: the temporary is private until it
    // has them.
    let existing = std::fs::metadata(path).ok().map(|m| m.permissions());
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if existing.is_some() {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        if let Some(p) = &existing {
            std::fs::set_permissions(&tmp, p.clone())?;
        }
        std::fs::rename(&tmp, path)?;
        sync(dir)
    })();
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result
}

/// Makes one git commit of the leased scopes plus `created`, and records a
/// changeset per lease. On failure, says whether the git commit was made.
#[allow(clippy::too_many_arguments)]
pub fn commit_and_record(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    leases: &[(String, Scope)],
    created: &[String],
    message: &str,
    now: u64,
    mark: Option<&dyn Fn(mdkg_coord::ChangesetId) -> Command>,
    mut settle: Option<SettleHook<'_>>,
) -> Result<Recorded, (GraphError, bool)> {
    let before = |e: GraphError| (e, false);
    let after = |e: GraphError| (e, true);
    let created_leaves: Vec<String> = created
        .iter()
        .map(|p| repo.scope_for(p).to_string())
        .collect();
    let mut paths: Vec<String> = leases.iter().map(|(_, s)| s.to_string()).collect();
    paths.extend(created_leaves.iter().cloned());
    paths.sort();
    paths.dedup();
    // Every file recorded under a lease is shown to other actors (`status`,
    // sync notes): checked as a lease's scope is, before anything is
    // committed, so an unchecked path never enters the commit.
    for (_, scope) in leases {
        for f in git::files_under(&repo.top, scope.as_str())
            .map_err(git_error)
            .map_err(before)?
        {
            check_scope_text(&Scope::new(f.as_str()))
                .map_err(|e| e.at(f.clone(), None))
                .map_err(before)?;
        }
    }
    let committed = git::commit_paths(&repo.top, &paths, message)
        .map_err(git_error)
        .map_err(before)?;
    let wrap = if committed { after } else { before };
    let source = git::head(&repo.top).map_err(git_error).map_err(wrap)?;
    let mut changesets = Vec::new();
    for (i, (lease, scope)) in leases.iter().enumerate() {
        let state = store.coordinator().map_err(store_error).map_err(wrap)?;
        let current = state.leaves();
        let mut changes = Changes::new();
        // One spelling per file: the disk's when the file is there (scopes
        // ignore case, and the coordinator may hold another spelling), the
        // coordinator's only for files that are gone.
        let mut files: BTreeMap<Scope, String> = BTreeMap::new();
        for f in git::files_under(&repo.top, scope.as_str())
            .map_err(git_error)
            .map_err(wrap)?
        {
            files.entry(Scope::new(f.as_str())).or_insert(f);
        }
        let mut extra: Vec<String> = current
            .keys()
            .filter(|l| scope.contains(l))
            .map(ToString::to_string)
            .collect();
        if i == 0 {
            extra.extend(created_leaves.iter().cloned());
        }
        for f in extra {
            files.entry(Scope::new(f.as_str())).or_insert(f);
        }
        for (leaf, file) in files {
            let have = git::file_digest(&repo.top, &file)
                .map_err(git_error)
                .map_err(wrap)?;
            if current.get(&leaf) != have.as_ref() {
                changes.insert(leaf, have);
            }
        }
        let commit = Command::Commit {
            owner: actor.to_string(),
            lease: mdkg_coord::LeaseId(lease.clone()),
            changes,
            source: Some(source.clone()),
            now,
            landed: false,
        };
        // The first lease's changeset carries the caller's mark, and its
        // settle, in the same transaction.
        let made = std::cell::Cell::new(None);
        let mut hook = if i == 0 { settle.take() } else { None };
        if let Some(h) = hook.as_mut() {
            h.warm(store, &source.commit);
        }
        let mut check = |tx: &rusqlite::Connection| -> Result<bool, StoreError> {
            let changeset = made.get().map(|c: mdkg_coord::ChangesetId| c.to_string());
            match hook.as_mut() {
                Some(h) => h.check(tx, &source.commit, changeset.as_deref()),
                None => Ok(true),
            }
        };
        let checked: Option<mdkg_coord_sqlite::BeforeCommit<'_>> =
            (i == 0 && mark.is_some()).then_some(&mut check);
        let chained = store
            .execute_then_checked(
                &commit,
                |_, outcome| match (mark.filter(|_| i == 0), outcome) {
                    (Some(mark), Outcome::Committed { changeset }) => {
                        made.set(Some(*changeset));
                        Some(mark(*changeset))
                    }
                    _ => None,
                },
                checked,
            )
            .map_err(store_error)
            .map_err(wrap)?;
        if !chained.checked {
            // The settle refused (its gate failed), which rolled the
            // changeset and the mark back: the commit stays, unsettled,
            // and the caller reports why.
            let short = &source.commit[..source.commit.len().min(12)];
            return Err(wrap(GraphError::conflict(
                Code::EntryGateFailed,
                format!("the work is committed in {short}, but not settled"),
            )));
        }
        if !chained.recorded {
            // The mark was refused, which rolled the changeset back too:
            // nothing is recorded and the lease is as it was, so running
            // the command again records both.
            let short = &source.commit[..source.commit.len().min(12)];
            let refused = chained
                .second
                .as_ref()
                .and_then(Outcome::error)
                .map(refusal)
                .unwrap_or_else(|| {
                    GraphError::failure(Code::CoordStoreFailed, "the record was refused")
                });
            let what = if created.is_empty() {
                "the work is"
            } else {
                "the work and its checkpoint are"
            };
            let message = format!(
                "{what} committed in {short}, but not recorded: {}",
                refused.diagnostic.message
            );
            return Err(wrap(
                GraphError::new(
                    refused.kind,
                    Diagnostic {
                        message,
                        hint: None,
                        ..*refused.diagnostic
                    },
                )
                .with_hint("run the same command again to record it"),
            ));
        }
        let outcome = chained.first;
        match outcome {
            Outcome::Committed { changeset } => changesets.push(changeset.to_string()),
            Outcome::Refused { error } if committed => {
                // The commit landed: say so first, then why it isn't
                // recorded. Nothing is to be run again: the work is in git,
                // and a second run would only find it done.
                let short = &source.commit[..source.commit.len().min(12)];
                let what = if created.is_empty() {
                    "the work is"
                } else {
                    "the work and its checkpoint are"
                };
                let refused = refusal(&error);
                let message = format!(
                    "{what} committed in {short}, but not recorded: {} ({})",
                    crate::shown::shown(scope.as_str()),
                    refused.diagnostic.message
                );
                let hint = format!(
                    "another change to it reached main while you held it: merge main into \
                     your branch (`git merge {}`), resolve {}, and commit; your work lands \
                     with your branch",
                    crate::shown::shown(&git::main_ref(&repo.top)),
                    crate::shown::shown(scope.as_str())
                );
                return Err(wrap(
                    GraphError::new(
                        refused.kind,
                        Diagnostic {
                            message,
                            ..*refused.diagnostic
                        },
                    )
                    .with_hint(hint),
                ));
            }
            Outcome::Refused { error } => {
                return Err(wrap(refusal(&error)));
            }
            _ => {}
        }
    }
    Ok(Recorded {
        store_leases: Vec::new(),
        taken: Vec::new(),
        commit: source.commit,
        changesets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "---\nid: task-1\ntype: task\ntitle: T\ntags: [a]\n---\n# Overview\n\nOld.\n\n## Detail\n\nKept.\n\n```md\n# Not a heading\n```\n\n# Test Plan\n\nRun.\n\n# Notes\n\nLast.\n";

    fn applied(changes: &[Change]) -> Result<String, GraphError> {
        apply_changes(NODE, "task-1.md", changes, frontmatter::Lexical::Ascii)
    }

    #[test]
    fn a_section_is_replaced_to_the_next_level_one_heading_and_fences_are_text() {
        let out =
            applied(&[Change::Section("Overview".into(), Some("New.".into()))]).expect("applied");
        assert!(out.contains("# Overview\n\nNew.\n\n# Test Plan\n"), "{out}");
        assert!(
            !out.contains("Kept.") && !out.contains("Not a heading"),
            "{out}"
        );
        // A heading inside a fence names no section.
        let err = applied(&[Change::Section("Not a heading".into(), None)]).unwrap_err();
        assert_eq!(err.code(), Code::UsageInvalidArguments);
        let out =
            applied(&[Change::Section("Notes".into(), Some("End.".into()))]).expect("last section");
        assert!(out.ends_with("# Notes\n\nEnd.\n"), "{out}");
        let change = Change::Section("Two".into(), Some("New.".into()));
        let body = "# One\rKeep.\r# Two\rOld.\r# Three\nEnd.\n";
        let out = edited_body(body, &change).expect("bare CR");
        assert_eq!(out, "# One\rKeep.\r# Two\n\nNew.\n\n# Three\nEnd.\n");
    }

    #[test]
    fn tilde_and_longer_fences_hide_headings_from_section_edits() {
        let body = "---\nid: task-1\ntype: task\ntitle: T\n---\n# Overview\n\n~~~\n# Decoy\n~~~\n\n````md\n```\n# Inner\n```\n````\n\n# Notes\n\nLast.\n";
        for decoy in ["Decoy", "Inner"] {
            let err = apply_changes(
                body,
                "task-1.md",
                &[Change::Section(decoy.into(), None)],
                frontmatter::Lexical::Ascii,
            )
            .unwrap_err();
            assert_eq!(err.code(), Code::UsageInvalidArguments, "{decoy}");
        }
        // The whole Overview, both fences in it, is one section.
        let out = apply_changes(
            body,
            "task-1.md",
            &[Change::Section("Overview".into(), Some("New.".into()))],
            frontmatter::Lexical::Ascii,
        )
        .expect("applied");
        assert!(
            out.ends_with("# Overview\n\nNew.\n\n# Notes\n\nLast.\n"),
            "{out}"
        );
        // New text may not leave a fence open over the sections after it.
        let err =
            applied(&[Change::Section("Overview".into(), Some("~~~\nopen".into()))]).unwrap_err();
        assert_eq!(err.code(), Code::UsageInvalidArguments);
        let deep = format!("{}x", "- ".repeat(65));
        let change = Change::Section("Overview".into(), Some(deep));
        let err = edited_body(NODE, &change).expect_err("unknown fence state");
        assert!(err.contains("nesting limit"));
    }

    #[test]
    fn a_removed_section_takes_its_heading_and_the_rest_stays() {
        let out = applied(&[Change::Section("Test Plan".into(), None)]).expect("applied");
        assert!(!out.contains("Test Plan") && !out.contains("Run."), "{out}");
        assert!(
            out.contains("Kept.") && out.ends_with("# Notes\n\nLast.\n"),
            "{out}"
        );
    }

    #[test]
    fn lists_gain_each_value_once_and_lose_named_ones_and_other_lines_stay() {
        let out = applied(&[
            Change::Add("tags".into(), vec!["a".into(), "b".into()]),
            Change::Add("relates".into(), vec!["task-2".into()]),
            Change::Remove("tags".into(), vec!["a".into()]),
        ])
        .expect("applied");
        assert!(out.contains("tags: [b]\n"), "{out}");
        assert!(out.contains("relates: [task-2]\n"), "{out}");
        assert!(
            out.contains("title: T\n") && out.contains("# Overview\n\nOld."),
            "{out}"
        );
        let err = applied(&[Change::Add("title".into(), vec!["x".into()])]).unwrap_err();
        assert_eq!(err.code(), Code::UsageInvalidArguments);
    }

    #[test]
    fn replace_needs_its_text_and_append_ends_the_body() {
        let out = applied(&[
            Change::Replace("Old.".into(), "Newer.".into()),
            Change::Append("Tail.".into()),
        ])
        .expect("applied");
        assert!(out.contains("# Overview\n\nNewer.\n"), "{out}");
        assert!(out.ends_with("Last.\n\nTail.\n"), "{out}");
        for missing in ["", "absent"] {
            let err = applied(&[Change::Replace(missing.into(), "x".into())]).unwrap_err();
            assert_eq!(err.code(), Code::UsageInvalidArguments);
        }
    }
}
