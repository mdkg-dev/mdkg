//! The list of mdkg-git's public functions, each classified. The scan
//! reads the crate's source: every `pub` function (`const`, `async`,
//! `unsafe` and `extern` ones too; never `pub(crate)` and the like) at
//! module level, in inline modules and in `impl` blocks, plus methods of
//! public traits. Test modules are left out. A public function added
//! without a row fails, and so does a primitive whose row no parity test
//! claims. A function that answers a git command in process is `Parity`:
//! no row may leave one without a case.

use std::collections::BTreeSet;
use std::path::Path;

/// What a public function is, for parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// It answers a git command in process: a parity test claims it.
    Parity,
    /// It is, or runs, the git command itself: git's answer by
    /// construction.
    Runs(&'static str),
    /// It answers no git command.
    Not(&'static str),
}

use Kind::{Not, Parity, Runs};

const PROCESS: Kind = Not("the process registry and its counters");
const SCOPE: Kind = Not("a request's trust and override scope");
const CACHE: Kind = Not("the read cache and its counters");
const COMMAND: Kind = Runs("the hardened git command builder");
const OVERLAY: Kind = Not("a request's config environment overlay");

/// Every public function, by `<file>::[<Type>::]<name>`.
pub const REGISTRY: &[(&str, Kind)] = &[
    ("children::note_spawn", PROCESS),
    ("children::Kind::as_str", PROCESS),
    ("children::Kind::of", PROCESS),
    ("children::count_start", PROCESS),
    ("children::count_program", PROCESS),
    ("children::starts", PROCESS),
    ("children::without_spawn", PROCESS),
    ("children::refused", PROCESS),
    ("children::tally", PROCESS),
    ("children::spawned_here", PROCESS),
    ("children::spawned", PROCESS),
    ("children::spawn", PROCESS),
    ("children::Tracked::id", PROCESS),
    ("children::Tracked::child", PROCESS),
    ("children::Tracked::kill_group", PROCESS),
    ("children::stopping", PROCESS),
    ("children::stop", PROCESS),
    ("children::output", PROCESS),
    ("commit::commit_at", Parity),
    (
        "commit::expected_head",
        Not(
            "binds a commit's expected head; its HEAD reads are symbolic_ref's and rev_verify's parity",
        ),
    ),
    (
        "commit::settle",
        Not("compares a branch tip with a caller's receipt, which no git command answers"),
    ),
    (
        "commit::message_digest",
        Not("a digest of a message's bytes"),
    ),
    ("hand_edits::path_history", Parity),
    ("hand_edits::checkout_paths", Parity),
    ("history::Output::success", Not("an exit code's reading")),
    ("history::reads", CACHE),
    ("history::read", Parity),
    ("history::in_history_of", Parity),
    ("history::range_messages", Parity),
    ("history::ref_advance", Parity),
    ("history::clean_remerge", Parity),
    ("history::commit_of_full", Parity),
    ("history::ref_commit", Parity),
    ("history::commits_with_prefix", Parity),
    ("history::blobs_under", Parity),
    ("history::lag", Parity),
    (
        "history::reflog_moves",
        Not("a reflog's old and new ids, which no git command prints"),
    ),
    (
        "history::strict::VerificationHistory::open",
        Not("opens the object store for full-ID verification reads"),
    ),
    ("history::strict::VerificationHistory::range", Parity),
    ("history::strict::VerificationHistory::contains", Parity),
    ("history::strict::VerificationHistory::paths", Parity),
    (
        "history::strict::VerificationHistory::clean_remerge",
        Parity,
    ),
    // mdkg-api's strict fixtures cover these read contracts.
    (
        "history::strict::first_parent_ranges",
        Not("requires a complete first-parent chain and returns parent/child pairs"),
    ),
    (
        "history::strict::tree_entries",
        Not("validates tree path components and returns typed entries"),
    ),
    (
        "history::strict::bounded_blob",
        Not("requires a blob object and enforces a caller-supplied byte cap"),
    ),
    (
        "history::strict::blob_prefix",
        Not("reads a bounded prefix from a blob without inflating oversized loose objects"),
    ),
    ("lib::minimum_version", Not("a version string")),
    ("lib::upgrade_hint", Not("a hint string")),
    ("lib::process_discovery_overridden", SCOPE),
    ("lib::discovery_overridden", SCOPE),
    ("lib::with_discovery_overridden", SCOPE),
    ("lib::main_ref_override", SCOPE),
    ("lib::with_main_ref", SCOPE),
    ("lib::WorktreeTrust::current", SCOPE),
    ("lib::WorktreeTrust::apply_to", SCOPE),
    ("lib::with_worktree_trust", SCOPE),
    ("lib::with_checkout", SCOPE),
    (
        "lib::checked_worktree",
        Not("mdkg's worktree trust check; its discovery is common_dir's and toplevel's parity"),
    ),
    (
        "lib::checked_worktree_with_trust",
        Not("mdkg's worktree trust check; its discovery is common_dir's and toplevel's parity"),
    ),
    ("lib::fresh_reads", CACHE),
    ("lib::repository_state", CACHE),
    ("lib::fresh_reads_count", CACHE),
    ("lib::git_program", Not("finds the git program")),
    ("lib::find_git", Not("finds the git program")),
    ("lib::command", COMMAND),
    ("lib::config_command", COMMAND),
    ("lib::common_command", COMMAND),
    ("lib::switch_off_hooks", COMMAND),
    ("lib::bare_command", COMMAND),
    ("lib::Git::ssh_push", COMMAND),
    ("lib::Git::source_fetch", COMMAND),
    ("lib::source_ssh_command", COMMAND),
    ("lib::user_config_command", COMMAND),
    ("lib::network_command", COMMAND),
    (
        "lib::network_hooks_path",
        Not("the hooks folder a network command names"),
    ),
    ("lib::Git::own_config_only", COMMAND),
    ("lib::Git::arg", COMMAND),
    ("lib::Git::args", COMMAND),
    ("lib::Git::env", COMMAND),
    ("lib::Git::env_remove", COMMAND),
    ("lib::Git::run", COMMAND),
    ("lib::blob_id", Parity),
    ("lib::git_runs", CACHE),
    ("lib::read_small", Not("a bounded file read")),
    ("lib::read_capped", Not("a bounded file read")),
    (
        "lib::check_worktree",
        Not("mdkg's worktree trust check; its discovery is common_dir's and toplevel's parity"),
    ),
    (
        "lib::check_worktree_with_trust",
        Not("mdkg's worktree trust check; its discovery is common_dir's and toplevel's parity"),
    ),
    (
        "lib::ObjectReader::open",
        Not("the reader's constructor, probed through info, contents and tree"),
    ),
    (
        "lib::ObjectReader::in_process",
        Not("the reader's backend, probed through info, contents and tree"),
    ),
    ("lib::ObjectReader::info", Parity),
    ("lib::ObjectReader::contents", Parity),
    ("lib::ObjectReader::tree", Parity),
    ("lib::main_ref", Parity),
    ("lib::main_ref_named", Parity),
    ("lib::configured_main_ref", Parity),
    ("lib::code_main_ref", Parity),
    ("lib::lease_scope", Parity),
    ("lib::own_config_value", Parity),
    ("lib::own_config_values", Parity),
    ("lib::worktree_config_value", Parity),
    ("lib::own_config_keys", Parity),
    ("lib::require_files_ref_storage", Parity),
    ("lib::parse_config_snapshot", Parity),
    ("lib::ready_to_write", Not("mdkg's write precondition")),
    ("lib::common_dir", Parity),
    ("lib::toplevel", Parity),
    ("lib::worktrees", Parity),
    ("lib::local_offset_minutes", Runs("runs git var")),
    ("lib::has_ref", Parity),
    ("lib::cached_ref", CACHE),
    (
        "merge::driver_command",
        Not("a merge driver's command line"),
    ),
    (
        "merge::node",
        Not("mdkg's own node-file merge driver, which git runs; it answers no git command"),
    ),
    ("plumbing::answers", CACHE),
    ("plumbing::answer", Parity),
    ("plumbing::commit_tree", Parity),
    ("plumbing::update_ref", Parity),
    ("plumbing::checked_out_branches", Parity),
    (
        "probe::probe_graph_ref",
        Runs("plain git, by design, after a refused open"),
    ),
    ("refs::check_ref_format", Parity),
    ("refs::rev_verify", Parity),
    ("refs::symbolic_ref", Parity),
    ("refs::ref_exists", Parity),
    ("refs::tree_entry_kind", Parity),
    ("refs::subtree", Parity),
    ("refs::tree_files", Parity),
    (
        "refs::no_commits",
        Runs("runs git for-each-ref and rev-parse"),
    ),
    ("refs::commit_of", Parity),
    ("refs::head", Parity),
    (
        "refs::is_reftable_git_dir",
        Not("checks for a reftable directory under a git dir or its commondir"),
    ),
    (
        "refs::list_refs_with_prefix",
        Not("lists ref/oid pairs by prefix via plumbing::answer with common_command fallback"),
    ),
    (
        "refs::ref_direct_oid",
        Not("reads a direct ref OID refusing symbolic refs via plumbing::ref_is"),
    ),
    (
        "refs::ref_name_conflicts",
        Not(
            "checks loose, packed and reftable D/F namespace conflicts via plumbing::name_conflicts",
        ),
    ),
    (
        "refs::set_symbolic_ref_cas",
        Not("lockfile-based expected-target CAS on symbolic HEAD; refuses reftable"),
    ),
    (
        "refs::sync_ref_parent_dir",
        Not("fsyncs parent ref directories on disk; no git command"),
    ),
    (
        "refs::update_ref_no_deref",
        Not("no-deref CAS ref update/delete via plumbing::update_ref with parent-dir sync"),
    ),
    ("source::SourceRepo::of_checkout", Not("a constructor")),
    ("source::SourceRepo::at_checkout_root", Not("a constructor")),
    ("source::SourceRepo::open", Not("a constructor")),
    ("source::SourceRepo::confined", Not("a constructor")),
    ("source::SourceRepo::top", Not("an accessor")),
    (
        "source::SourceRepo::index_regular_files",
        Not("covered by mdkg's script-files guard fixtures using a staged index"),
    ),
    (
        "source::IndexedFile::starts_with",
        Not("covered by mdkg's script-files fixtures with loose and packed blobs"),
    ),
    ("source::SourceRepo::common_dir", Not("an accessor")),
    ("source::SourceRepo::object_format", Parity),
    ("source::SourceRepo::head_commit", Parity),
    ("source::SourceRepo::resolve_commit", Parity),
    ("source::SourceRepo::commit_message", Parity),
    ("source::SourceRepo::range_messages", Parity),
    ("source::SourceRepo::read", Parity),
    ("source::SourceRepo::read_regular_file", Parity),
    ("source::ensure_bare", Parity),
    ("source::Transports::of_names", Not("transport names")),
    ("source::Transports::names", Not("transport names")),
    ("source::Transports::of_url", Not("transport names")),
    ("source::Transports::allows", Not("transport names")),
    (
        "source::borrow_objects",
        Not("object store alternates, file writes"),
    ),
    ("source::adopt_objects", Not("object store files")),
    (
        "source::ls_remote_commit",
        Not("parses git ls-remote's output"),
    ),
    ("source::last_words", Not("formats git's standard error")),
    ("source::SourceRepo::ref_commit", Parity),
    ("source::SourceRepo::drop_ref", Parity),
    ("source::SourceRepo::pin", Parity),
    ("source::SourceRepo::commits_with_prefix", Parity),
    ("source::SourceRepo::literal_ref", Parity),
    ("source::SourceRepo::commit_of_full", Parity),
    ("source::SourceRepo::own_commits", Parity),
    ("source::SourceRepo::code_main_ref", Parity),
    ("source::SourceRepo::in_history_of", Parity),
    ("source::SourceRepo::has_commit", Parity),
    ("source::SourceRepo::versions", Parity),
    ("source::unified_diff", Not("a text diff")),
    (
        "status::DiffIndex::copy_from",
        Not("copies the active index into a private directory"),
    ),
    ("status::DiffIndex::path", Not("the private index path")),
    (
        "status::DiffIndex::run",
        Runs("runs git diff with a private index"),
    ),
    ("status::tracked", Parity),
    // Its rows were recorded as `status::unlisted`, the loop it replaced,
    // which asked git the same question (worktree.rs `walked`).
    ("status::walk::walk", Parity),
    (
        "status::walk::changes",
        Not("composes status::tracked and status::walk::walk, each with its parity rows"),
    ),
    (
        "status::walk::changes_left",
        Not("status::walk::changes over a caller's scope, with the budget it left"),
    ),
    (
        "status::walk::everywhere",
        Not("the scope that places every path under it"),
    ),
    (
        "status::walk::walk_tree_from",
        Not("walks a whole tree, which has no index and no ignore rules: no git command"),
    ),
    (
        "status::walk::open_dir_at",
        Not(
            "steps component-by-component into a relative subfolder from a held folder, never through a link",
        ),
    ),
    ("status::walk::visit_names", Not("lists child names")),
    (
        "status::walk::open_tree",
        Not("opens a whole tree's top folder, never through a link"),
    ),
    (
        "status::walk::open_file",
        Not("opens a regular file from a held folder, checked against its stat"),
    ),
    (
        "status::walk::read_link_at",
        Not("reads a link's own text from a held folder, bounded"),
    ),
    (
        "status::walk::Entry::open_leaf",
        Not("opens a file the walk listed, from its held folder"),
    ),
    (
        "status::walk::Entry::read_link",
        Not("reads a link the walk listed, from its held folder"),
    ),
    (
        "status::walk::Entry::holds",
        Not("looks for a path under a folder the walk listed"),
    ),
    // Its own fixtures cover this read contract (status/committed/tests.rs).
    (
        "status::committed::verify",
        Not("proves a worktree is exactly HEAD, refusing what only git can read"),
    ),
    // Its fixtures hold the list `git ls-files --cached --others
    // --exclude-standard` gave once (status/working/tests.rs).
    (
        "status::working::files",
        Not("the credential gate's strict file list, refusing what only git can read"),
    ),
    ("config::own_entries", Parity),
    ("config::write::set", Parity),
    ("config::write::unset", Parity),
    ("config::write::unset_all", Parity),
    ("config::write::check_set", Parity),
    (
        "config::write::set_batch_cas",
        Not("atomic multi-key expected-value CAS batch over config::write::set's parser/editor"),
    ),
    ("config_files::EnvOverlay::set", OVERLAY),
    ("config_files::EnvOverlay::remove", OVERLAY),
    (
        "config_files::EnvOverlay::without_system_config_override",
        OVERLAY,
    ),
    ("config_files::EnvOverlay::apply", COMMAND),
    ("discover::with_include_home", SCOPE),
    ("discover::worktree_in_common", Parity),
    ("history::ancestor_args", Not("a git argument list")),
    ("history::ancestor_status", Not("an exit code's reading")),
    ("history::is_ancestor_of", Parity),
    ("history::is_ancestor_in_common", Parity),
    (
        "hooks::ConfigDeps::unchanged",
        Not("a kept read's file stamps"),
    ),
    (
        "hooks::hook_names",
        Not("parses a config listing git printed"),
    ),
    (
        "hooks::read_with_deps",
        Runs("git config listings of the files a read depends on"),
    ),
    // A new repository written from bytes the caller read (xtask's
    // `check --ci-env`). Its commit is pinned to the one git wrote for the
    // same tree, and git's own fsck and status accept the result
    // (commit/fresh/tests.rs).
    (
        "commit::fresh::init",
        Not("claims .git through the caller's held folder and writes git init's layout"),
    ),
    (
        "commit::fresh::Fresh::git_stat",
        Not("the claimed folder's fstat"),
    ),
    (
        "commit::fresh::git_protected",
        Not(
            "git's .git name protections (fsck hasDotgit), held to git's verdicts in commit/fresh/tests.rs",
        ),
    ),
    (
        "commit::fresh::Fresh::first_ignored",
        Not("matches paths against given .gitignore bytes alone, which no git command reads"),
    ),
    (
        "commit::fresh::Fresh::add",
        Not("writes bytes the caller read as a blob and stages them"),
    ),
    (
        "commit::fresh::Fresh::commit",
        Not("writes the staged trees, index, commit and branch of a new repository"),
    ),
    (
        "commit::fresh::Fresh::remove",
        Not("removes the .git it made, by identity"),
    ),
    ("plumbing::commit_head", Parity),
    ("plumbing::prepared_commit_ident", Parity),
    ("plumbing::rebuild_prepared_commit", Parity),
    ("tracking::branch_tracked_in_process", Parity),
    ("plumbing::ident::Stamp::now", Parity),
    ("plumbing::ident::configured", Parity),
    (
        "plumbing::ident::caller_config_path",
        Not(
            "joins a relative config path to the caller's worktree top, which no git command prints",
        ),
    ),
    (
        "plumbing::ident::Stamp::render",
        Not("formats a date as git prints it"),
    ),
    (
        "tracking::branch_tracked",
        Runs("one git config listing, kept per config stamp"),
    ),
];

/// A block the scan is in: an inline module, an `impl` (its type, `None`
/// for a trait impl), a public trait, or a test module it skips.
enum Scope {
    Mod(String),
    Impl(Option<String>),
    Trait(String),
    Test,
}

/// `mod <name> {` (any visibility), as a block opener.
fn inline_mod(trimmed: &str) -> Option<String> {
    let rest = trimmed
        .strip_prefix("pub ")
        .or_else(|| {
            trimmed
                .strip_prefix("pub(")
                .and_then(|r| r.split_once(") ").map(|(_, r)| r))
        })
        .unwrap_or(trimmed);
    let name = rest.strip_prefix("mod ")?.strip_suffix(" {")?;
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        .then(|| name.to_owned())
}

/// The name of a function, after its visibility has been checked.
fn fn_name(mut rest: &str) -> Option<String> {
    loop {
        if let Some(r) = rest
            .strip_prefix("const ")
            .or_else(|| rest.strip_prefix("async "))
            .or_else(|| rest.strip_prefix("unsafe "))
        {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("extern \"") {
            rest = r.split_once("\" ")?.1;
        } else if let Some(r) = rest.strip_prefix("extern ") {
            rest = r;
        } else {
            break;
        }
    }
    identifier(rest.strip_prefix("fn ")?)
}

fn identifier(rest: &str) -> Option<String> {
    let name = rest.strip_prefix("r#").unwrap_or(rest);
    // The files are Rust source. Whitespace and ASCII punctuation other
    // than underscore delimit identifiers, including Unicode names.
    let end = name
        .find(|c: char| c.is_whitespace() || (c.is_ascii_punctuation() && c != '_'))
        .unwrap_or(name.len());
    (end > 0).then(|| rest[..rest.len() - name.len() + end].to_owned())
}

/// The public functions declared in one source file's text, `stem` being
/// its path under `src` without `.rs`, `::`-separated: each keyed by the
/// inline modules and the `impl` type or public trait it's in. Blocks are
/// told apart by indentation, as rustfmt writes them.
pub fn scan(stem: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut scopes: Vec<(usize, Scope)> = Vec::new();
    // An impl or trait whose opening brace follows a where clause.
    let mut pending: Option<(usize, Scope)> = None;
    let mut prev = "";
    for line in text.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if matches!(trimmed, "}" | "};") && scopes.last().is_some_and(|(at, _)| *at == indent) {
            scopes.pop();
            prev = line;
            continue;
        }
        if scopes.iter().any(|(_, s)| matches!(s, Scope::Test)) {
            prev = line;
            continue;
        }
        if let Some((at, scope)) = pending.take() {
            // The `where` clause ends at the line opening the block.
            if trimmed.ends_with('{') {
                scopes.push((at, scope));
            } else if !trimmed.ends_with(';') {
                pending = Some((at, scope));
            }
        } else if let Some(name) = inline_mod(trimmed) {
            let scope = if prev.trim() == "#[cfg(test)]" {
                Scope::Test
            } else {
                Scope::Mod(name)
            };
            scopes.push((indent, scope));
        } else if let Some(scope) = associated_scope(trimmed) {
            if trimmed.ends_with('{') {
                scopes.push((indent, scope));
            } else if !trimmed.ends_with('}') && !trimmed.ends_with(';') {
                pending = Some((indent, scope));
            }
        } else if let Some(name) = if let Some((at, Scope::Trait(_))) = scopes.last() {
            // Trait methods are implicitly public. A local function in
            // a default body is indented farther than the method.
            (indent == at + 4).then(|| fn_name(trimmed)).flatten()
        } else {
            trimmed.strip_prefix("pub ").and_then(fn_name)
        } {
            let mut key = stem.to_owned();
            for (_, scope) in &scopes {
                match scope {
                    Scope::Mod(n) | Scope::Impl(Some(n)) | Scope::Trait(n) => {
                        key = format!("{key}::{n}");
                    }
                    Scope::Impl(None) | Scope::Test => {}
                }
            }
            found.push(format!("{key}::{name}"));
        }
        prev = line;
    }
    found
}

fn associated_scope(trimmed: &str) -> Option<Scope> {
    if let Some(rest) = trimmed.strip_prefix("impl")
        && rest.starts_with([' ', '<'])
    {
        return Some(Scope::Impl(impl_type(rest)));
    }
    let rest = trimmed.strip_prefix("pub ")?;
    let rest = rest
        .strip_prefix("unsafe ")
        .or_else(|| rest.strip_prefix("auto "))
        .unwrap_or(rest);
    identifier(rest.strip_prefix("trait ")?).map(Scope::Trait)
}

/// The type an inherent `impl` line names; `None` for a trait impl.
fn impl_type(rest: &str) -> Option<String> {
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix('<') {
        Some(generic) => generic.split_once('>')?.1.trim_start(),
        None => rest,
    };
    if rest.contains(" for ") {
        return None;
    }
    identifier(rest)
}

/// Every public function in mdkg-git's source.
pub fn scanned() -> BTreeSet<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeSet::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)
            .expect("mdkg-git's source")
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            // A `#[cfg(test)] mod tests;` file.
            if path.extension().is_none_or(|e| e != "rs")
                || path.file_name() == Some("tests.rs".as_ref())
            {
                continue;
            }
            let rel = path.strip_prefix(&src).expect("under src");
            let stem = rel.with_extension("").to_string_lossy().replace('/', "::");
            let text = std::fs::read_to_string(&path).expect("a source file");
            found.extend(scan(&stem, &text));
        }
    }
    found
}

/// What's wrong with `registry` against the `scanned` functions and the
/// parity tests' `claims`.
pub fn problems(
    scanned: &BTreeSet<String>,
    registry: &[(&str, Kind)],
    claims: &[&[&'static str]],
) -> Vec<String> {
    let mut problems = Vec::new();
    let listed: BTreeSet<&str> = registry.iter().map(|(n, _)| *n).collect();
    for name in scanned {
        if !listed.contains(name.as_str()) {
            problems.push(format!(
                "{name}: a public function with no registry row: add one, and a parity case \
                 if it answers a git command"
            ));
        }
    }
    for (name, _) in registry {
        if !scanned.contains(*name) {
            problems.push(format!("{name}: a registry row for no public function"));
        }
    }
    let claimed: BTreeSet<&str> = claims.iter().flat_map(|c| c.iter().copied()).collect();
    for (name, kind) in registry {
        match (kind, claimed.contains(name)) {
            (Parity, false) => {
                problems.push(format!("{name}: Parity, but no parity test claims it"))
            }
            (Parity, true) | (_, false) => {}
            (_, true) => problems.push(format!("{name}: claimed by a parity test, but not Parity")),
        }
    }
    for name in &claimed {
        if !listed.contains(name) {
            problems.push(format!("{name}: claimed, but not in the registry"));
        }
    }
    problems
}

pub fn check(claims: &[&[&'static str]]) {
    let scanned = scanned();
    assert!(
        scanned.len() > 100,
        "the scan found only {} public functions",
        scanned.len()
    );
    let problems = problems(&scanned, REGISTRY, claims);
    assert!(problems.is_empty(), "registry:\n{}", problems.join("\n"));
}

/// The declarations a new function could take, planted as source; each
/// must be found, keyed by its inline module and `impl` type or trait,
/// and fail the list check. A dropped claim fails it too.
const PLANTED: &str = "pub const fn planted_const() {}
pub async fn planted_async() {}
pub unsafe fn planted_unsafe() {}
pub extern \"C\" fn planted_extern() {}
pub(crate) fn hidden() {}
pub(super) fn hidden_too() {}
pub(in super::refs) fn hidden_three() {}
impl Eq for Thing {}
pub fn after_an_empty_impl() {}
mod inner {
    pub fn main_ref() {}
    impl Thing {
        pub fn method(&self) {}
    }
    pub unsafe trait Public<T>
    where
        T: Clone,
    {
        fn required(&self);
        fn état(&self);
        fn r#ref(&self);
        fn r#type(&self);
        unsafe extern \"C\" fn provided(&self) {
            fn local() {}
        }
    }
    pub(crate) trait CrateOnly {
        fn not_public(&self);
    }
    trait Private {
        fn also_not_public(&self);
    }
}
impl<T> Generic<T>
where
    T: Clone,
{
    pub fn wide(&self) {}
}
impl std::fmt::Debug for Thing {
    fn fmt(&self) {}
}
#[cfg(test)]
mod tests {
    pub fn not_scanned() {}
}
pub fn after_tests() {}
";

pub fn planted_fails(claims: &[&[&'static str]]) {
    let planted = scan("lib", PLANTED);
    assert_eq!(
        planted,
        [
            "lib::planted_const",
            "lib::planted_async",
            "lib::planted_unsafe",
            "lib::planted_extern",
            "lib::after_an_empty_impl",
            "lib::inner::main_ref",
            "lib::inner::Thing::method",
            "lib::inner::Public::required",
            "lib::inner::Public::état",
            "lib::inner::Public::r#ref",
            "lib::inner::Public::r#type",
            "lib::inner::Public::provided",
            "lib::Generic::wide",
            "lib::after_tests",
        ]
    );
    let mut scanned = scanned();
    let n = planted.len();
    scanned.extend(planted);
    let problems = problems(&scanned, REGISTRY, claims);
    assert_eq!(problems.len(), n, "{problems:?}");
    let unclaimed: Vec<&[&'static str]> = claims[1..].to_vec();
    assert!(
        !self::problems(&self::scanned(), REGISTRY, &unclaimed).is_empty(),
        "dropping a parity test's claims must fail the list check"
    );
}
