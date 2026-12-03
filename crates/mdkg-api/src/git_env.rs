//! Git history reads from the repository's common directory. A [`GitEnv`]
//! answers the git half of the entries [`Env`] (A27 rules 5 and 8); a
//! review round a send opens ([`SendRound`]) reads only that half.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::entries::{self, EntryError, Env};
use mdkg_coord_sqlite::{git, ledger::NodeLink};
use mdkg_format::Code;
use mdkg_git::source::SourceRepo;
use mdkg_graph::GraphError;

use crate::entries::entry_failure;

pub use mdkg_git::history::{CommitMessage, Output as HistoryOutput, TreeEntry};
pub use mdkg_graph::graphref::CommittedGraphConfig;
// The repository's reads made fresh at a request or turn boundary, so an
// interface (`serve`'s listener) reaches git's read cache only through the
// kernel (KERNELFIRST P2SERVE).
pub use mdkg_git::{fresh_reads, fresh_reads_count};
// The kernel's named-path commit, for a host's scoped commit (KCOMMITCAS,
// B0 §6): `commit_at` bound to an `ExpectedHead`, every named operation
// through the host's check, three outcomes by type, and `settle` for a
// commit that may have crashed. A host refuses `Stopped::Unsupported`
// and never hands the commit to a git child. `CommitIdent` is the
// committer a request names.
pub use mdkg_git::commit as named_commit;
pub use mdkg_git::plumbing::Ident as CommitIdent;

/// Read the commits reachable from `head` but outside `base`'s history,
/// in `git rev-list base..head` order. Each pair has the full commit ID
/// and the complete message as stored, including its original encoding.
///
/// `repo` names a worktree root or the Git common directory, which uses the
/// primary worktree's context. Each endpoint is a full object ID, a full ref
/// name or `HEAD` that resolves to a commit. Worktree-local refs resolve in the
/// named worktree. A missing endpoint or history the in-process reader cannot
/// read returns `history.unreadable`. This read never starts Git.
pub fn range_messages(
    repo: &Path,
    base: &str,
    head: &str,
) -> Result<Vec<CommitMessage>, GraphError> {
    let repo = repo
        .canonicalize()
        .and_then(|path| SourceRepo::open(&path))
        .map_err(|e| {
            GraphError::failure(
                Code::HistoryUnreadable,
                format!("can't open repository {}: {e}", repo.display()),
            )
        })?;
    repo.range_messages(base, head)
        .map_err(|e| GraphError::failure(Code::HistoryUnreadable, e.to_string()))?
        .ok_or_else(|| {
            GraphError::failure(
                Code::HistoryUnreadable,
                format!(
                    "can't read range {base:?}..{head:?} in-process: \
                     an endpoint doesn't name a commit or the repository's history is unsupported"
                ),
            )
        })
}

/// The distinct lowercase node UUIDs named by a commit's `Task:` trailers,
/// parsed with the mdkg ledger's rules.
pub fn task_trailers(message: &[u8]) -> BTreeSet<String> {
    mdkg_coord_sqlite::ledger::commit_lines(message).tasks
}

// Strict reads (STRICTGITREADS): each is read in this process through the
// kernel's gix reads and never starts git. Where those reads can't answer
// as git would (refs kept in a reftable; grafts or replace refs, for
// ancestry; a folder that isn't a worktree's top, a git folder or a bare
// repository), the read refuses with `history.unreadable` instead. `repo`
// names a worktree's top (a linked worktree's included) or a git folder,
// as for [`range_messages`], and refs are read in its context: a linked
// worktree's own refs (`HEAD`, `refs/worktree/...`, `refs/bisect/...`,
// `refs/rewritten/...`) are that worktree's, every other ref the common
// folder's, as git reads them.

/// The commits whose full ids start with `prefix` (4 to 64 hex digits, in
/// either case), each a commit or a tag that peels to one, sorted, as `git
/// rev-parse --disambiguate=<prefix>` and a `^{commit}` of each list them:
/// one is the prefix resolved, several an ambiguous prefix, none an
/// unknown one. Object ids only, never a ref, so a branch named like the
/// prefix (`deadbeef`) never stands in for a commit. A shallow or grafted
/// clone is read too. A prefix of another shape is a usage error.
pub fn commits_with_prefix(repo: &Path, prefix: &str) -> Result<Vec<String>, GraphError> {
    if !(4..=64).contains(&prefix.len()) || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a commit prefix is 4 to 64 hex digits",
        ));
    }
    strict_repo(repo)?
        .commits_with_prefix(&prefix.to_ascii_lowercase())
        .map_err(|e| unreadable(e.to_string()))?
        .ok_or_else(|| unreadable("a prefix under 4 digits"))
}

/// The commit the full ref `full` names, peeled from a tag, as `git
/// rev-parse --verify --quiet <full>^{commit}` answers it, with the name
/// taken literally: any name git's ref rules allow, `@` and braces
/// included (`refs/heads/feature/attached@review`,
/// `refs/heads/release{stable}`), and never a revision expression or
/// another ref a shorter rule would match. `None` when no ref has the
/// name or it names no commit. A name that isn't a full ref git's rules
/// allow is a usage error.
pub fn ref_commit(repo: &Path, full: &str) -> Result<Option<String>, GraphError> {
    use mdkg_git::history::RefCommit;
    if !literal_ref(full) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a ref is a full ref name (refs/...) git's ref rules allow",
        ));
    }
    match strict_repo(repo)?
        .literal_ref(full)
        .map_err(|e| unreadable(e.to_string()))?
    {
        RefCommit::Commit(id) => Ok(Some(id)),
        RefCommit::Absent | RefCommit::NotACommit => Ok(None),
    }
}

/// Whether `ancestor` is `descendant` or in its history, as `git
/// merge-base --is-ancestor` answers. Each is a full commit id (40 or 64
/// hex digits) or a full ref name taken literally, as [`ref_commit`]
/// takes it, and must name a commit (`history.unknown_commit`). A
/// shallow clone is read as git reads it, each commit on its boundary
/// without parents; grafts or replace refs refuse.
pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool, GraphError> {
    let opened = strict_repo(repo)?;
    let ancestor = full_commit(&opened, ancestor)?;
    let descendant = full_commit(&opened, descendant)?;
    reachable_from_any(&opened, &ancestor, &[descendant])
}

/// Exact ancestry for resolved commit ids, independent of their commit times.
fn reachable_from_any(
    repo: &SourceRepo,
    commit: &str,
    tips: &[String],
) -> Result<bool, GraphError> {
    for tip in tips {
        let found = repo
            .in_history_of(&[commit], tip)
            .map_err(|e| unreadable(e.to_string()))?
            .ok_or_else(|| {
                unreadable("git reads this repository's history otherwise (grafts or replace refs)")
            })?;
        if found.first() == Some(&true) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The commit `name` (a full commit id or a full ref) names, as a full id.
fn full_commit(opened: &SourceRepo, name: &str) -> Result<String, GraphError> {
    let hex = matches!(name.len(), 40 | 64) && name.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex && !literal_ref(name) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a commit is named by its full id (40 or 64 hex digits) or a full ref name",
        ));
    }
    let name = if hex {
        name.to_ascii_lowercase()
    } else {
        name.to_string()
    };
    match opened
        .commit_of_full(&name)
        .map_err(|e| unreadable(e.to_string()))?
    {
        Some(Some(id)) => Ok(id),
        // `None`: an id of the other hash's length, which names nothing here.
        Some(None) | None => Err(GraphError::not_found(
            Code::HistoryUnknownCommit,
            format!("{name} names no commit in this repository"),
        )),
    }
}

/// [`GitEnv::commits_with_prefix`] in the repository whose common folder
/// is `common`, for a prefix already checked to be 4 to 64 hex digits:
/// object ids, which every worktree shares.
fn prefix_commits(common: &Path, prefix: &str) -> Result<Vec<String>, GraphError> {
    mdkg_git::history::commits_with_prefix(common, &prefix.to_ascii_lowercase())
        .map_err(|e| unreadable(e.to_string()))?
        .ok_or_else(|| unreadable("the repository keeps its refs in a reftable"))
}

/// The repository `repo` names (a worktree's top, a linked worktree's
/// included, or a git folder), opened in-process in that folder's ref
/// context ([`SourceRepo::open`]: no discovery beyond the folder named, no
/// git started). A folder that's none of these, or refs kept in a
/// reftable, refuse.
fn strict_repo(repo: &Path) -> Result<SourceRepo, GraphError> {
    repo.canonicalize()
        .and_then(|path| SourceRepo::open(&path))
        .map_err(|e| unreadable(format!("can't open repository {}: {e}", repo.display())))
}

/// A strict read's refusal: `history.unreadable`, with no git started.
fn unreadable(why: impl std::fmt::Display) -> GraphError {
    GraphError::failure(
        Code::HistoryUnreadable,
        format!("{why}: not read in-process, and no git is started"),
    )
}

/// How many commits back from `--at` the final round's heads are looked
/// for: the walk limit's size.
pub const HISTORY_LIMIT: usize = 10_000;

/// The git half of the entries [`Env`]: the repository's common
/// directory and the worktree top it was found from, with the answers it
/// has read.
pub struct GitEnv {
    common: PathBuf,
    top: PathBuf,
    /// Git answers read through this env, by their immutable inputs.
    memo: GitMemo,
    /// The pinned graph commit graph ranges are judged against
    /// ([`GitEnv::with_graph`]): `None` until read, then the commit, or
    /// none when the clone records no graph.
    graph_tip: Option<Option<String>>,
    /// The graph's routing mailboxes, from its committed config
    /// ([`GitEnv::with_routing`]): what a review round records when it
    /// opens ([`Env::routing_mailboxes`]).
    routing: Vec<String>,
    /// The graph's review round cap, from its committed config
    /// ([`GitEnv::with_round_cap`], [`Env::round_cap`]).
    round_cap: usize,
}

impl std::fmt::Debug for GitEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitEnv")
            .field("common", &self.common)
            .finish_non_exhaustive()
    }
}

impl GitEnv {
    fn verification_read<T>(
        &self,
        read: impl FnOnce(&mdkg_git::history::VerificationHistory) -> std::io::Result<T>,
    ) -> Option<T> {
        let repo = self
            .memo
            .verification
            .get_or_init(|| mdkg_git::history::VerificationHistory::open(&self.common).ok());
        repo.as_ref().and_then(|repo| read(repo).ok())
    }

    fn read_range(
        &self,
        base: &str,
        head: &str,
        walk: RangeWalk,
    ) -> Result<Option<entries::RangeCommits>, EntryError> {
        self.memo.ranges.read(
            full_ids(&[base, head]).then(|| (base.to_string(), head.to_string(), walk)),
            || {
                if walk == RangeWalk::Verification {
                    return Ok(self.verification_read(|repo| repo.range(base, head)));
                }
                let range = format!("{base}..{head}");
                let mut args = vec!["rev-list"];
                if walk != RangeWalk::All {
                    args.push("--first-parent");
                }
                args.extend(["--parents", "--end-of-options", &range]);
                let Some(listed) = git_read(&self.common, &args)? else {
                    return Ok(None);
                };
                Ok(Some(
                    String::from_utf8_lossy(&listed)
                        .lines()
                        .filter(|l| !l.is_empty())
                        .map(|l| {
                            let mut ids = l.split(' ').map(str::to_string);
                            let c = ids.next().unwrap_or_default();
                            (c, ids.collect())
                        })
                        .collect(),
                ))
            },
        )
    }

    /// The env of the repository whose worktree top is `top`.
    pub fn new(top: &Path) -> Result<Self, GraphError> {
        let common = git::common_dir(top).map_err(|e| {
            GraphError::failure(
                Code::EntryGit,
                format!("can't find the git common dir: {e}"),
            )
        })?;
        Ok(Self {
            common,
            top: top.to_path_buf(),
            memo: GitMemo::default(),
            graph_tip: None,
            routing: Vec::new(),
            round_cap: entries::DEFAULT_ROUND_CAP,
        })
    }

    /// This env, answering [`Env::round_cap`] with `cap`: the committed
    /// config's, which the caller read ([`crate::mail::round_cap`]).
    pub fn with_round_cap(mut self, cap: usize) -> Self {
        self.round_cap = cap;
        self
    }

    /// This env, answering [`Env::routing_mailboxes`] with `routing`: the
    /// committed config's designation, which the caller read
    /// ([`crate::mail::routing_mailboxes`]).
    pub fn with_routing(mut self, routing: Vec<String>) -> Self {
        self.routing = routing;
        self
    }

    /// This env, with the pinned graph commit of the graph rooted at
    /// `prefix` read once, so [`Env::graph_range`] answers.
    pub fn with_graph(mut self, prefix: &str) -> Result<Self, EntryError> {
        self.graph_tip = Some(graph_commit(&self.top, prefix).map_err(git_error)?);
        Ok(self)
    }

    /// The repository's common directory.
    pub fn common(&self) -> &Path {
        &self.common
    }

    /// The commits whose ids start with `prefix` (4 to 64 hex digits, in
    /// either case), each a commit or a tag that peels to one, in id
    /// order, as `git rev-parse --disambiguate=<prefix>` and a `^{commit}`
    /// of each list them. Object ids only, never refs: a branch or tag
    /// named like a hex prefix (`deadbeef`) is no id, so anything else
    /// names no commit. Read in-process ([`commits_with_prefix`]), a
    /// shallow or grafted clone included; refs kept in a reftable refuse
    /// (`history.unreadable`), and no git is started.
    pub fn commits_with_prefix(&self, prefix: &str) -> Result<Vec<String>, EntryError> {
        let hex = (4..=64).contains(&prefix.len()) && prefix.bytes().all(|b| b.is_ascii_hexdigit());
        if !hex {
            return Ok(Vec::new());
        }
        prefix_commits(&self.common, prefix).map_err(git_error)
    }

    /// The one commit whose id starts with `prefix`, as
    /// [`GitEnv::commits_with_prefix`] finds it; `None` when the prefix
    /// names no commit, or several (Terra's re-review of 070dc919..0bf4a12a,
    /// finding 5: an ambiguous prefix is never guessed).
    pub fn commit_with_prefix(&self, prefix: &str) -> Result<Option<String>, EntryError> {
        let mut found = self.commits_with_prefix(prefix)?;
        Ok(match found.len() {
            1 => found.pop(),
            _ => None,
        })
    }

    /// Where `f` enters `at`'s first-parent line: the line's oldest commit
    /// that holds `f`, with its parents (`[c, first, others...]`), from
    /// one `rev-list --first-parent --parents` bounded like the walk and a
    /// binary search (the line holds `f` from `at` back to that commit,
    /// and never again further back). `c` is `f` itself when `f` is on
    /// the line; otherwise its first parent lacks `f`, and another parent
    /// brought it in. `None` when `at` doesn't hold `f`, or the bound cut
    /// the line before `f` left it.
    pub fn entry_point(&self, f: &str, at: &str) -> Result<Option<Vec<String>>, EntryError> {
        let limit = format!("--max-count={HISTORY_LIMIT}");
        let listed = git_read(
            &self.common,
            &[
                "rev-list",
                "--first-parent",
                "--parents",
                &limit,
                "--end-of-options",
                at,
            ],
        )?
        .ok_or_else(|| git_error(format!("can't list {at}'s first-parent line")))?;
        let text = String::from_utf8_lossy(&listed);
        let rows: Vec<Vec<String>> = text
            .lines()
            .map(|l| l.split(' ').map(str::to_string).collect::<Vec<_>>())
            .filter(|r| !r.is_empty() && !r[0].is_empty())
            .collect();
        if let Some(r) = rows.iter().find(|r| r[0] == f) {
            return Ok(Some(r.clone()));
        }
        if rows.is_empty() || !self.contains(f, &rows[0][0])? {
            return Ok(None);
        }
        // rows[lo] holds `f`; rows[hi] doesn't, or is past the end.
        let (mut lo, mut hi) = (0, rows.len());
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if self.contains(f, &rows[mid][0])? {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        // The last row read still holding `f`: its first parent, unread
        // past the bound, may hold it too.
        if hi == rows.len() && rows.len() >= HISTORY_LIMIT {
            return Ok(None);
        }
        Ok(Some(rows[lo].clone()))
    }
}

/// Only the git half: no node resolves here, and no role is held, since
/// a round's anchoring reads neither.
impl Env for GitEnv {
    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        Err(EntryError::NodeNotFound(handle.into()))
    }

    fn routing_mailboxes(&self) -> Result<Vec<String>, EntryError> {
        Ok(self.routing.clone())
    }

    fn round_cap(&self) -> Result<usize, EntryError> {
        Ok(self.round_cap)
    }

    /// The range's trailers, in-process from stored messages, with no git
    /// started. Its `Fixes:` findings are those of all of `base..head`,
    /// each tied to its own commit's `Task:` node. Its `Task:` nodes are
    /// those the range's own commits name: the commits `head` has and none
    /// of `base`, main's tip and main's upstream has, so main's commits a
    /// lane merged in (and a stacked candidate's lower work) name nothing
    /// here; a node counts when every one of those ranges names it. A
    /// range the in-process reader declines (a repository git would read
    /// differently, an end that names no commit) names no node, and when
    /// it's `base..head`, no fix either; a failed read is an error.
    fn trailers(
        &self,
        base: &str,
        head: &str,
    ) -> Result<mdkg_coord_sqlite::ledger::Trailers, EntryError> {
        let read = |from: &str| {
            mdkg_git::history::range_messages(&self.common, from, head)
                .map(|found| found.map(|c| mdkg_coord_sqlite::ledger::trailers(&c)))
                .map_err(git_error)
        };
        let Some(mut out) = read(base)? else {
            return Ok(Default::default());
        };
        let mut tips = Vec::new();
        if let Ok(Some(found)) = self.main_tips() {
            tips = found;
        }
        for tip in &tips {
            match read(tip)? {
                Some(these) => {
                    out.tasks = out.tasks.intersection(&these.tasks).cloned().collect();
                }
                None => out.tasks.clear(),
            }
        }
        Ok(out)
    }

    /// In-process, with no merge driver or filter: no git starts.
    fn clean_remerge(&self, merge: &str, paths: &[String]) -> Result<bool, EntryError> {
        Ok(mdkg_git::history::clean_remerge(&self.common, merge, paths)
            .map_err(git_error)?
            .unwrap_or(false))
    }

    fn holds(&self, _actor: &str, _role: &str) -> bool {
        false
    }

    /// [`GitEnv::commit_with_prefix`], refusing a prefix that names no
    /// commit or several.
    fn commit(&self, sha: &str) -> Result<String, EntryError> {
        self.commit_with_prefix(sha)?
            .ok_or_else(|| EntryError::UnknownCommit(sha.into()))
    }

    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        self.memo.contains.read(
            full_ids(&[ancestor, head]).then(|| (ancestor.to_string(), head.to_string())),
            || {
                // Through `git_answer`, so the no-spawn scope names the
                // layout ([`in_process_only`]).
                let args = mdkg_git::history::ancestor_args(ancestor, head);
                let out = git_answer(&self.common, &args)?;
                mdkg_git::history::ancestor_status(Some(out.code))
                    .ok_or_else(|| git_error(format!("can't tell whether {ancestor} is in {head}")))
            },
        )
    }

    /// One in-process read ([`mdkg_git::history::in_history_of`]), with
    /// no git fallback: `None` where git reads the history otherwise or
    /// `head` names no commit here.
    fn contains_in_process(&self, ancestor: &str, head: &str) -> Result<Option<bool>, EntryError> {
        Ok(
            mdkg_git::history::in_history_of(&self.common, &[ancestor], head)
                .map_err(git_error)?
                .and_then(|found| found.first().copied()),
        )
    }

    /// One `rev-list` of `at`'s history, then one `merge-base
    /// --independent` over the heads it holds (Terra's code review #9504,
    /// major 5).
    fn latest_heads(&self, heads: &[String], at: &str) -> Result<Vec<String>, EntryError> {
        self.memo.heads.read(
            (full_ids(&[at]) && heads.iter().all(|h| full_ids(&[h])))
                .then(|| (heads.to_vec(), at.to_string())),
            || {
                let wanted: std::collections::BTreeSet<String> =
                    heads.iter().map(|h| h.to_ascii_lowercase()).collect();
                if wanted.is_empty() {
                    return Ok(Vec::new());
                }
                let at = object_at(&self.common, &format!("{at}^{{commit}}"))?
                    .ok_or_else(|| EntryError::UnknownCommit(at.into()))?;
                // `at` itself a head: every other head in its history is its
                // ancestor, so it alone is latest, with no history read (Terra's
                // #10220, major 6).
                if wanted.contains(&at) {
                    return Ok(vec![at]);
                }
                // Bounded like the walk (Opus #10156, 2): a head further back
                // than that from `at` is in no history here, so it ends no walk,
                // and the gate fails closed with the hint to review the gap.
                let limit = format!("--max-count={HISTORY_LIMIT}");
                let listed =
                    git_read(&self.common, &["rev-list", &limit, "--end-of-options", &at])?
                        .ok_or_else(|| git_error(format!("can't list {at}'s history")))?;
                let mut held: Vec<String> = Vec::new();
                let mut seen = std::collections::BTreeSet::new();
                for line in String::from_utf8_lossy(&listed).lines() {
                    if wanted.contains(line) && seen.insert(line) {
                        held.push(line.to_string());
                    }
                }
                if held.len() <= 1 {
                    return Ok(held);
                }
                let mut args = vec!["merge-base", "--independent"];
                args.extend(held.iter().map(String::as_str));
                let out = git_answer(&self.common, &args)?;
                if !out.success() {
                    return Err(git_error("can't order the review rounds' heads"));
                }
                Ok(String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect())
            },
        )
    }

    /// The main ref is [`anchoring_main_ref`]'s, from config only; never
    /// `$MDKG_MAIN_REF`, which the launcher exports into every agent's
    /// environment and which moves only `main_ref_base` (Opus's code
    /// review #6482, finding 1; graph.ref C4b).
    /// Whether a round's head is on a graph range (graph.ref, "Design
    /// nodes live on the graph ref": `base..sha` in the graph ref's
    /// history): in the pinned graph commit's history and in no main
    /// tip's. A commit main also holds is code history the graph shares,
    /// never a graph range. With no graph commit, nothing is; without
    /// [`GitEnv::with_graph`], this env can't say.
    fn graph_range(&self, head: &str) -> Result<bool, EntryError> {
        let Some(tip) = &self.graph_tip else {
            return Err(git_error(
                "the graph commit wasn't read, so a graph range can't be told",
            ));
        };
        let Some(tip) = tip else {
            return Ok(false);
        };
        if !self.contains(head, tip)? {
            return Ok(false);
        }
        for t in self.main_tips()?.unwrap_or_default() {
            if self.contains(head, &t)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        let Some(full) = anchoring_main_ref(&self.common)? else {
            return Ok(None);
        };
        // Only a proven absence is no main ref (the orchestrator on Terra's
        // #6919, call 4): `show-ref --verify` on the validated name says
        // absent; a ref that exists must then peel to a commit.
        let Some(tip) = existing_commit(&self.common, &full)? else {
            return Ok(None);
        };
        let mut tips = vec![tip];
        // Main's upstream from the repository's own config file only, never
        // `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM` or a worktree's config
        // (the orchestrator on Terra's #6919, call 3).
        // A remote-tracking main has no upstream of its own.
        if let Some(branch) = full.strip_prefix("refs/heads/")
            && let Some(upstream) = configured_upstream(&self.common, branch)?
            && let Some(up) = existing_commit(&self.common, &upstream)?
            && !tips.contains(&up)
        {
            tips.push(up);
        }
        Ok(Some(tips))
    }

    /// The anchoring main ref's reflog moves, newest first, bounded like
    /// the walk, read in-process only ([`mdkg_git::history::reflog_moves`]):
    /// one it can't read is `None`, never a git run (GATELINEAR F1).
    fn main_reflog(&self) -> Result<Option<entries::ReflogMoves>, EntryError> {
        let Some(full) = anchoring_main_ref(&self.common)? else {
            return Ok(None);
        };
        mdkg_git::history::reflog_moves(&self.common, &full, HISTORY_LIMIT).map_err(git_error)
    }

    /// `at`'s first-parent line read once, bounded like the walk: a commit
    /// further back is on no line here, so the gate reads every commit's
    /// paths, as before.
    fn on_first_parent_line(&self, c: &str, at: &str) -> Result<bool, EntryError> {
        let line = self
            .memo
            .lines
            .read(full_ids(&[at]).then(|| at.to_string()), || {
                let limit = format!("--max-count={HISTORY_LIMIT}");
                let listed = git_read(
                    &self.common,
                    &["rev-list", "--first-parent", &limit, "--end-of-options", at],
                )?
                .ok_or_else(|| git_error(format!("can't list {at}'s first-parent line")))?;
                Ok(std::rc::Rc::new(
                    String::from_utf8_lossy(&listed)
                        .lines()
                        .map(str::to_string)
                        .collect(),
                ))
            })?;
        Ok(line.contains(&c.to_ascii_lowercase()))
    }

    /// [`GitEnv::entry_point`]: the entry commit, its first parent and the
    /// first of its other parents that holds `f`.
    fn entry_merge(
        &self,
        f: &str,
        at: &str,
    ) -> Result<Option<(String, String, String)>, EntryError> {
        self.memo.entry_merge.read(
            full_ids(&[f, at]).then(|| (f.to_string(), at.to_string())),
            || {
                let f = f.to_ascii_lowercase();
                let Some(row) = self.entry_point(&f, at)? else {
                    return Ok(None);
                };
                if row[0] == f || row.len() < 3 {
                    return Ok(None);
                }
                for p in &row[2..] {
                    if self.contains(&f, p)? {
                        return Ok(Some((row[0].clone(), row[1].clone(), p.clone())));
                    }
                }
                Ok(None)
            },
        )
    }

    fn range_commits(
        &self,
        base: &str,
        head: &str,
        first_parent: bool,
    ) -> Result<Option<entries::RangeCommits>, EntryError> {
        let walk = if first_parent {
            RangeWalk::FirstParent
        } else {
            RangeWalk::All
        };
        self.read_range(base, head, walk)
    }

    fn verification_range(
        &self,
        base: &str,
        head: &str,
    ) -> Result<Option<entries::RangeCommits>, EntryError> {
        self.read_range(base, head, RangeWalk::Verification)
    }

    fn verification_contains(
        &self,
        ancestor: &str,
        head: &str,
    ) -> Result<Option<bool>, EntryError> {
        self.memo
            .verification_contains
            .read(Some((ancestor.to_owned(), head.to_owned())), || {
                Ok(self.verification_read(|repo| repo.contains(ancestor, head)))
            })
    }

    fn verification_paths(
        &self,
        parent: Option<&str>,
        commit: &str,
    ) -> Result<Option<BTreeSet<String>>, EntryError> {
        self.memo
            .verification_paths
            .read(Some((parent.map(str::to_owned), commit.to_owned())), || {
                Ok(self.verification_read(|repo| repo.paths(parent, commit)))
            })
    }

    fn verification_remerge(
        &self,
        commit: &str,
        paths: &[String],
    ) -> Result<Option<bool>, EntryError> {
        Ok(self.verification_read(|repo| repo.clean_remerge(commit, paths)))
    }

    /// One in-process `diff --name-only --no-renames` of the two trees.
    fn diff_paths(
        &self,
        a: &str,
        b: &str,
    ) -> Result<std::collections::BTreeSet<String>, EntryError> {
        self.memo.diffs.read(
            full_ids(&[a, b]).then(|| (a.to_string(), b.to_string())),
            || {
                nul_paths(git_read(
                    &self.common,
                    &[
                        "diff",
                        "--ignore-submodules=none",
                        "--name-only",
                        "--no-renames",
                        "-z",
                        a,
                        b,
                    ],
                )?)
            },
        )
    }

    fn commit_paths(
        &self,
        c: &str,
    ) -> Result<(std::collections::BTreeSet<String>, Option<String>), EntryError> {
        self.memo
            .commit_paths
            .read(full_ids(&[c]).then(|| c.to_string()), || {
                // Against its first parent only, as A27 rule 3 says: a merge's
                // other parents bring in paths it didn't change (Opus's code review
                // #6482, finding 2).
                let parent = object_at(&self.common, &format!("{c}^1"))?;
                let mut args = vec![
                    "diff-tree",
                    "--ignore-submodules=none",
                    "-r",
                    "--no-commit-id",
                    "--no-renames",
                    "--name-only",
                    "-z",
                ];
                let first;
                match &parent {
                    Some(p) => {
                        first = p.clone();
                        args.extend([first.as_str(), c]);
                    }
                    None => args.extend(["--root", c]),
                }
                let paths = nul_paths(git_read(&self.common, &args)?)?;
                Ok((paths, parent))
            })
    }

    /// Read strictly in-process (`rev-parse --verify --quiet <c>^{tree}`,
    /// [`read_in_process`]), never through the Git fallback: a commit
    /// that names no tree, or a repository the in-process reads don't
    /// support (shallow, grafted, reftable), is an error, and nothing is
    /// started (review 1's F1 on ENTRYREPOINT).
    fn commit_tree(&self, c: &str) -> Result<String, EntryError> {
        self.memo
            .trees
            .read(full_ids(&[c]).then(|| c.to_string()), || {
                let spec = format!("{c}^{{tree}}");
                match read_in_process(&self.common, &["rev-parse", "--verify", "--quiet", &spec]) {
                    StrictRead::Available(out) if out.code == 0 => {
                        let tree = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        if tree.is_empty() {
                            return Err(git_error(format!("git named no tree for {c}")));
                        }
                        Ok(tree)
                    }
                    StrictRead::Available(_) => Err(git_error(format!("{c} names no tree"))),
                    StrictRead::Unavailable(why) => Err(git_error(format!(
                        "the tree of {c} can't be read in-process, and no git is started: {why}"
                    ))),
                }
            })
    }

    fn tree_entry(&self, at: &str, path: &str) -> Result<Option<String>, EntryError> {
        self.memo.entries.read(
            full_ids(&[at]).then(|| (at.to_string(), path.to_string())),
            || {
                let out = git_read(
                    &self.common,
                    &[
                        "--literal-pathspecs",
                        "ls-tree",
                        "-z",
                        "--full-tree",
                        at,
                        "--",
                        path,
                    ],
                )?
                .ok_or_else(|| git_error(format!("can't read the tree of {at}")))?;
                // The whole record: mode, type, object id and the name git
                // returned, so a different name counts as a difference.
                Ok(out
                    .split(|b| *b == 0)
                    .find(|r| !r.is_empty())
                    .map(|r| String::from_utf8_lossy(r).into_owned()))
            },
        )
    }

    /// A blob's bytes from the common directory, capped before they're
    /// read; anything but a blob refuses.
    fn blob(&self, oid: &str) -> Result<Vec<u8>, EntryError> {
        self.memo
            .blobs
            .read(full_ids(&[oid]).then(|| oid.to_string()), || {
                const CAP: usize = 4 << 20;
                let kind = git_read(&self.common, &["cat-file", "-t", oid])?.unwrap_or_default();
                if String::from_utf8_lossy(&kind).trim() != "blob" {
                    return Err(git_error(format!("{oid} isn't a file")));
                }
                let size = git_read(&self.common, &["cat-file", "-s", oid])?
                    .and_then(|o| String::from_utf8_lossy(&o).trim().parse::<usize>().ok())
                    .ok_or_else(|| git_error(format!("can't read {oid}'s size")))?;
                if size > CAP {
                    return Err(git_error(format!("{oid} is too large to compare")));
                }
                git_read(&self.common, &["cat-file", "blob", oid])?
                    .ok_or_else(|| git_error(format!("can't read {oid}")))
            })
    }
}

/// The git answers a [`GitEnv`] has read, keyed by inputs git answers the
/// same whatever moves: full commit and object ids, and paths. `done`
/// evaluates the gate once at the commit it settles before the settling
/// transaction opens ([`Settling`]'s `warm`), and the evaluation inside
/// the transaction, which holds the coordinator's write lock while every
/// other writer waits on `BUSY_WAIT`, reads these answers instead of
/// spawning git again (Terra's code review #10357, minor 2). Only entries
/// read in the transaction can differ, so a miss there is rare. Refs (the
/// main ref, the graph ref) and abbreviated ids are never kept; neither
/// are errors.
/// A landing's entry commit, its first parent and the parent that
/// brought the commit in ([`Env::entry_merge`]).
type EntryMerge = (String, String, String);

/// Kept in the memo key so a subprocess answer cannot satisfy a verification.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum RangeWalk {
    All,
    FirstParent,
    Verification,
}

#[derive(Default)]
struct GitMemo {
    verification: std::cell::OnceCell<Option<mdkg_git::history::VerificationHistory>>,
    contains: Memo<(String, String), bool>,
    heads: Memo<(Vec<String>, String), Vec<String>>,
    lines: Memo<String, std::rc::Rc<std::collections::BTreeSet<String>>>,
    entry_merge: Memo<(String, String), Option<EntryMerge>>,
    verification_contains: Memo<(String, String), Option<bool>>,
    verification_paths: Memo<(Option<String>, String), Option<BTreeSet<String>>>,
    ranges: Memo<(String, String, RangeWalk), Option<entries::RangeCommits>>,
    diffs: Memo<(String, String), std::collections::BTreeSet<String>>,
    commit_paths: Memo<String, (std::collections::BTreeSet<String>, Option<String>)>,
    entries: Memo<(String, String), Option<String>>,
    trees: Memo<String, String>,
    blobs: Memo<String, Vec<u8>>,
}

struct Memo<K, V>(std::cell::RefCell<std::collections::HashMap<K, V>>);

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self(std::cell::RefCell::new(std::collections::HashMap::new()))
    }
}

impl<K: Eq + std::hash::Hash, V: Clone> Memo<K, V> {
    /// `key`'s answer, read once: `None` keeps nothing.
    fn read(
        &self,
        key: Option<K>,
        read: impl FnOnce() -> Result<V, EntryError>,
    ) -> Result<V, EntryError> {
        if let Some(k) = &key
            && let Some(v) = self.0.borrow().get(k)
        {
            return Ok(v.clone());
        }
        let v = read()?;
        if let Some(k) = key {
            self.0.borrow_mut().insert(k, v.clone());
        }
        Ok(v)
    }
}

/// Whether each of `ids` is a full commit or object id (40 or 64
/// lowercase hex digits), which no ref update can make name another.
fn full_ids(ids: &[&str]) -> bool {
    ids.iter().all(|id| {
        matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub fn git_error(e: impl std::fmt::Display) -> EntryError {
    EntryError::Git(e.to_string())
}

pub fn unclassed(why: impl Into<String>) -> EntryError {
    EntryError::Unclassed(why.into())
}

/// The graph commit agent classes, node folders and lease keys are read at
/// (A27 rule 4), pinned through g-core's authority (graph.ref edd row 29):
/// in ref mode (`mdkg.graph.ref`) the graph ref's tip, and in checkout mode
/// the HEAD of the registered graph checkout (`mdkg.graph.<id>.worktree`),
/// with g-core's identity and root checks. Read as git objects from the
/// common directory, never a working tree and never main. `Ok(None)` in
/// checkout mode with no checkout record, where g-core would read the
/// invoking checkout's HEAD: an agent could grant itself a class on its
/// own branch, so classes and node folders fail closed instead
/// and lease keys use the checkout's workspaces (the orchestrator on
/// #10737, option 1). Any other failure is the error, as its message.
pub fn graph_commit(top: &Path, prefix: &str) -> Result<Option<String>, String> {
    // Neither a graph ref nor a checkout record: settled without g-core's
    // lookup, which checks the worktree again through its own git.
    if !graph_recorded(top)? {
        return Ok(None);
    }
    let found = mdkg_graph::graphref::authority_in(top, prefix.trim_end_matches('/'))
        .map_err(|e| format!("the graph's authority can't be read: {e}"))?;
    // g-core names the invoking HEAD this way only with no checkout record.
    if found.graph_ref.is_none() && found.source.starts_with("checkout:HEAD@") {
        return Ok(None);
    }
    Ok(Some(found.commit))
}

/// Whether the common config names a graph ref or checkout. Parse the
/// same file snapshot in process, without includes or user settings.
fn graph_recorded(top: &Path) -> Result<bool, String> {
    let common = git::common_dir(top).map_err(|e| e.to_string())?;
    let bytes = match std::fs::read(common.join("config")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    let listed = mdkg_git::parse_config_snapshot(&common, &bytes)
        .map_err(|_| "the clone's graph checkout records can't be read".to_string())?;
    Ok(listed.split(|b| *b == 0).any(|record| {
        let key = record.split(|b| *b == b'\n').next().unwrap_or_default();
        key == b"mdkg.graph.ref" || key.starts_with(b"mdkg.graph.") && key.ends_with(b".worktree")
    }))
}

/// `git <args>` against the common directory: its stdout, or `None` when
/// git says no (an absent object or path).
pub fn git_read(common: &Path, args: &[&str]) -> Result<Option<Vec<u8>>, EntryError> {
    let out = git_answer(common, args)?;
    Ok(out.success().then_some(out.stdout))
}

/// The outcome of a strict, in-process Git read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrictRead<T> {
    /// An answer, including a known absence for reads returning `Option`.
    Available(T),
    /// The kernel could not answer the read. The string is diagnostic text.
    Unavailable(String),
}

impl<T> StrictRead<T> {
    fn from_result<E: std::fmt::Display>(result: Result<T, E>) -> Self {
        match result {
            Ok(answer) => Self::Available(answer),
            Err(reason) => Self::Unavailable(reason.to_string()),
        }
    }
}

/// Answer a supported history command against the common Git directory in
/// process. A successful literal tree lookup for an absent path yields empty
/// stdout. Unsupported commands, layouts and fatal object reads yield
/// [`StrictRead::Unavailable`]. This function never starts Git.
pub fn read_in_process(common: &Path, args: &[&str]) -> StrictRead<HistoryOutput> {
    match mdkg_git::history::read(common, args) {
        Ok(Some(out)) if matches!(out.code, 0 | 1) => StrictRead::Available(out),
        Ok(Some(_)) => StrictRead::Unavailable("a required Git object can't be read".into()),
        Ok(None) => StrictRead::Unavailable(
            "unsupported in-process history command or repository layout".into(),
        ),
        Err(reason) => StrictRead::Unavailable(reason.to_string()),
    }
}

fn read_history<T>(repo: &Path, read: impl FnOnce(&Path) -> std::io::Result<T>) -> StrictRead<T> {
    let opened = match strict_repo(repo) {
        Ok(opened) => opened,
        Err(reason) => return StrictRead::Unavailable(reason.to_string()),
    };
    StrictRead::from_result(read(opened.common_dir()))
}

/// The contiguous `(parent, child)` chain from `base` to `head`, oldest
/// first. Both inputs are full commit IDs. If the chain can't reach `base`,
/// including across a shallow boundary, the read is unavailable.
/// `repo` is a worktree root or Git directory. No Git process starts.
pub fn first_parent_ranges(
    repo: &Path,
    base: &str,
    head: &str,
) -> StrictRead<Vec<(String, String)>> {
    read_history(repo, |common| {
        mdkg_git::history::first_parent_ranges(common, base, head)
    })
}

/// Recursively list a commit's non-directory entries, including gitlinks, in
/// tree order. `repo` is a worktree root or Git directory. No Git process starts.
pub fn tree_entries(repo: &Path, commit: &str) -> StrictRead<Vec<TreeEntry>> {
    read_history(repo, |common| {
        mdkg_git::history::tree_entries(common, commit)
    })
}

/// Read the raw bytes of a full blob ID up to `max_bytes`. A missing, wrong
/// kind or oversized object is unavailable. `repo` is a worktree root or Git
/// directory. No Git process starts.
pub fn blob(repo: &Path, oid: &str, max_bytes: usize) -> StrictRead<Vec<u8>> {
    read_history(repo, |common| {
        mdkg_git::history::bounded_blob(common, oid, max_bytes)
    })
}

/// Read the graph authority's commit and stored config bytes. `repo` names
/// the invoking worktree root, and `graph_root` is relative to it (`""` for
/// the repository root). A checkout with no committed authority returns
/// `Available(None)`. Any required fallback makes the read unavailable.
pub fn committed_graph_config(
    repo: &Path,
    graph_root: &str,
) -> StrictRead<Option<CommittedGraphConfig>> {
    if let Err(reason) = strict_repo(repo) {
        return StrictRead::Unavailable(reason.to_string());
    }
    StrictRead::from_result(mdkg_graph::graphref::lookup_config_file_in(
        repo, graph_root,
    ))
}

/// What `git <args>` against the common directory prints and exits with:
/// read in-process for the read commands [`mdkg_git::history::read`]
/// answers, so the gate starts no `git` (the architecture boundary rule,
/// DECISION of 2026-11-12), and run by git for any other. Inside
/// [`in_process_only`], any other is refused as [`Unanswered`].
pub fn git_answer(common: &Path, args: &[&str]) -> Result<mdkg_git::history::Output, EntryError> {
    if let Some(out) = mdkg_git::history::read(common, args).map_err(git_error)? {
        return Ok(out);
    }
    let read = args.first().copied().unwrap_or("git");
    if let Some(refused) = unanswered(history_layout(common), read) {
        return Err(refused);
    }
    let out = git::common_command(common)
        .args(args)
        .run(None)
        .map_err(git_error)?;
    Ok(mdkg_git::history::Output {
        // Killed by a signal: no code, an error to every caller.
        code: out.status.code().unwrap_or(-1),
        stdout: out.stdout,
    })
}

/// A repository layout the kernel's in-process reads don't answer, met
/// inside [`in_process_only`]: where, outside it, the kernel starts git
/// (dec-01a211ab-5937: such a layout is unanswered, never git's answer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GitLayout {
    /// Refs kept in a reftable.
    Reftable,
    /// Grafts (`info/grafts`), which change the parents git reads.
    Grafts,
    /// A shallow clone's boundary (`shallow`), which does too.
    Shallow,
    /// A history read of a form the in-process reader doesn't take.
    HistoryForm,
    /// A branch's upstream only git maps: a config include, per-worktree
    /// config, a capital in the branch or remote name, a negative or
    /// many-glob fetch refspec, more than one mapping, or a mapped name
    /// git's ref rules refuse.
    Upstream,
    /// A checkout only git's discovery places (a config include, a
    /// discovery override).
    Discovery,
    /// Any other read the kernel hands to git: a git child the call
    /// would have started.
    Other,
}

impl GitLayout {
    /// The layout's stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            GitLayout::Reftable => "reftable",
            GitLayout::Grafts => "grafts",
            GitLayout::Shallow => "shallow",
            GitLayout::HistoryForm => "history_form",
            GitLayout::Upstream => "upstream",
            GitLayout::Discovery => "discovery",
            GitLayout::Other => "other",
        }
    }

    fn told(self) -> &'static str {
        match self {
            GitLayout::Reftable => "the repository keeps its refs in a reftable",
            GitLayout::Grafts => "the repository has grafts (info/grafts)",
            GitLayout::Shallow => "the repository is a shallow clone",
            GitLayout::HistoryForm => "the read's form is one only git answers",
            GitLayout::Upstream => "the branch's upstream is configured in a form only git maps",
            GitLayout::Discovery => "only git's discovery places the checkout",
            GitLayout::Other => "the read is one only git answers",
        }
    }
}

/// [`in_process_only`]'s refusal: the layout a read met where the kernel
/// would have started git, and that read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unanswered {
    pub layout: GitLayout,
    /// The read that met it, for a person (`rev-parse`, `main's
    /// upstream`).
    pub read: String,
}

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {}, which the in-process read doesn't answer; no git was started",
            self.read,
            self.layout.told()
        )
    }
}

impl std::error::Error for Unanswered {}

/// What an [`in_process_only`] scope has seen on this thread.
#[derive(Debug, Clone, Default)]
struct Met {
    /// The first layout a read named where it would have started git.
    first: Option<Unanswered>,
    /// The repository's own layout, when it's one the in-process reads
    /// defer on ([`note_repository`]): what a fallback no read names met.
    repository: Option<GitLayout>,
}

impl Met {
    fn or(self, inner: Met) -> Met {
        Met {
            first: self.first.or(inner.first),
            repository: self.repository.or(inner.repository),
        }
    }
}

thread_local! {
    // `None` outside `in_process_only`.
    static MET: std::cell::RefCell<Option<Met>> = const { std::cell::RefCell::new(None) };
}

/// Runs `call` (a kernel call, such as [`crate::Call::run`] of
/// `entry.gate`, or of `msg.send` opening a review round) on this thread
/// with no git process: a read the kernel would have handed to git is
/// refused instead, and the call's answer with it, as [`Unanswered`]
/// naming the layout. Even a refusal a lower layer took as a missing
/// value fails the whole call ([`mdkg_git::children::without_spawn`]).
/// The scope is this thread's: `call` runs synchronously, as every kernel
/// call does. Nested scopes pass what they met to the enclosing one.
/// Outside the scope, the kernel answers as before.
pub fn in_process_only<T>(call: impl FnOnce() -> T) -> Result<T, Unanswered> {
    struct Restore(Option<Met>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let outer = self.0.take();
            MET.with(|met| {
                let mut met = met.borrow_mut();
                let inner = met.take().unwrap_or_default();
                *met = outer.map(|outer| outer.or(inner));
            });
        }
    }
    let restore = Restore(MET.with(|met| met.borrow_mut().replace(Met::default())));
    let mut refusal = None;
    let answer = mdkg_git::children::without_spawn(|| {
        let answer = call();
        refusal = scope_refusal();
        answer
    });
    drop(restore);
    match (answer, refusal) {
        (Ok(answer), None) => Ok(answer),
        (_, Some(refused)) => Err(refused),
        (Err(_), None) => Err(unnamed(None)),
    }
}

/// Inside [`in_process_only`], what the scope has refused on this
/// thread so far: the first layout a read named, else, when any launch
/// was refused (one a lower layer took as a missing value included), the
/// repository's noted layout. `None` outside the scope, or when nothing
/// was refused. A write in the scope checks it before it commits, so a
/// refused call leaves nothing written.
pub(crate) fn scope_refusal() -> Option<Unanswered> {
    MET.with(|met| {
        let met = met.borrow();
        let met = met.as_ref()?;
        met.first
            .clone()
            .or_else(|| mdkg_git::children::refused().then(|| unnamed(met.repository)))
    })
}

/// A refused launch no read named, told by the repository's layout when
/// one was noted.
fn unnamed(repository: Option<GitLayout>) -> Unanswered {
    Unanswered {
        layout: repository.unwrap_or(GitLayout::Other),
        read: "a kernel read".into(),
    }
}

/// Inside [`in_process_only`], notes the layout of the repository whose
/// common folder is `common` when it's one the in-process reads defer
/// on (a reftable, grafts, a shallow boundary), so a fallback no read
/// names is told by it. Nothing outside the scope.
pub(crate) fn note_repository(common: &Path) {
    MET.with(|met| {
        if let Some(met) = met.borrow_mut().as_mut()
            && met.repository.is_none()
        {
            met.repository = Some(history_layout(common)).filter(|l| *l != GitLayout::HistoryForm);
        }
    });
}

/// Inside [`in_process_only`], `layout` met at `read`: recorded for the
/// scope, and the read's refusal, so no git starts. `None` outside it,
/// where git answers.
fn unanswered(layout: GitLayout, read: &str) -> Option<EntryError> {
    MET.with(|met| {
        let mut met = met.borrow_mut();
        let met = met.as_mut()?;
        let found = Unanswered {
            layout,
            read: read.into(),
        };
        let refused = git_error(&found);
        met.first.get_or_insert(found);
        Some(refused)
    })
}

/// `read`, a kernel read with its own git fallback: inside
/// [`in_process_only`] run with no git, and a fallback it would have
/// started names `layout` at `what`. Outside the scope, `read` as is.
pub(crate) fn naming<T>(
    layout: GitLayout,
    what: &str,
    read: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    if MET.with(|met| met.borrow().is_none()) {
        return read();
    }
    mdkg_git::children::without_spawn(read).unwrap_or_else(|refused| {
        let _ = unanswered(layout, what);
        Err(refused)
    })
}

/// Why [`mdkg_git::history::read`] left a read to git, as a
/// [`GitLayout`]: the repository's layout when it has one the reader
/// defers on, else the read's form. Names the refusal only; the reader
/// decides what it answers.
fn history_layout(common: &Path) -> GitLayout {
    let has = |name: &str| std::fs::symlink_metadata(common.join(name)).is_ok();
    if has("reftable") {
        GitLayout::Reftable
    } else if has("info/grafts") {
        GitLayout::Grafts
    } else if has("shallow") {
        GitLayout::Shallow
    } else {
        GitLayout::HistoryForm
    }
}

/// The object `rev` names, if any: `None` only when git says it names
/// none (`rev-parse --verify --quiet` exits 1); git failing any other way
/// (killed, a broken repository) is an error, never an absent object
/// (Terra's code review #6278, finding 5).
fn object_at(common: &Path, rev: &str) -> Result<Option<String>, EntryError> {
    let out = git_answer(common, &["rev-parse", "--verify", "--quiet", rev])?;
    match Some(out.code) {
        Some(0) => {
            let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if oid.is_empty() {
                return Err(git_error(format!("git named no object for {rev}")));
            }
            Ok(Some(oid))
        }
        Some(1) => Ok(None),
        _ => Err(git_error(format!("git couldn't read {rev}"))),
    }
}

/// The commit the ref `full` points at: `None` only when the ref is proven
/// absent; a ref that exists and doesn't peel to a commit, or any read
/// failure, is an error. Read in-process ([`ref_commit_of`]).
fn existing_commit(common: &Path, full: &str) -> Result<Option<String>, EntryError> {
    ref_commit_of(common, full).map_err(|e| git_error(e.to_string()))
}

/// The ref `full` looked up literally, in-process
/// ([`mdkg_git::history::ref_commit`]): its commit, `None` when no ref
/// has the name, `history.unknown_commit` when it names no commit, and
/// `history.unreadable` for refs kept in a reftable. No git is started.
fn ref_commit_of(common: &Path, full: &str) -> Result<Option<String>, GraphError> {
    use mdkg_git::history::RefCommit;
    match mdkg_git::history::ref_commit(common, full).map_err(|e| unreadable(e.to_string()))? {
        Some(RefCommit::Commit(id)) => Ok(Some(id)),
        Some(RefCommit::Absent) => Ok(None),
        Some(RefCommit::NotACommit) => Err(GraphError::not_found(
            Code::HistoryUnknownCommit,
            format!("{full} doesn't name a commit"),
        )),
        None => Err(unreadable("the repository keeps its refs in a reftable")),
    }
}

/// A value from the repository's own config file only, parsed in-process
/// ([`mdkg_git::own_config_value`]), so a read starts no git (NOWAVERCPT
/// F1; STRICTGITREADS). A file that parse can't read refuses
/// (`history.unreadable`): git isn't asked instead.
fn own_config(common: &Path, key: &str) -> Result<Option<String>, GraphError> {
    mdkg_git::own_config_value(common, key)
        .map(|value| value.filter(|v| !v.is_empty()))
        .map_err(|e| {
            unreadable(format!(
                "the repository's config can't be read in-process: {e}"
            ))
        })
}

/// `branch`'s upstream ref, as git maps it through the remote's fetch
/// refspecs (`for-each-ref --format=%(upstream)`), from the repository's
/// own config only, never a global or system file or an environment
/// override (Terra's code review #7598, finding 2, with the orchestrator's
/// call; #6919, call 3). `None` when it has none; read errors refuse.
fn configured_upstream(common: &Path, branch: &str) -> Result<Option<String>, EntryError> {
    if let Some(upstream) = plain_upstream(common, branch) {
        return Ok(upstream);
    }
    if let Some(refused) = unanswered(GitLayout::Upstream, &format!("{branch}'s upstream")) {
        return Err(refused);
    }
    let full = format!("refs/heads/{branch}");
    let out = git::common_command(common)
        .own_config_only()
        .args(["for-each-ref", "--format=%(refname)%00%(upstream)", &full])
        .run(None)
        .map_err(git_error)?;
    if !out.status.success() {
        return Err(git_error(format!("can't read {branch}'s upstream")));
    }
    let listed = String::from_utf8(out.stdout)
        .map_err(|_| git_error(format!("{branch}'s upstream isn't UTF-8")))?;
    let upstream = listed
        .lines()
        .filter_map(|l| l.split_once('\0'))
        .find(|(name, _)| *name == full)
        .map(|(_, up)| up.to_string())
        .filter(|up| !up.is_empty());
    let Some(upstream) = upstream else {
        return Ok(None);
    };
    if !literal_ref(&upstream) {
        return Err(git_error(format!(
            "{branch}'s upstream {upstream:?} isn't a ref name"
        )));
    }
    Ok(Some(upstream))
}

/// [`configured_upstream`]'s answer read in-process from the repository's
/// own config file, for the plain case (NOWAVERCPT F1: a gate read starts
/// no git): no includes and no per-worktree config; a branch name with
/// no capital (git reads one with a capital); one
/// `branch.<branch>.merge`, a full ref; and the
/// remote `.` (the merge ref itself) or one whose `fetch` refspecs, each
/// `[+]<src>:<dst>` with no `*` or one trailing `*` on both sides and no
/// negative one, map it exactly once. No `branch.<branch>.*` at all is no
/// upstream. `None` for anything else, which git answers.
fn plain_upstream(common: &Path, branch: &str) -> Option<Option<String>> {
    let keys = mdkg_git::own_config_keys(common).ok()?;
    let read = |key: &str| mdkg_git::own_config_values(common, key).ok();
    if branch.bytes().any(|b| b.is_ascii_uppercase())
        || keys.iter().any(|k| {
            k.starts_with("include.")
                || k.starts_with("includeif.")
                || k == "extensions.worktreeconfig"
        })
    {
        return None;
    }
    let merges = read(&format!("branch.{branch}.merge"))?;
    let remotes = read(&format!("branch.{branch}.remote"))?;
    let (merge, remote) = match (merges.as_slice(), remotes.last()) {
        ([], None) => return Some(None),
        ([merge], Some(remote)) if merge.starts_with("refs/") && !remote.is_empty() => {
            (merge, remote)
        }
        _ => return None,
    };
    if remote == "." {
        return Some(Some(merge.clone()));
    }
    if remote.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let mut mapped = None;
    for spec in read(&format!("remote.{remote}.fetch"))? {
        let spec = spec.strip_prefix('+').unwrap_or(&spec);
        let (src, dst) = spec.split_once(':')?;
        if src.starts_with('^') || src.matches('*').count() > 1 || dst.matches('*').count() > 1 {
            return None;
        }
        let to = match (src.strip_suffix('*'), dst.strip_suffix('*')) {
            (Some(src), Some(dst)) if !src.contains('*') && !dst.contains('*') => {
                merge.strip_prefix(src).map(|rest| format!("{dst}{rest}"))
            }
            (None, None) if !src.contains('*') && !dst.contains('*') => {
                (merge == src).then(|| dst.to_string())
            }
            _ => return None,
        };
        if let Some(to) = to {
            if mapped.is_some() {
                return None;
            }
            mapped = Some(to);
        }
    }
    let mapped = mapped?;
    literal_ref(&mapped).then_some(Some(mapped))
}

/// Whether `full` is a literal full ref name (`refs/...`): one `git
/// check-ref-format` accepts, judged in-process by git's rules
/// ([`mdkg_git::check_ref_format`]; NOWAVERCPT F1, STRICTGITREADS), so
/// it holds no `@{…}` or other revision syntax to expand (Terra's code
/// review #7598, finding 3). No git is started.
fn literal_ref(full: &str) -> bool {
    full.starts_with("refs/") && mdkg_git::check_ref_format(full)
}

/// [`code_base_ref`] for the anchoring reads (A27 rule 8), as an entry
/// error.
fn anchoring_main_ref(common: &Path) -> Result<Option<String>, EntryError> {
    code_base_in(common).map_err(|e| git_error(e.to_string()))
}

/// The repository's code base ref, as a full ref name: the main ref
/// anchoring reads use (A27 rule 8), per graph.ref's amendment to that
/// rule (the orchestrator on #10737). Both modes read the repository's
/// own `mdkg.mainRef` (its common config file, never a worktree's or the
/// environment's: `$MDKG_MAIN_REF` moves only a launcher's base). In ref
/// mode (`mdkg.graph.ref` set) that value only, as g-core's
/// `resolve().main_ref` takes it, `None` when it's unset (no code base),
/// and never the graph ref itself; in checkout mode that value, else
/// `main`. Each is normalized as g-core does: a full name as is; a bare
/// name a local branch when one exists, else a remote-tracking ref when
/// that does (a short remote-only name such as `origin/trunk`), else the
/// local branch. A value that isn't a local branch or a remote-tracking
/// ref is a bad config (`graph.config_invalid`), never an absent main ref
/// (the orchestrator on Terra's #6548 and #7598, finding 3).
///
/// `repo` names a worktree's top or a git folder, as for
/// [`commits_with_prefix`]. Strict (STRICTGITREADS): read in-process,
/// with no discovery beyond the folder named and no git started; a folder
/// that's no repository, refs kept in a reftable, or a config file the
/// in-process parse can't read, refuse (`history.unreadable`).
pub fn code_base_ref(repo: &Path) -> Result<Option<String>, GraphError> {
    code_base_in(strict_repo(repo)?.common_dir())
}

fn code_base_in(common: &Path) -> Result<Option<String>, GraphError> {
    if std::fs::symlink_metadata(common.join("reftable")).is_ok() {
        return Err(unreadable("the repository keeps its refs in a reftable"));
    }
    let bad = |why: String| GraphError::failure(Code::GraphConfigInvalid, why);
    let graph = own_config(common, "mdkg.graph.ref")?;
    let configured = own_config(common, "mdkg.mainRef")?;
    let value = match (&graph, configured.as_deref()) {
        (Some(_), None) => return Ok(None),
        (None, None) => "main",
        (_, Some(value)) => value,
    };
    if value.starts_with('-') {
        return Err(bad(format!("mdkg.mainRef {value:?} isn't a branch name")));
    }
    let full = if value.starts_with("refs/") {
        value.to_string()
    } else {
        let local = format!("refs/heads/{value}");
        let remote = format!("refs/remotes/{value}");
        if !literal_ref(&local) {
            return Err(bad(format!("mdkg.mainRef {value:?} isn't a branch name")));
        }
        if ref_commit_of(common, &local)?.is_none() && ref_commit_of(common, &remote)?.is_some() {
            remote
        } else {
            local
        }
    };
    let branch = full.starts_with("refs/heads/") || full.starts_with("refs/remotes/");
    if !branch || !literal_ref(&full) {
        return Err(bad(format!(
            "the main ref {full:?} isn't a local branch or a remote-tracking ref"
        )));
    }
    if let Some(graph) = graph {
        let graph = if graph.starts_with("refs/") {
            graph
        } else {
            format!("refs/heads/{graph}")
        };
        if graph == full {
            return Err(bad("mdkg.graph.ref must differ from mdkg.mainRef".into()));
        }
    }
    Ok(Some(full))
}

/// NUL-delimited paths from git's `-z` output; a command git refused
/// (an unknown commit) is an error, never an empty set.
fn nul_paths(out: Option<Vec<u8>>) -> Result<std::collections::BTreeSet<String>, EntryError> {
    let out = out.ok_or_else(|| git_error("can't list the changed paths"))?;
    // A path that isn't UTF-8 is refused, never compared under another
    // spelling (Terra's code review #6548).
    out.split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| {
            String::from_utf8(p.to_vec())
                .map_err(|_| git_error("a changed path isn't UTF-8, so it can't be checked"))
        })
        .collect()
}

/// The review round a `msg send --kind review_request --node <node>
/// --range <base>..<sha>` opens (A27 rule 8), inside the send's own
/// transaction, so the request and its round commit together (Terra's
/// #6548). Its range is resolved to full commit ids before anything is
/// sent (`entry.unknown_commit` otherwise), since a round stores only
/// those.
#[derive(Debug)]
pub struct SendRound {
    env: GitEnv,
    node: NodeLink,
    base: String,
    head: String,
    landing_ref: Option<String>,
    /// A code round; a round on a graph range, a design node's text, whose
    /// rounds never anchor on main ([`Env::graph_range`]); or a verify
    /// round ([`SendRound::verifying`]).
    kind: entries::rounds::RoundKind,
    title: String,
    /// The routing request's round this request withdraws as its own
    /// opens (`--withdraw-round`, REVIEWWITHDRAW): its id, the request that
    /// opened it, and why.
    withdraw: Option<(String, String, Option<String>)>,
    refused: Option<GraphError>,
    opened: Option<OpenedRound>,
}

/// The round a send opened, or with `--withdraw-round` opened before (an
/// exact repeat), and the round it withdrew in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedRound {
    /// `<node-id>#V<n>`.
    pub entry: String,
    /// `main`, `first`, or none (A27 rule 8's anchoring).
    pub anchored: Option<String>,
    /// The withdrawn round, `<node-id>#V<n>`, and the request that opened
    /// it.
    pub withdrew: Option<(String, String)>,
}

impl SendRound {
    /// The round for `range` on `node`, its commits resolved in the
    /// repository whose worktree top is `top` (graph root `prefix` in it).
    pub fn new(
        top: &Path,
        prefix: &str,
        node: NodeLink,
        range: &str,
        title: &str,
    ) -> Result<Self, GraphError> {
        let (base, head) = range
            .split_once("..")
            .filter(|(b, h)| !b.is_empty() && !h.is_empty() && !h.starts_with('.'))
            .ok_or_else(|| {
                GraphError::usage(Code::UsageInvalidArguments, "--range takes <base>..<sha>")
            })?;
        let env = GitEnv::new(top)?
            .with_graph(prefix)
            .map_err(entry_failure)?;
        let full = |sha: &str| {
            env.commit(sha)
                .map(|c| c.to_ascii_lowercase())
                .map_err(entry_failure)
        };
        let (base, head) = (full(base)?, full(head)?);
        let kind = if env.graph_range(&head).map_err(entry_failure)? {
            entries::rounds::RoundKind::Graph
        } else {
            entries::rounds::RoundKind::Code
        };
        // A one-line title, from the request's first text line.
        let title = title
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("review")
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>();
        Ok(Self {
            env,
            node,
            base,
            head,
            landing_ref: None,
            kind,
            title,
            withdraw: None,
            refused: None,
            opened: None,
        })
    }

    /// The round, opened only by withdrawing round `round` (`V<n>` on the
    /// same node), which request `request` opened for a routing mailbox,
    /// in the same transaction; `reason` goes on the withdrawal's record.
    /// Rounds it opens record `routing` from the graph's designation.
    pub fn withdrawing(mut self, round: String, request: String, reason: Option<String>) -> Self {
        self.withdraw = Some((round, request, reason));
        self
    }

    /// The room's landing ref from the host's call inputs.
    pub(crate) fn with_landing_ref(mut self, landing_ref: Option<String>) -> Self {
        self.landing_ref = landing_ref;
        self
    }

    /// The graph's routing mailboxes, which the round records when it
    /// opens ([`crate::mail::routing_mailboxes`]).
    pub fn with_routing(mut self, routing: Vec<String>) -> Self {
        self.env = self.env.with_routing(routing);
        self
    }

    /// The graph's review round cap, which the round is judged against
    /// as it opens ([`crate::mail::round_cap`]).
    pub fn with_round_cap(mut self, cap: usize) -> Self {
        self.env = self.env.with_round_cap(cap);
        self
    }

    /// The round, as a verify round (`--verify`, VELOCITY1119): judged as
    /// it opens to review only the commits after the node's newest closed
    /// round, and not counted toward the cap. A graph range is refused
    /// (`entry.verify_refused`): no cap counts its rounds.
    pub fn verifying(mut self) -> Result<Self, GraphError> {
        if self.kind == entries::rounds::RoundKind::Graph {
            return Err(entry_failure(EntryError::VerifyRefused {
                node: self.node.id.clone(),
                why: entries::rounds::VERIFY_GRAPH,
            }));
        }
        self.kind = entries::rounds::RoundKind::Verify;
        Ok(self)
    }

    /// Whether the round is a verify round: part of the send's request, so
    /// a retry with the same id and without the mark (or with it, after a
    /// send without) is `msg.id_reused`.
    pub fn verify(&self) -> bool {
        self.kind == entries::rounds::RoundKind::Verify
    }

    /// What the withdrawal adds to the send's request: the source round,
    /// its request and the reason, so a retry naming another source or
    /// reason under the same id is `msg.id_reused`.
    pub fn withdraw_flow(&self) -> Option<(String, String, Option<String>)> {
        self.withdraw.clone()
    }

    fn check_range(&self) -> Result<(), GraphError> {
        let (base, head) = (&self.base, &self.head);
        // The own-commit walk follows stored parents. A shallow boundary
        // can make it treat an off-task commit as part of main's history.
        match std::fs::symlink_metadata(self.env.common.join("shallow")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(unreadable(format!(
                    "can't read review range {base}..{head} in a shallow repository"
                )));
            }
            Err(error) => {
                return Err(unreadable(format!(
                    "can't check the shallow boundary for review range {base}..{head}: {error}"
                )));
            }
        }
        if !is_ancestor(&self.env.top, base, head)? {
            return Err(GraphError::conflict(
                Code::EntryRangeNotAncestor,
                format!("review range head {head} doesn't descend from its base {base}"),
            ));
        }
        let repo = strict_repo(&self.env.top)?;
        let main = code_base_in(repo.common_dir())?;
        // Landed refs belong to the repository. Resolve symbolic targets
        // in its common directory, even when the request came from a linked worktree.
        let landing = self
            .landing_ref
            .as_ref()
            .filter(|r| Some(*r) != main.as_ref());
        let mut tips = vec![base.clone()];
        for reference in main.iter().chain(landing) {
            if !literal_ref(reference) {
                return Err(GraphError::usage(
                    Code::UsageInvalidArguments,
                    "a review landing ref must be a literal full Git ref (refs/...)",
                ));
            }
            if let Some(tip) = ref_commit_of(repo.common_dir(), reference)? {
                tips.push(tip);
            }
        }
        let own = repo
            .own_commits(base, head, tips.iter().map(String::as_str))
            .map_err(|e| unreadable(e.to_string()))?
            .ok_or_else(|| unreadable(format!("can't read the review range {base}..{head}")))?;
        // Exact ancestry, not the walk's order, says a commit is in the
        // range: after a clock correction the time-ordered walks can list
        // one the base already holds (review 1's F1).
        let base_tip = std::slice::from_ref(base);
        let in_range = |commit: &str| -> Result<bool, GraphError> {
            Ok(!reachable_from_any(&repo, commit, base_tip)?)
        };
        // The task's commit, as range_wrong_task reads it: a non-merge
        // commit (both walks list only those) naming this task and no
        // other, outside the base. A range holding none (main..main, a
        // worker's merge of main, others' landed commits) has nothing of
        // the task to review and opens no round (EMPTYRANGE), judged
        // before range_wrong_task so the caller hears why. The task's own
        // commits main already holds still count: only when no commit off
        // main is the task's is the whole range read.
        let mut attributed = false;
        for (commit, message) in &own.commits {
            if self.names_only_task(message) && in_range(commit)? {
                attributed = true;
                break;
            }
        }
        if !attributed {
            let all = repo
                .own_commits(base, head, base_tip.iter().map(String::as_str))
                .map_err(|e| unreadable(e.to_string()))?
                .ok_or_else(|| unreadable(format!("can't read the review range {base}..{head}")))?;
            for (commit, message) in &all.commits {
                if self.names_only_task(message) && in_range(commit)? {
                    attributed = true;
                    break;
                }
            }
        }
        if !attributed {
            return Err(GraphError::conflict(
                Code::EntryRangeEmpty,
                format!(
                    "review range {base}..{head} holds no non-merge commit naming only {}",
                    self.node.id
                ),
            )
            .with_hint("request the round over a range that holds the task's commits"));
        }
        for (commit, message) in &own.commits {
            // Git's time-ordered range walk can still list a landed commit
            // after a clock correction. Check its parents before refusing it.
            if !self.names_only_task(message) && !reachable_from_any(&repo, commit, &tips)? {
                return Err(GraphError::conflict(
                    Code::EntryRangeWrongTask,
                    format!(
                        "review range commit {commit} must name exactly {} on its Task: lines",
                        self.node.id
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Whether a commit's `Task:` lines name this round's task and no
    /// other: the task's commit, for both range checks.
    fn names_only_task(&self, message: &[u8]) -> bool {
        let tasks = task_trailers(message);
        tasks.len() == 1 && tasks.contains(&self.node.uuid)
    }

    /// The send's hook: opens the round in the send's transaction, its
    /// reviewers the message's recipients, first withdrawing the round it
    /// replaces, if any, whose withdrawer `classes` judges (none refuses
    /// it). A refusal rolls the send back, so nothing is sent;
    /// [`SendRound::refusal`] says why.
    pub fn open_in(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        message: &mdkg_coord_sqlite::mail::Message,
        classes: Option<&dyn Env>,
    ) -> Result<(), mdkg_coord_sqlite::mail::MailError> {
        if let Err(error) = self.check_range() {
            return Err(self.refuse(error));
        }
        let opened = match (&self.withdraw, classes) {
            (None, _) => entries::rounds::open_round_in(
                tx,
                &self.node,
                &self.title,
                (&self.base, &self.head),
                &message.to(),
                &message.sender,
                &message.message_id,
                message.sent_ms,
                self.kind,
                &self.env,
            )
            .map(|opened| {
                opened.map(|r| OpenedRound {
                    entry: r.changed.path(),
                    anchored: r.anchored.map(str::to_string),
                    withdrew: None,
                })
            }),
            (Some(_), None) => Err(entries::EntryError::Unclassed(
                "a withdrawal needs the graph's classes, which this send didn't read".into(),
            )),
            (Some((round, request, reason)), Some(classes)) => entries::withdraw::replace_round_in(
                tx,
                &self.node,
                &self.title,
                (&self.base, &self.head),
                &message.to(),
                &message.sender,
                &message.message_id,
                message.sent_ms,
                self.kind,
                &entries::withdraw::WithdrawRound {
                    round,
                    request,
                    reason: reason.as_deref(),
                },
                &self.env,
                classes,
            )
            .map(|r| {
                Some(OpenedRound {
                    entry: r.successor,
                    anchored: r.anchored,
                    withdrew: Some((r.withdrawn, r.withdrawn_request)),
                })
            }),
        };
        // In the no-spawn scope, a refusal anything in this send met, even
        // one a lower layer took as a missing value, refuses the round,
        // and the send's transaction with it, before it commits.
        let opened = opened.and_then(|opened| match scope_refusal() {
            Some(refused) => Err(git_error(&refused)),
            None => Ok(opened),
        });
        match opened {
            Ok(opened) => {
                self.opened = opened;
                Ok(())
            }
            Err(e) => Err(self.refuse(entry_failure(e))),
        }
    }

    fn refuse(&mut self, error: GraphError) -> mdkg_coord_sqlite::mail::MailError {
        self.refused = Some(error);
        mdkg_coord_sqlite::mail::MailError::Store(mdkg_coord_sqlite::StoreError::Schema(
            "the review round was refused".into(),
        ))
    }

    /// The range, resolved: part of the send's request, so a retry with
    /// the same id and another range is `msg.id_reused` (Terra's #11150).
    pub fn range(&self) -> (String, String) {
        (self.base.clone(), self.head.clone())
    }

    /// Why the round refused, when it did.
    pub fn refusal(&mut self) -> Option<GraphError> {
        self.refused.take()
    }

    /// The round this send opened (none on a retried send, whose request
    /// opened it before, unless it withdrew a round: then the round it
    /// opened then): its entry path, its anchoring and what it withdrew.
    pub fn opened(&self) -> Option<OpenedRound> {
        self.opened.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GATEWALK review 1's F4: the gate-time starts' ancestry read is
    /// in-process only. It answers in a plain repository, and says it
    /// can't (`None`) for a tip that names no commit here or a layout git
    /// reads otherwise (grafts), where [`GitEnv::contains`] would run git.
    #[test]
    fn contains_in_process_never_falls_back_to_git() {
        let dir = std::env::temp_dir().join(format!("mdkg-inproc-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=A", "-c", "user.email=a@example.com"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        crate::test_git::init_with(&dir, "main", &["--template="]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let one = git(&["rev-parse", "HEAD"]);
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let two = git(&["rev-parse", "HEAD"]);
        let env = GitEnv::new(&dir).unwrap();
        assert_eq!(env.contains_in_process(&one, &two).unwrap(), Some(true));
        assert_eq!(env.contains_in_process(&two, &one).unwrap(), Some(false));
        let absent = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(env.contains_in_process(&one, absent).unwrap(), None);
        std::fs::create_dir_all(dir.join(".git/info")).unwrap();
        std::fs::write(dir.join(".git/info/grafts"), format!("{two}\n")).unwrap();
        assert_eq!(env.contains_in_process(&one, &two).unwrap(), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn range_messages_and_task_trailers_read_in_process(format: &str) {
        let dir = std::env::temp_dir().join(format!("mdkg-range-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let git_at = |repo: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args([
                    "-c",
                    "user.name=A",
                    "-c",
                    "user.email=a@example.com",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let git = |args: &[&str]| git_at(&dir, args);
        git(&[
            "init",
            "-q",
            "-b",
            "main",
            "--template=",
            &format!("--object-format={format}"),
        ]);
        let commit = |message: &str| {
            git(&[
                "commit",
                "-q",
                "--allow-empty",
                "--cleanup=verbatim",
                "-m",
                message,
            ]);
            git(&["rev-parse", "HEAD"])
        };
        let base = commit("base\n\nTask: task-01a1878e-3e6f-710b-9d01-68d002aed3e3\n");
        let first = "first\n\nA message without a task trailer.\n";
        let first_id = commit(first);
        let task = "01a1f066-0cbe-774a-a8db-7c91d0a97198";
        let second = format!("second\n\nTask: task-{task}\nTask: task-{task}\nTask: invalid\n");
        let head = commit(&second);
        let linked = dir.join("linked");
        git(&["worktree", "add", "-q", "--detach", "linked", &first_id]);
        let local = "refs/worktree/review-tip";
        git(&["update-ref", local, &head]);
        git_at(&linked, &["update-ref", local, &first_id]);

        let runs = mdkg_git::git_runs();
        let spawned = mdkg_git::children::spawned_here();
        let common = dir.join(".git");
        let expected = vec![
            (head.clone(), second.into_bytes()),
            (first_id, first.as_bytes().to_vec()),
        ];
        for repo in [&dir, &common, &linked] {
            let messages = range_messages(repo, &base, "refs/heads/main").unwrap();
            assert_eq!(messages, expected);
            assert_eq!(task_trailers(&messages[0].1), BTreeSet::from([task.into()]));
            assert!(task_trailers(&messages[1].1).is_empty());
        }
        for endpoint in [local, "HEAD"] {
            for repo in [&dir, &common] {
                assert_eq!(range_messages(repo, &base, endpoint).unwrap(), expected);
            }
            for (base, tip, want) in [
                (base.as_str(), endpoint, &expected[1..]),
                (endpoint, "refs/heads/main", &expected[..1]),
            ] {
                let range = format!("{base}..{tip}");
                let git_ids = git_at(&linked, &["rev-list", "--end-of-options", &range]);
                let messages = range_messages(&linked, base, tip).unwrap();
                assert_eq!(
                    messages
                        .iter()
                        .map(|(id, _)| id.as_str())
                        .collect::<Vec<_>>(),
                    git_ids.lines().collect::<Vec<_>>(),
                    "{format} {range}",
                );
                assert_eq!(messages, want, "{format} {range}");
            }
        }
        assert!(range_messages(&common, &head, &head).unwrap().is_empty());
        let missing = "refs/heads/missing";
        for (base, head) in [(missing, head.as_str()), (base.as_str(), missing)] {
            let error = range_messages(&common, base, head).unwrap_err();
            assert_eq!(error.code(), Code::HistoryUnreadable);
            assert!(error.to_string().contains(missing), "{error}");
        }
        std::fs::write(common.join("shallow"), format!("{head}\n")).unwrap();
        let error = range_messages(&dir, &base, &head).unwrap_err();
        assert_eq!(error.code(), Code::HistoryUnreadable);
        assert_eq!(mdkg_git::git_runs(), runs);
        assert_eq!(mdkg_git::children::spawned_here(), spawned);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn range_messages_and_task_trailers_read_in_process_in_sha1() {
        range_messages_and_task_trailers_read_in_process("sha1");
    }

    #[test]
    fn range_messages_and_task_trailers_read_in_process_in_sha256() {
        range_messages_and_task_trailers_read_in_process("sha256");
    }

    /// The prefix seam answers in-process: a commit, a tag that peels to
    /// one, an ambiguous prefix, a blob, a ref name and a bad prefix.
    #[test]
    fn commit_prefixes_resolve_in_process() {
        let dir = std::env::temp_dir().join(format!("mdkg-prefix-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str], stdin: Option<&str>| {
            use std::io::Write;
            let mut child = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "A")
                .env("GIT_AUTHOR_EMAIL", "a@example.com")
                .env("GIT_COMMITTER_NAME", "A")
                .env("GIT_COMMITTER_EMAIL", "a@example.com")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.unwrap_or("").as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        crate::test_git::init(&dir, "main");
        git(&["commit", "-q", "--allow-empty", "-m", "first"], None);
        let head = git(&["rev-parse", "HEAD"], None).trim().to_string();
        git(&["tag", "-a", "-m", "t", "v1"], None);
        let tag = git(&["rev-parse", "v1"], None).trim().to_string();
        let blob = git(&["hash-object", "-w", "--stdin"], Some("text\n"))
            .trim()
            .to_string();
        // Commit and tag objects with fixed content, each kind written in
        // one run, until some share a four-digit prefix (2,000 in 65,536
        // ids collide almost surely, and the ids are the same every run).
        // Each tag names a commit other than its neighbour's, so a tag's
        // commit sorts apart from the tag's own id.
        let tree = git(&["hash-object", "-t", "tree", "-w", "--stdin"], Some(""))
            .trim()
            .to_string();
        let bodies = dir.join("bodies");
        std::fs::create_dir_all(&bodies).unwrap();
        let write = |kind: &str, texts: Vec<String>| -> Vec<String> {
            let mut paths = String::new();
            for (i, text) in texts.iter().enumerate() {
                let path = bodies.join(format!("{kind}-{i}"));
                std::fs::write(&path, text).unwrap();
                paths.push_str(&format!("{}\n", path.display()));
            }
            git(
                &["hash-object", "-t", kind, "-w", "--stdin-paths"],
                Some(&paths),
            )
            .lines()
            .map(str::to_string)
            .collect()
        };
        let commits = write(
            "commit",
            (0..1000)
                .map(|i| {
                    format!(
                        "tree {tree}\nauthor A <a@example.com> 0 +0000\n\
                         committer A <a@example.com> 0 +0000\n\ncommit {i}\n"
                    )
                })
                .collect(),
        );
        let tagged: Vec<String> = (0..1000).map(|i| commits[i * 7 % 1000].clone()).collect();
        let tags = write(
            "tag",
            tagged
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    format!(
                        "object {c}\ntype commit\ntag t{i}\n\
                         tagger A <a@example.com> 0 +0000\n\ntag {i}\n"
                    )
                })
                .collect(),
        );
        // Every object that peels to a commit, with that commit.
        let mut peels: Vec<(String, String)> = vec![(head.clone(), head.clone())];
        peels.push((tag.clone(), head.clone()));
        peels.extend(commits.iter().map(|c| (c.clone(), c.clone())));
        peels.extend(tags.iter().cloned().zip(tagged.iter().cloned()));
        let mut by_prefix = std::collections::BTreeMap::<String, Vec<(String, String)>>::new();
        for (object, commit) in &peels {
            by_prefix
                .entry(object[..4].to_string())
                .or_default()
                .push((object.clone(), commit.clone()));
        }
        let shared: Vec<(String, Vec<String>, bool)> = by_prefix
            .into_iter()
            .filter(|(_, objects)| objects.len() > 1)
            .map(|(prefix, mut objects)| {
                objects.sort();
                let in_object_order: Vec<String> = objects.iter().map(|(_, c)| c.clone()).collect();
                let mut want = in_object_order.clone();
                want.sort();
                want.dedup();
                let reordered = in_object_order.len() == want.len() && in_object_order != want;
                (prefix, want, reordered)
            })
            .collect();
        assert!(shared.iter().any(|(_, want, _)| want.len() > 1));
        assert!(
            shared.iter().any(|(_, _, reordered)| *reordered),
            "some prefix's tag peels to a commit that sorts apart from the tag"
        );
        let (ambiguous, _, _) = shared.iter().find(|(_, want, _)| want.len() > 1).unwrap();

        let env = GitEnv::new(&dir).unwrap();
        let before = mdkg_git::git_runs();
        assert_eq!(env.commit_with_prefix(&head).unwrap(), Some(head.clone()));
        assert_eq!(
            env.commit_with_prefix(&head[..7].to_ascii_uppercase())
                .unwrap(),
            Some(head.clone())
        );
        // A tag object's id peels to its commit.
        assert_eq!(env.commit_with_prefix(&tag).unwrap(), Some(head.clone()));
        // Each shared prefix lists its commits sorted after peeling, and
        // names one commit only when they all peel to it.
        for (prefix, want, _) in &shared {
            assert_eq!(&env.commits_with_prefix(prefix).unwrap(), want, "{prefix}");
            let one = (want.len() == 1).then(|| want[0].clone());
            assert_eq!(env.commit_with_prefix(prefix).unwrap(), one, "{prefix}");
        }
        // A blob, a ref's name and anything that isn't 4 to 64 hex digits
        // name no commit.
        assert_eq!(env.commit_with_prefix(&blob).unwrap(), None);
        assert!(env.commits_with_prefix("HEAD").unwrap().is_empty());
        assert!(env.commits_with_prefix(&head[..3]).unwrap().is_empty());
        assert!(
            env.commits_with_prefix(&format!("{head}{head}"))
                .unwrap()
                .is_empty()
        );
        // Longer than a SHA-1 id, within a SHA-256 one's 64 digits: no
        // object matches, read without git.
        for longer in [format!("{head}0"), format!("{head}{}", &head[..24])] {
            assert!(env.commits_with_prefix(&longer).unwrap().is_empty());
        }
        assert_eq!(
            mdkg_git::git_runs(),
            before,
            "answered without starting git"
        );
        // The entry env's resolution is the same seam.
        assert_eq!(Env::commit(&env, &head[..8]).unwrap(), head);
        assert!(matches!(
            Env::commit(&env, ambiguous),
            Err(EntryError::UnknownCommit(_))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `git <args>` in `dir`, isolated from the user's config: whether it
    /// exited 0, and its trimmed output. A test's own git, never counted.
    fn fixture_git(dir: &Path, args: &[&str]) -> (bool, String) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=A", "-c", "user.email=a@example.com"])
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        )
    }

    fn ok_git(dir: &Path, args: &[&str]) -> String {
        let (ok, out) = fixture_git(dir, args);
        assert!(ok, "git {args:?} in {}", dir.display());
        out
    }

    /// Children started and git runs counted on this thread.
    fn tally() -> (u64, u64) {
        (mdkg_git::children::spawned_here(), mdkg_git::git_runs())
    }

    const STRICT_GRAPH_ID: &str = "0192f3a0-0000-7000-8000-000000000000";
    const STRICT_CONFIG: &[u8] = b"{\n  \"schema_version\":3, \"format_version\":\"0.7\",\n  \"graph_id\":\"0192f3a0-0000-7000-8000-000000000000\"\n}\n";
    const STRICT_FILE: &[u8] = b"test\0blob\xff\n";
    const STRICT_GITLINK: &str = "1111111111111111111111111111111111111111";

    struct StrictFixture {
        root: PathBuf,
        repo: PathBuf,
        base: String,
        first: String,
        side: String,
        head: String,
        file_oid: String,
    }

    impl StrictFixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("mdkg-strict-{}", mdkg_format::Uuid7::now()));
            let repo = root.join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            crate::test_git::init_with(&repo, "main", &["--template=", "--object-format=sha1"]);
            ok_git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
            let base = ok_git(&repo, &["rev-parse", "HEAD"]);
            let side = ok_git(
                &repo,
                &[
                    "commit-tree",
                    &format!("{base}^{{tree}}"),
                    "-p",
                    &base,
                    "-m",
                    "side",
                ],
            );
            for (path, bytes) in [
                ("room/.mdkg/config.json", STRICT_CONFIG),
                ("src/data", STRICT_FILE),
            ] {
                let path = repo.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            ok_git(&repo, &["add", "."]);
            ok_git(&repo, &["update-index", "--chmod=+x", "src/data"]);
            ok_git(
                &repo,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    "160000",
                    STRICT_GITLINK,
                    "sub",
                ],
            );
            ok_git(&repo, &["commit", "-qm", "files"]);
            let first = ok_git(&repo, &["rev-parse", "HEAD"]);
            let file_oid = mdkg_git::blob_id(STRICT_FILE, &first).unwrap();
            ok_git(&repo, &["rm", "-q", "room/.mdkg/config.json"]);
            let tree = ok_git(&repo, &["write-tree"]);
            let head = ok_git(
                &repo,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &first,
                    "-p",
                    &side,
                    "-m",
                    "remove checkout config",
                ],
            );
            ok_git(&repo, &["update-ref", "refs/heads/main", &head]);
            Self {
                root,
                repo,
                base,
                first,
                side,
                head,
                file_oid,
            }
        }
    }

    impl Drop for StrictFixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    fn assert_unavailable<T: std::fmt::Debug>(read: StrictRead<T>) {
        assert!(
            matches!(&read, StrictRead::Unavailable(reason) if !reason.is_empty()),
            "{read:?}"
        );
    }

    fn raw_tree_entry(mode: &[u8], name: &[u8], oid: &str) -> Vec<u8> {
        let mut entry = [mode, b" ", name, b"\0"].concat();
        entry.extend(
            (0..oid.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&oid[i..i + 2], 16).unwrap()),
        );
        entry
    }

    /// Write a tree body as given, bypassing Git's normal validation of new trees.
    fn raw_tree(f: &StrictFixture, contents: &[u8]) -> String {
        let path = f.root.join("tree.raw");
        std::fs::write(&path, contents).unwrap();
        ok_git(
            &f.repo,
            &[
                "hash-object",
                "-t",
                "tree",
                "--literally",
                "-w",
                path.to_str().unwrap(),
            ],
        )
    }

    fn commit_raw_tree(f: &StrictFixture, tree: &str) -> String {
        ok_git(&f.repo, &["commit-tree", tree, "-m", "crafted tree"])
    }

    fn graph_config_with_bad_ancestor(f: &StrictFixture, ancestor: &str) {
        let root = raw_tree(f, &raw_tree_entry(b"40000", b"room", ancestor));
        let commit = commit_raw_tree(f, &root);
        ok_git(&f.repo, &["update-ref", "refs/heads/main", &commit]);

        let before = tally();
        assert_unavailable(committed_graph_config(&f.repo, "room"));
        assert_eq!(tally(), before);
    }

    #[test]
    fn strict_graph_config_refuses_a_corrupt_ancestor_tree() {
        let f = StrictFixture::new();
        let corrupt = raw_tree(&f, b"100644 child\0short-id");
        graph_config_with_bad_ancestor(&f, &corrupt);
    }

    #[test]
    fn strict_graph_config_refuses_a_blob_in_place_of_an_ancestor_tree() {
        let f = StrictFixture::new();
        graph_config_with_bad_ancestor(&f, &f.file_oid);
    }

    #[test]
    fn strict_tree_inventory_refuses_malformed_names() {
        let f = StrictFixture::new();
        for name in [
            b"".as_slice(),
            b".",
            b"..",
            b"/outside",
            b"two/parts",
            b"a\0b",
        ] {
            let tree = raw_tree(&f, &raw_tree_entry(b"100644", name, &f.file_oid));
            let commit = commit_raw_tree(&f, &tree);
            let before = tally();
            let result = tree_entries(&f.repo, &commit);
            assert!(
                matches!(&result, StrictRead::Unavailable(reason) if !reason.is_empty()),
                "{name:?}: {result:?}"
            );
            assert_eq!(tally(), before, "{name:?}");
        }
    }

    #[test]
    fn strict_git_reads_return_history_entries_bytes_and_authority_without_spawning() {
        let f = StrictFixture::new();
        let repo = &f.repo;
        let common = repo.join(".git");
        let before = tally();
        assert_eq!(
            first_parent_ranges(repo, &f.base, &f.head),
            StrictRead::Available(vec![
                (f.base.clone(), f.first.clone()),
                (f.first.clone(), f.head.clone()),
            ])
        );
        assert_eq!(
            first_parent_ranges(repo, &f.head, &f.head),
            StrictRead::Available(vec![])
        );
        assert_unavailable(first_parent_ranges(repo, &f.side, &f.head));
        assert_eq!(
            tree_entries(repo, &f.first),
            StrictRead::Available(vec![
                TreeEntry {
                    path: b"room/.mdkg/config.json".to_vec(),
                    mode: "100644",
                    oid: mdkg_git::blob_id(STRICT_CONFIG, &f.first).unwrap()
                },
                TreeEntry {
                    path: b"src/data".to_vec(),
                    mode: "100755",
                    oid: f.file_oid.clone()
                },
                TreeEntry {
                    path: b"sub".to_vec(),
                    mode: "160000",
                    oid: STRICT_GITLINK.into()
                },
            ])
        );
        assert_eq!(
            blob(&common, &f.file_oid, STRICT_FILE.len()),
            StrictRead::Available(STRICT_FILE.to_vec())
        );
        assert_unavailable(blob(repo, &f.file_oid, STRICT_FILE.len() - 1));
        assert_unavailable(blob(repo, &f.head, usize::MAX));
        let missing = "0".repeat(f.head.len());
        assert_unavailable(blob(repo, &missing, usize::MAX));
        assert_unavailable(first_parent_ranges(repo, &missing, &missing));
        assert_unavailable(tree_entries(repo, &missing));
        let absent_path = [
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            &f.head,
            "--",
            "room/.mdkg/config.json",
        ];
        assert!(
            matches!(read_in_process(&common, &absent_path), StrictRead::Available(out) if out.success() && out.stdout.is_empty())
        );
        assert_unavailable(read_in_process(&common, &["cat-file", "blob", &missing]));
        assert_unavailable(read_in_process(&common, &["status"]));
        assert_eq!(
            committed_graph_config(repo, "room"),
            StrictRead::Available(None)
        );
        assert_eq!(tally(), before);

        // The registered checkout and then the graph ref override main's HEAD.
        ok_git(
            repo,
            &["worktree", "add", "-q", "--detach", "graph", &f.first],
        );
        ok_git(
            repo,
            &[
                "config",
                &format!("mdkg.graph.{STRICT_GRAPH_ID}.worktree"),
                "graph",
            ],
        );
        let expected = StrictRead::Available(Some(CommittedGraphConfig {
            commit: f.first.clone(),
            bytes: STRICT_CONFIG.to_vec(),
        }));
        assert_eq!(committed_graph_config(repo, "room"), expected);
        assert_eq!(tally(), before);
        ok_git(repo, &["update-ref", "refs/heads/graph-tip", &f.first]);
        ok_git(repo, &["config", "mdkg.graph.ref", "refs/heads/graph-tip"]);
        ok_git(
            repo,
            &[
                "config",
                &format!("mdkg.graph.{STRICT_GRAPH_ID}.ref"),
                "refs/heads/graph-tip",
            ],
        );
        ok_git(
            repo,
            &[
                "config",
                &format!("mdkg.graph.{STRICT_GRAPH_ID}.root"),
                "room",
            ],
        );
        assert_eq!(committed_graph_config(repo, "room"), expected);
        assert_eq!(tally(), before);

        let oid = mdkg_git::blob_id(STRICT_CONFIG, &f.first).unwrap();
        std::fs::remove_file(common.join("objects").join(&oid[..2]).join(&oid[2..])).unwrap();
        fresh_reads();
        assert_unavailable(committed_graph_config(repo, "room"));
        assert_eq!(tally(), before);
    }

    /// Review 1's F1 on ENTRYREPOINT: a commit's tree is read in-process
    /// only. `side` was made from `base`'s tree, so the two share it and
    /// `first` has another; in a shallow repository, which the in-process
    /// reads don't support, the read refuses rather than start git.
    #[test]
    fn a_commit_tree_is_read_in_process_and_never_starts_git() {
        let f = StrictFixture::new();
        let env = GitEnv::new(&f.repo).unwrap();
        let trees = mdkg_git::children::without_spawn(|| {
            [&f.base, &f.side, &f.first].map(|c| env.commit_tree(c).unwrap())
        })
        .expect("no Git fallback");
        assert_eq!(trees[0], trees[1]);
        assert_ne!(trees[0], trees[2]);
        assert!(full_ids(&[&trees[0], &trees[2]]), "{trees:?}");
        std::fs::write(f.repo.join(".git/shallow"), format!("{}\n", f.first)).unwrap();
        let shallow = GitEnv::new(&f.repo).unwrap();
        let read = mdkg_git::children::without_spawn(|| shallow.commit_tree(&f.first))
            .expect("no Git fallback");
        assert!(read.is_err(), "{read:?}");
    }

    #[test]
    fn verification_uses_the_present_interval_and_preserves_merge_parents() {
        let f = StrictFixture::new();
        let common = f.repo.join(".git");
        let env = GitEnv::new(&f.repo).unwrap();
        let merge = (f.head.clone(), vec![f.first.clone(), f.side.clone()]);
        // V on the side: the ordinary first parent remains in V..F as well.
        assert_eq!(
            env.verification_range(&f.side, &f.head).unwrap(),
            Some(vec![merge.clone(), (f.first.clone(), vec![f.base.clone()])])
        );

        assert_eq!(
            env.verification_remerge(&f.head, &["src/data".into()])
                .unwrap(),
            Some(true)
        );

        // A side verification cuts its visible history at V. Its stored
        // parents still prove the common root was already verified.
        std::fs::write(common.join("shallow"), format!("{}\n", f.side)).unwrap();
        let shallow = GitEnv::new(&f.repo).unwrap();
        assert_eq!(
            shallow.verification_range(&f.side, &f.head).unwrap(),
            Some(vec![merge.clone(), (f.first.clone(), vec![f.base.clone()])])
        );

        // A depth-two clone: the old common base is physically absent.
        std::fs::write(common.join("shallow"), format!("{}\n{}\n", f.first, f.side)).unwrap();
        let shallow = GitEnv::new(&f.repo).unwrap();
        assert_eq!(
            shallow
                .verification_remerge(&f.head, &["src/data".into()])
                .unwrap(),
            None
        );
        std::fs::remove_file(common.join("objects").join(&f.base[..2]).join(&f.base[2..])).unwrap();
        let env = GitEnv::new(&f.repo).unwrap();
        mdkg_git::children::without_spawn(|| {
            assert_eq!(
                env.verification_range(&f.first, &f.head).unwrap(),
                Some(vec![merge])
            );
            assert!(env.verification_range(&f.side, &f.head).unwrap().is_none());
        })
        .expect("no Git fallback");
        // Even without a shallow marker, an absent object older than the
        // verified base cannot invalidate its direct first-parent interval.
        std::fs::remove_file(common.join("shallow")).unwrap();
        let env = GitEnv::new(&f.repo).unwrap();
        assert!(env.verification_range(&f.first, &f.head).unwrap().is_some());
    }

    #[test]
    fn a_missing_side_parent_cannot_charge_an_unproven_verification_range() {
        let f = StrictFixture::new();
        let tree = format!("{}^{{tree}}", f.base);
        let verified = ok_git(
            &f.repo,
            &["commit-tree", &tree, "-p", &f.side, "-m", "verified"],
        );
        let head = ok_git(
            &f.repo,
            &[
                "commit-tree",
                &tree,
                "-p",
                &f.first,
                "-p",
                &verified,
                "-m",
                "merge",
            ],
        );
        let common = f.repo.join(".git");
        std::fs::write(common.join("shallow"), format!("{verified}\n")).unwrap();
        std::fs::remove_file(common.join("objects").join(&f.side[..2]).join(&f.side[2..])).unwrap();
        let env = GitEnv::new(&f.repo).unwrap();
        // The first-parent walk reaches the old root. Whether V already
        // contained it depends on a missing commit below V's shallow cut.
        assert!(env.verification_range(&verified, &head).unwrap().is_none());
    }

    #[test]
    fn strict_git_reads_refuse_a_shallow_transition_without_spawning() {
        let f = StrictFixture::new();
        let shallow = f.root.join("shallow");
        let origin = format!("file://{}", f.repo.display());
        ok_git(&f.root, &["clone", "-q", "--depth=1", &origin, "shallow"]);
        crate::test_git::set_identity(&shallow);
        let common = shallow.join(".git");
        assert!(common.join("shallow").is_file());
        let revision = format!("{}..{}", f.first, f.head);
        let before = tally();
        assert_unavailable(first_parent_ranges(&shallow, &f.first, &f.head));
        assert_unavailable(tree_entries(&shallow, &f.head));
        assert_unavailable(blob(&shallow, &f.file_oid, STRICT_FILE.len()));
        assert_unavailable(read_in_process(
            &common,
            &["rev-list", "--end-of-options", &revision],
        ));
        assert_eq!(
            committed_graph_config(&shallow, "room"),
            StrictRead::Available(None)
        );
        assert_eq!(tally(), before);
    }

    #[test]
    fn strict_git_read_scope_refuses_even_a_handled_fallback() {
        let f = StrictFixture::new();
        let common = f.repo.join(".git");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "HEAD",
        ];
        let spawned = tally().0;
        let result = mdkg_git::children::without_spawn(|| {
            assert!(mdkg_git::children::without_spawn(|| git_answer(&common, &args)).is_err());
        });
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(tally().0, spawned);

        let out = git_answer(&common, &args).unwrap();
        assert!(out.success());
        assert_eq!(out.stdout, format!("{}\n", f.head).into_bytes());
        assert!(
            tally().0 > spawned,
            "the compatibility fallback started Git"
        );
    }

    /// NOSPAWNEXPORT R1 and N1: inside [`in_process_only`], a read
    /// `git_answer` would hand to git is refused as [`Unanswered`] naming
    /// its layout and read, with no git run; a refusal a lower layer
    /// swallows still fails the scope, and a nested scope passes it out.
    /// R3: outside the scope, git answers the same read.
    #[test]
    fn in_process_only_refuses_a_fallback_naming_its_layout() {
        let f = StrictFixture::new();
        let common = f.repo.join(".git");
        // `--end-of-options` is a form the in-process reader doesn't take.
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "HEAD",
        ];
        let expected = Unanswered {
            layout: GitLayout::HistoryForm,
            read: "rev-parse".into(),
        };
        let before = tally();
        let refused = in_process_only(|| git_answer(&common, &args)).unwrap_err();
        assert_eq!(refused, expected);
        let swallowed = in_process_only(|| git_answer(&common, &args).ok());
        assert_eq!(swallowed.unwrap_err(), expected);
        let nested = in_process_only(|| {
            assert!(in_process_only(|| git_answer(&common, &args)).is_err());
            "answered"
        });
        assert_eq!(nested.unwrap_err(), expected);
        assert_eq!(tally(), before, "no git run was attempted");

        // A form the reader takes answers inside the scope.
        let plain = ["rev-parse", "--verify", "--quiet", "HEAD"];
        let answered = in_process_only(|| git_answer(&common, &plain)).unwrap();
        assert_eq!(
            answered.unwrap().stdout,
            format!("{}\n", f.head).into_bytes()
        );
        assert_eq!(tally(), before);

        let out = git_answer(&common, &args).unwrap();
        assert_eq!(out.stdout, format!("{}\n", f.head).into_bytes());
        assert!(tally().0 > before.0, "outside the scope, git answers");
    }

    /// NOSPAWNEXPORT R1: each layout the history reader leaves to git is
    /// named, and a fallback inside the kernel's own git crate, which no
    /// mdkg-api site names, is refused as [`GitLayout::Other`]; neither
    /// starts a child (N1).
    #[test]
    fn in_process_only_names_each_history_layout_and_refuses_any_other_child() {
        for (file, layout) in [
            ("shallow", GitLayout::Shallow),
            ("info/grafts", GitLayout::Grafts),
            ("reftable", GitLayout::Reftable),
        ] {
            let f = StrictFixture::new();
            let common = f.repo.join(".git");
            if file == "reftable" {
                std::fs::create_dir(common.join(file)).unwrap();
            } else {
                std::fs::create_dir_all(common.join("info")).unwrap();
                std::fs::write(common.join(file), format!("{}\n", f.base)).unwrap();
            }
            let before = tally();
            let args = ["rev-list", "--end-of-options", &f.head];
            let refused = in_process_only(|| git_answer(&common, &args)).unwrap_err();
            assert_eq!(refused.layout, layout, "{file}");
            assert_eq!(refused.read, "rev-list");
            assert!(
                refused.to_string().contains("no git was started"),
                "{refused}"
            );
            let other = in_process_only(|| {
                mdkg_git::history::is_ancestor_in_common(&common, &f.base, &f.head)
            })
            .unwrap_err();
            assert_eq!(other.layout, GitLayout::Other, "{file}");
            assert_eq!(tally().0, before.0, "{file}: no child started");
        }
    }

    #[test]
    fn strict_git_reads_refuse_reftable_layout_without_spawning() {
        let f = StrictFixture::new();
        let common = f.repo.join(".git");
        // The reftable directory marks the unsupported storage layout.
        std::fs::create_dir(common.join("reftable")).unwrap();
        let before = tally();
        assert_unavailable(first_parent_ranges(&f.repo, &f.base, &f.head));
        assert_unavailable(tree_entries(&f.repo, &f.head));
        assert_unavailable(blob(&f.repo, &f.file_oid, STRICT_FILE.len()));
        assert_unavailable(committed_graph_config(&f.repo, "room"));
        assert_unavailable(read_in_process(
            &common,
            &["rev-list", "--end-of-options", &f.head],
        ));
        assert_eq!(tally(), before);
    }

    /// What git answers for `merge-base --is-ancestor a b`.
    fn git_is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
        fixture_git(dir, &["merge-base", "--is-ancestor", a, b]).0
    }

    /// STRICTGITREADS R1: abbreviated SHA resolution, literal ref lookup,
    /// ancestry and the code base ref, each read in-process with a spawn
    /// tally of zero, for an ordinary branch, an attached `@` ref, brace
    /// refs, an all-hex branch name and a shallow clone; each answer is
    /// git's own.
    fn strict_reads_start_no_git(format: &str) {
        let scratch =
            std::env::temp_dir().join(format!("mdkg-strict-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&scratch).unwrap();
        let scratch = scratch.canonicalize().unwrap();
        let dir = scratch.join("repo");
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| ok_git(&dir, args);
        git(&[
            "init",
            "-q",
            "-b",
            "main",
            "--template=",
            &format!("--object-format={format}"),
        ]);
        let commit = |message: &str| {
            git(&["commit", "-q", "--allow-empty", "-m", message]);
            git(&["rev-parse", "HEAD"])
        };
        let c: Vec<String> = (0..4).map(|i| commit(&format!("c{i}"))).collect();
        git(&["switch", "-q", "-c", "feature/attached@review"]);
        let attached = commit("attached");
        git(&["switch", "-q", "main"]);
        git(&["branch", "release{stable}", &c[1]]);
        git(&["branch", "release@stable", &c[2]]);
        // An all-hex branch named like another commit's abbreviation.
        let hex = c[1][..8].to_string();
        git(&["branch", &hex, &c[3]]);
        git(&["update-ref", "refs/remotes/origin/trunk", &c[2]]);
        git(&["tag", "-a", "-m", "t", "v1", &c[0]]);

        let before = tally();
        // Abbreviated SHAs: objects only, so the hex branch never wins.
        assert_eq!(commits_with_prefix(&dir, &hex).unwrap(), vec![c[1].clone()]);
        assert_eq!(
            commits_with_prefix(&dir, &attached[..7].to_ascii_uppercase()).unwrap(),
            vec![attached.clone()]
        );
        assert_eq!(
            commits_with_prefix(&dir, &c[3]).unwrap(),
            vec![c[3].clone()]
        );
        // Literal refs, `@` and braces included.
        for (full, want) in [
            ("refs/heads/main", Some(&c[3])),
            ("refs/heads/feature/attached@review", Some(&attached)),
            ("refs/heads/release{stable}", Some(&c[1])),
            ("refs/heads/release@stable", Some(&c[2])),
            (&format!("refs/heads/{hex}"), Some(&c[3])),
            ("refs/tags/v1", Some(&c[0])),
            ("refs/heads/missing", None),
            ("refs/heads/attached@review", None),
        ] {
            assert_eq!(ref_commit(&dir, full).unwrap().as_ref(), want, "{full}");
        }
        // Ancestry, against git's answers.
        let names = [
            c[0].as_str(),
            c[3].as_str(),
            attached.as_str(),
            "refs/heads/feature/attached@review",
            "refs/heads/release{stable}",
            "refs/tags/v1",
        ];
        let mut ours = Vec::new();
        for a in names {
            for b in names {
                ours.push(((a, b), is_ancestor(&dir, a, b).unwrap()));
            }
        }
        // The code base: main by default; a short remote-only name.
        assert_eq!(
            code_base_ref(&dir).unwrap().as_deref(),
            Some("refs/heads/main")
        );
        let env = GitEnv::new(&dir).unwrap();
        assert_eq!(env.commit_with_prefix(&hex).unwrap(), Some(c[1].clone()));
        assert_eq!(
            tally(),
            before,
            "{format}: no git for the ordinary repository"
        );
        // The tally sees a git the kernel starts: the fallback reads keep.
        let control = git_answer(
            &dir.join(".git"),
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                "HEAD",
            ],
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&control.stdout).trim(), c[3]);
        assert!(
            tally().0 > before.0 && tally().1 > before.1,
            "the control git is counted"
        );
        for ((a, b), answer) in ours {
            assert_eq!(answer, git_is_ancestor(&dir, a, b), "{format} {a} {b}");
        }
        git(&["config", "mdkg.mainRef", "origin/trunk"]);
        let before = tally();
        assert_eq!(
            code_base_ref(&dir).unwrap().as_deref(),
            Some("refs/remotes/origin/trunk")
        );
        git(&["config", "mdkg.mainRef", "feature/attached@review"]);
        assert_eq!(
            code_base_ref(&dir).unwrap().as_deref(),
            Some("refs/heads/feature/attached@review")
        );
        git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
        git(&["config", "mdkg.mainRef", "origin/trunk"]);
        assert_eq!(
            code_base_ref(&dir).unwrap().as_deref(),
            Some("refs/remotes/origin/trunk")
        );
        // A launcher's base ($MDKG_MAIN_REF, or a request's) never moves
        // or breaks the configured code base, however malformed (F3).
        git(&["config", "mdkg.mainRef", "main"]);
        for launcher in [Some("bad..ref@{1}"), Some("origin/trunk"), None] {
            assert_eq!(
                mdkg_git::with_main_ref(launcher, || code_base_ref(&dir))
                    .unwrap()
                    .as_deref(),
                Some("refs/heads/main"),
                "{launcher:?}"
            );
        }
        git(&["config", "mdkg.mainRef", "mdkg-graph"]);
        assert_eq!(
            code_base_ref(&dir).unwrap_err().code(),
            Code::GraphConfigInvalid,
            "the code base is never the graph ref"
        );
        git(&["config", "--unset", "mdkg.mainRef"]);
        assert_eq!(code_base_ref(&dir).unwrap(), None);
        assert_eq!(tally(), before, "{format}: no git for the code base");
        git(&["config", "--unset", "mdkg.graph.ref"]);

        // Refusals and usage errors, still with no git.
        let before = tally();
        for bad in ["HEAD", "main", "refs/heads/a..b", "refs/heads/x@{1}"] {
            let e = ref_commit(&dir, bad).unwrap_err();
            assert_eq!(e.code(), Code::UsageInvalidArguments, "{bad}");
        }
        let long = "a".repeat(65);
        for bad in ["abc", "xyz123", long.as_str()] {
            let e = commits_with_prefix(&dir, bad).unwrap_err();
            assert_eq!(e.code(), Code::UsageInvalidArguments, "{bad}");
        }
        let e = is_ancestor(&dir, "refs/heads/missing", &c[0]).unwrap_err();
        assert_eq!(e.code(), Code::HistoryUnknownCommit);
        let e = is_ancestor(&dir, &c[0][..7], &c[1]).unwrap_err();
        assert_eq!(e.code(), Code::UsageInvalidArguments);
        assert_eq!(tally(), before, "{format}: no git for a refusal");

        // A single-branch shallow clone of the attached branch, then
        // c[2] fetched shallow too: c[3], on the first boundary, has its
        // parent's object here, and still no parents as git reads it.
        let shallow = scratch.join("shallow");
        ok_git(
            &scratch,
            &[
                "clone",
                "-q",
                "--depth",
                "2",
                "--single-branch",
                "--branch",
                "feature/attached@review",
                &format!("file://{}", dir.display()),
                "shallow",
            ],
        );
        ok_git(
            &shallow,
            &[
                "fetch",
                "-q",
                "--depth",
                "1",
                "origin",
                "release@stable:refs/heads/old",
            ],
        );
        let boundary = std::fs::read_to_string(shallow.join(".git/shallow")).unwrap();
        assert!(boundary.contains(&c[3]), "{boundary}");
        let before = tally();
        assert_eq!(
            commits_with_prefix(&shallow, &attached[..9]).unwrap(),
            vec![attached.clone()]
        );
        assert_eq!(
            commits_with_prefix(&shallow, &c[2][..10]).unwrap(),
            vec![c[2].clone()]
        );
        // c[1] isn't fetched: no object, so no commit, and the all-hex
        // branch isn't here to stand in for it.
        assert!(commits_with_prefix(&shallow, &hex).unwrap().is_empty());
        assert_eq!(
            ref_commit(&shallow, "refs/heads/feature/attached@review")
                .unwrap()
                .as_ref(),
            Some(&attached)
        );
        assert_eq!(
            ref_commit(&shallow, "refs/remotes/origin/feature/attached@review")
                .unwrap()
                .as_ref(),
            Some(&attached)
        );
        assert_eq!(
            ref_commit(&shallow, "refs/heads/old").unwrap().as_ref(),
            Some(&c[2])
        );
        let pairs = [
            (c[3].as_str(), attached.as_str()),
            (attached.as_str(), c[3].as_str()),
            (c[2].as_str(), attached.as_str()),
            (c[2].as_str(), c[3].as_str()),
            ("refs/heads/old", "refs/heads/feature/attached@review"),
            (attached.as_str(), attached.as_str()),
        ];
        let ours: Vec<bool> = pairs
            .iter()
            .map(|(a, b)| is_ancestor(&shallow, a, b).unwrap())
            .collect();
        let e = is_ancestor(&shallow, &c[1], &attached).unwrap_err();
        assert_eq!(e.code(), Code::HistoryUnknownCommit, "c1 wasn't fetched");
        assert_eq!(
            code_base_ref(&shallow).unwrap().as_deref(),
            Some("refs/heads/main")
        );
        let shallow_env = GitEnv::new(&shallow).unwrap();
        assert_eq!(
            shallow_env.commit_with_prefix(&attached[..8]).unwrap(),
            Some(attached.clone())
        );
        assert_eq!(tally(), before, "{format}: no git in the shallow clone");
        for ((a, b), answer) in pairs.iter().zip(ours) {
            assert_eq!(
                answer,
                git_is_ancestor(&shallow, a, b),
                "{format} shallow {a} {b}"
            );
        }

        // Grafts and replace refs change what git reads as parents:
        // ancestry refuses, and the other reads still answer.
        let common = dir.join(".git");
        std::fs::create_dir_all(common.join("info")).unwrap();
        std::fs::write(common.join("info/grafts"), format!("{}\n", c[3])).unwrap();
        let before = tally();
        let e = is_ancestor(&dir, &c[0], &c[3]).unwrap_err();
        assert_eq!(e.code(), Code::HistoryUnreadable);
        assert_eq!(commits_with_prefix(&dir, &hex).unwrap(), vec![c[1].clone()]);
        assert_eq!(
            ref_commit(&dir, "refs/heads/main").unwrap().as_ref(),
            Some(&c[3])
        );
        assert_eq!(tally(), before, "{format}: no git with grafts");
        std::fs::remove_file(common.join("info/grafts")).unwrap();
        git(&["replace", "--graft", &c[3]]);
        let before = tally();
        let e = is_ancestor(&dir, &c[0], &c[3]).unwrap_err();
        assert_eq!(e.code(), Code::HistoryUnreadable);
        assert_eq!(tally(), before, "{format}: no git with replace refs");
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn strict_reads_start_no_git_in_sha1() {
        strict_reads_start_no_git("sha1");
    }

    #[test]
    fn strict_reads_start_no_git_in_sha256() {
        strict_reads_start_no_git("sha256");
    }

    /// F2: refs are read in the named worktree's context, per-worktree refs
    /// (`refs/worktree/...`, `refs/bisect/...`) that worktree's and shared
    /// refs the common folder's, as git reads them. F1: a checkout whose
    /// `core.worktree` names its own top, with an include, is read with no
    /// discovery and no git; a folder that's no repository refuses, still
    /// with no git.
    #[test]
    fn strict_reads_take_the_named_worktree_and_start_no_git() {
        let scratch =
            std::env::temp_dir().join(format!("mdkg-strict-wt-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&scratch).unwrap();
        let scratch = scratch.canonicalize().unwrap();
        let dir = scratch.join("repo");
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| ok_git(&dir, args);
        crate::test_git::init_with(&dir, "main", &["--template="]);
        let commit = |at: &Path, message: &str| {
            ok_git(at, &["commit", "-q", "--allow-empty", "-m", message]);
            ok_git(at, &["rev-parse", "HEAD"])
        };
        let c0 = commit(&dir, "c0");
        let c1 = commit(&dir, "c1");
        git(&["worktree", "add", "-q", "-b", "side", "linked", &c0]);
        let linked = dir.join("linked");
        let s1 = commit(&linked, "s1");
        // The same per-worktree names, different commits in each worktree;
        // and names only the linked worktree holds.
        git(&["update-ref", "refs/worktree/session", &c1]);
        ok_git(&linked, &["update-ref", "refs/worktree/session", &s1]);
        ok_git(&linked, &["update-ref", "refs/worktree/only-linked", &s1]);
        ok_git(&linked, &["update-ref", "refs/bisect/bad", &s1]);
        let names = [
            "refs/worktree/session",
            "refs/worktree/only-linked",
            "refs/bisect/bad",
            "refs/heads/main",
            "refs/heads/side",
        ];
        let before = tally();
        let mut refs_read = Vec::new();
        let mut ancestry = Vec::new();
        for at in [&dir, &linked] {
            for full in names {
                refs_read.push((at, full, ref_commit(at, full).unwrap()));
                for b in names {
                    ancestry.push((at, full, b, is_ancestor(at, full, b).ok()));
                }
            }
        }
        assert_eq!(tally(), before, "no git across worktrees");
        assert_eq!(
            ref_commit(&dir, "refs/worktree/session").unwrap().as_ref(),
            Some(&c1)
        );
        assert_eq!(
            ref_commit(&linked, "refs/worktree/session")
                .unwrap()
                .as_ref(),
            Some(&s1)
        );
        assert_eq!(ref_commit(&dir, "refs/worktree/only-linked").unwrap(), None);
        // Every answer is git's own, in the same worktree; a name the
        // worktree doesn't hold is an error, as git exits 128.
        let commit_in = |at: &Path, full: &str| {
            let spec = format!("{full}^{{commit}}");
            let (found, id) = fixture_git(at, &["rev-parse", "--verify", "--quiet", &spec]);
            found.then_some(id)
        };
        for (at, full, answer) in refs_read {
            assert_eq!(answer, commit_in(at, full), "{} {full}", at.display());
        }
        for (at, a, b, answer) in ancestry {
            let want = (commit_in(at, a).is_some() && commit_in(at, b).is_some())
                .then(|| git_is_ancestor(at, a, b));
            assert_eq!(answer, want, "{} {a} {b}", at.display());
        }

        // A checkout whose core.worktree names its own top, with an
        // include: every strict read answers, with no git.
        let odd = scratch.join("odd");
        std::fs::create_dir(&odd).unwrap();
        crate::test_git::init_with(&odd, "main", &["--template="]);
        let head = commit(&odd, "one");
        std::fs::write(scratch.join("extra.config"), "[core]\n\tfilemode = true\n").unwrap();
        ok_git(
            &odd,
            &["config", "core.worktree", &odd.display().to_string()],
        );
        ok_git(
            &odd,
            &[
                "config",
                "include.path",
                &scratch.join("extra.config").display().to_string(),
            ],
        );
        let before = tally();
        assert_eq!(
            code_base_ref(&odd).unwrap().as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(
            commits_with_prefix(&odd, &head[..8]).unwrap(),
            vec![head.clone()]
        );
        assert_eq!(
            ref_commit(&odd, "refs/heads/main").unwrap(),
            Some(head.clone())
        );
        assert!(is_ancestor(&odd, &head, "refs/heads/main").unwrap());
        assert_eq!(tally(), before, "no git for core.worktree and an include");

        // No repository at all: each read refuses, and no git starts.
        let none = scratch.join("none");
        std::fs::create_dir(&none).unwrap();
        let before = tally();
        let refusals = [
            code_base_ref(&none).unwrap_err(),
            commits_with_prefix(&none, &head[..8]).unwrap_err(),
            ref_commit(&none, "refs/heads/main").unwrap_err(),
            is_ancestor(&none, &head, &head).unwrap_err(),
        ];
        for e in refusals {
            assert_eq!(e.code(), Code::HistoryUnreadable, "{e}");
        }
        assert_eq!(tally(), before, "no git for a folder that's no repository");
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    /// Refs kept in a reftable, which gix can't read: every strict read
    /// refuses with `history.unreadable`, and no git is started.
    #[test]
    fn strict_reads_refuse_a_reftable_without_git() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-strict-rt-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        if !crate::test_git::try_init_with(&dir, "main", &["--ref-format=reftable"])
            .status
            .success()
        {
            // A git too old to write a reftable can't make the fixture.
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        ok_git(&dir, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let head = ok_git(&dir, &["rev-parse", "HEAD"]);
        let before = tally();
        let refusals = [
            commits_with_prefix(&dir, &head[..8]).unwrap_err(),
            ref_commit(&dir, "refs/heads/main").unwrap_err(),
            is_ancestor(&dir, &head, &head).unwrap_err(),
            code_base_ref(&dir).unwrap_err(),
        ];
        for e in refusals {
            assert_eq!(e.code(), Code::HistoryUnreadable, "{e}");
        }
        assert_eq!(tally(), before, "no git for a reftable");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn graph_record_selection_matches_git_without_starting_it() {
        let dir = std::env::temp_dir().join(format!("mdkg-recorded-{}", mdkg_format::Uuid7::now()));
        crate::test_git::init(&dir, "main");
        assert_eq!(
            std::fs::read_to_string(dir.join(".git/HEAD")).unwrap(),
            "ref: refs/heads/main\n"
        );
        let run = |args: &[&std::ffi::OsStr]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };
        let file = dir.join(".git/config");
        let included = dir.join("included");
        std::fs::write(&included, "[mdkg \"graph\"]\nref = refs/mdkg/graph\n").unwrap();
        let include = format!("[include]\npath = {}\n", included.display());
        for bytes in [
            b"".as_slice(),
            b"[mdkg \"graph\"]\nref =\n",
            b"[mdkg \"graph.abc\"]\nworktree = /unused\n",
            b"[mdkg \"GRAPH.abc\"]\nworktree = /unused\n",
            b"[mdkg \"graph.\"]\nworktree = /unused\n",
            b"[mdkg \"graph.abc\"]\nworktreeElse = ignored\n",
            b"[other]\nvalue = \xff\n[mdkg \"graph\"]\nref = refs/mdkg/graph\n",
            include.as_bytes(),
            b"[unterminated\n",
        ] {
            std::fs::write(&file, bytes).unwrap();
            let expected = run(&[
                "config".as_ref(),
                "--no-includes".as_ref(),
                "--file".as_ref(),
                file.as_os_str(),
                "--name-only".as_ref(),
                "--get-regexp".as_ref(),
                r"^mdkg\.graph\.(ref|.*\.worktree)$".as_ref(),
            ]);
            let before = mdkg_git::git_runs();
            let actual = graph_recorded(&dir);
            assert_eq!(mdkg_git::git_runs(), before);
            match expected.status.code() {
                Some(0) => assert_eq!(actual, Ok(true)),
                Some(1) => assert_eq!(actual, Ok(false)),
                _ => assert!(actual.is_err()),
            }
        }
        std::fs::remove_file(&file).unwrap();
        assert_eq!(graph_recorded(&dir), Ok(false));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Anchoring's main ref is the common config's `mdkg.mainRef`, else
    /// `main` (Opus's #6482, finding 1; the orchestrator on Terra's #6548,
    /// calls 2 and 3): it takes no environment, and a name git can't take
    /// as a branch is an error, never an absent main ref.
    #[test]
    fn anchoring_reads_only_the_configured_main_ref() {
        let dir = std::env::temp_dir().join(format!("mdkg-mainref-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).expect("dir");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}");
        };
        crate::test_git::init(&dir, "main");
        let common = dir.join(".git");
        let main_ref = || anchoring_main_ref(&common);
        assert_eq!(
            main_ref().expect("default").as_deref(),
            Some("refs/heads/main")
        );
        git(&["config", "mdkg.mainRef", "refs/heads/trunk"]);
        assert_eq!(
            main_ref().expect("configured").as_deref(),
            Some("refs/heads/trunk")
        );
        // A remote-tracking main is allowed now graph.ref separates the
        // refs (the orchestrator on #10737), in full or, when no local
        // branch has the name, as a bare name.
        git(&["config", "mdkg.mainRef", "refs/remotes/o/main"]);
        assert_eq!(
            main_ref().expect("remote").as_deref(),
            Some("refs/remotes/o/main")
        );
        // A bad name, revision syntax or a ref that's neither a local
        // branch nor a remote-tracking ref fails closed (Terra's #7598,
        // finding 3).
        for bad in ["bad..name", "@{-1}", "main@{u}", "refs/tags/x", "-x"] {
            git(&["config", "mdkg.mainRef", bad]);
            assert!(main_ref().is_err(), "{bad} fails closed");
        }
        // An absent main ref is positively absent: no anchoring on main.
        git(&["config", "mdkg.mainRef", "trunk"]);
        assert_eq!(
            object_at(&common, "refs/heads/trunk^{commit}").expect("read"),
            None
        );
        // The upstream follows the remote's fetch refspec (Terra's #7598,
        // finding 2), and none configured is none.
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ]);
        assert_eq!(configured_upstream(&common, "main").expect("none"), None);
        // Read in-process, with no git (NOWAVERCPT F1).
        assert_eq!(plain_upstream(&common, "main"), Some(None));
        git(&["remote", "add", "origin", "https://example.invalid/x.git"]);
        git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/tracked/*",
        ]);
        git(&["config", "branch.main.remote", "origin"]);
        git(&["config", "branch.main.merge", "refs/heads/main"]);
        assert_eq!(
            configured_upstream(&common, "main")
                .expect("mapped")
                .as_deref(),
            Some("refs/remotes/origin/tracked/main")
        );
        assert_eq!(
            plain_upstream(&common, "main"),
            Some(Some("refs/remotes/origin/tracked/main".into()))
        );
        // The local remote names the merge ref itself; what the plain read
        // can't tell (two refspecs mapping it, a remote with no refspec
        // mapping it, a capital) is git's, which still answers.
        git(&["config", "branch.main.remote", "."]);
        assert_eq!(
            plain_upstream(&common, "main"),
            Some(Some("refs/heads/main".into()))
        );
        git(&["config", "branch.main.remote", "origin"]);
        git(&[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/only-main",
        ]);
        assert_eq!(plain_upstream(&common, "main"), None);
        // NOSPAWNEXPORT R1: in the no-spawn scope, that's unanswered.
        let before = tally();
        assert_eq!(
            in_process_only(|| configured_upstream(&common, "main")).unwrap_err(),
            Unanswered {
                layout: GitLayout::Upstream,
                read: "main's upstream".into(),
            }
        );
        assert_eq!(tally(), before);
        assert_eq!(
            configured_upstream(&common, "main")
                .expect("git answers")
                .as_deref(),
            Some("refs/remotes/origin/tracked/main")
        );
        git(&["config", "--unset-all", "remote.origin.fetch"]);
        git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/tracked/*",
        ]);
        assert_eq!(plain_upstream(&common, "Main"), None);
        // A bare name no local branch has, held by a remote-tracking ref,
        // names that ref; one a local branch has stays local.
        git(&["update-ref", "refs/remotes/o/trunk", "HEAD"]);
        git(&["config", "mdkg.mainRef", "o/trunk"]);
        assert_eq!(
            main_ref().expect("bare remote").as_deref(),
            Some("refs/remotes/o/trunk")
        );
        git(&["config", "mdkg.mainRef", "main"]);
        assert_eq!(
            main_ref().expect("bare local").as_deref(),
            Some("refs/heads/main")
        );
        // In ref mode, g-core's `resolve().main_ref`: the config value
        // only, so unset is no code base, never `main`.
        git(&["config", "mdkg.graph.ref", "refs/heads/graph"]);
        git(&["config", "mdkg.mainRef", "o/trunk"]);
        assert_eq!(
            main_ref().expect("ref mode").as_deref(),
            Some("refs/remotes/o/trunk")
        );
        git(&["config", "--unset", "mdkg.mainRef"]);
        assert_eq!(main_ref().expect("unset"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Terra's code review #10357, minor 2: once read, an env's git answers
    /// for full ids are kept, so the settle's evaluation inside the
    /// transaction spawns no git for what `warm` read; an abbreviated id
    /// or a ref is read again every time.
    #[test]
    fn an_envs_git_answers_for_full_ids_are_read_once() {
        let dir = std::env::temp_dir().join(format!("mdkg-gitmemo-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(dir.join(".mdkg")).expect("dir");
        let dir = std::fs::canonicalize(dir).expect("canonical");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::write(
            dir.join(".mdkg/config.json"),
            r#"{"schema_version": 3, "format_version": "0.7", "work": {"location": "git"}}"#,
        )
        .expect("config");
        crate::test_git::init(&dir, "main");
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        let one = git(&["rev-parse", "HEAD"]);
        std::fs::write(dir.join("a.txt"), "a\n").expect("file");
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "two"]);
        let two = git(&["rev-parse", "HEAD"]);
        let mut env = GitEnv::new(&dir).expect("env");
        let read = |env: &GitEnv| {
            let entry = env
                .tree_entry(&two, "a.txt")
                .expect("entry")
                .expect("a.txt");
            let oid = entry
                .split('\t')
                .next()
                .and_then(|h| h.split(' ').nth(2))
                .expect("oid");
            (
                entry.clone(),
                env.blob(oid).expect("blob"),
                env.contains(&one, &two).expect("contains"),
                env.diff_paths(&one, &two).expect("diff"),
                env.range_commits(&one, &two, false).expect("range"),
                env.commit_paths(&two).expect("paths"),
                env.latest_heads(std::slice::from_ref(&one), &two)
                    .expect("heads"),
            )
        };
        let first = read(&env);
        assert_eq!(first.1, b"a\n");
        assert!(first.2);
        // With git gone from under it, the env answers from what it read.
        env.common = dir.join("no-such-common-dir");
        assert_eq!(read(&env), first);
        assert!(
            env.tree_entry("HEAD", "a.txt").is_err(),
            "a ref is read again"
        );
        assert!(env.contains(&one[..12], &two).is_err(), "so is a short id");
        std::fs::remove_dir_all(&dir).ok();
    }
}
