//! The hooks' reads against the real repository (P2CLI-HOST-B, moved
//! from the CLI): the actor's unread mail, its leases, and the shared
//! records under the git folder. What the kernel doesn't read itself, the
//! process's own inputs and the launcher's records, comes from the
//! [`Host`] that runs the hook.

use std::cell::{Cell, OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mdkg_coord::Status;
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::look::{Look, LookError, LookQuery, Seen};
use mdkg_coord_sqlite::mail::InboxQuery;
use mdkg_format::Code;

use crate::GraphError;
use crate::hook::builtins::{
    AuditFingerprint, AuditRefusal, Changes, Finished, Holds, Lease, MailSource, Reached, Reminded,
    TurnClaim, TurnClaims,
};
use crate::hook::mail::Mail;
use crate::leases::inputs::Inputs;
use crate::leases::repo::{Repo, normalize};
use serde_json::Value;

pub use mdkg_git::Budget;

/// What a hook's reads take from the process that runs them: its own
/// inputs (git's config files, the merge driver, the caller and its
/// clock), which the kernel never reads from the environment, and the
/// launcher's records, which the kernel doesn't read. The CLI is the host.
pub trait Host {
    /// The repository at `root`, opened with the host's git config files
    /// and merge driver.
    fn open(&self, root: &Path) -> Result<Repo, GraphError>;
    /// The coordinator store of `repo`, created with the host's lease
    /// length.
    fn store(&self, repo: &Repo) -> Result<Store, GraphError>;
    /// The lease inputs for `actor`, captured at the host's edge.
    fn inputs(&self, actor: Option<String>) -> Inputs;
    /// The host's clock, in milliseconds since the epoch.
    fn clock(&self) -> fn() -> u64;
    /// The stop audit's checkout budget: the host's per-machine setting
    /// ([`crate::host::checkout_budget`] reads the machine profile's),
    /// [`Budget::DEFAULT`] where it has none; an error when the
    /// setting can't be read.
    fn budget(&self) -> Result<Budget, String>;
    /// The actor's committed wake kinds, from the graph authority's agent
    /// definitions: `None` for no filter.
    fn wake_kinds(&self, root: &Path, actor: &str) -> Result<Option<Vec<String>>, String>;
}

/// The repository's git common dir, where the hooks' records live: `None`
/// when the repository at `root` can't be opened or git can't say.
pub fn common_dir(host: &dyn Host, root: &Path) -> Option<PathBuf> {
    let repo = host.open(root).ok()?;
    mdkg_coord_sqlite::git::common_dir(&repo.top).ok()
}

/// The hooks' reads for one actor in one repository.
pub struct Live<'a> {
    pub root: PathBuf,
    pub actor: String,
    /// The agent's folder, which its relative paths start from.
    pub cwd: Option<PathBuf>,
    /// The repository's git common dir, asked of git once per hook call:
    /// `wait` reads its records on every look.
    pub common: OnceCell<Option<PathBuf>>,
    /// The process the hook runs in.
    pub host: &'a dyn Host,
}

impl std::fmt::Debug for Live<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live")
            .field("root", &self.root)
            .field("actor", &self.actor)
            .field("cwd", &self.cwd)
            .field("common", &self.common)
            .finish_non_exhaustive()
    }
}

impl<'a> Live<'a> {
    pub fn new(host: &'a dyn Host, root: PathBuf, actor: String, cwd: Option<PathBuf>) -> Self {
        Self {
            root,
            actor,
            cwd,
            common: OnceCell::new(),
            host,
        }
    }
}

impl MailSource for Live<'_> {
    fn wake_kinds(&self) -> Result<Option<Vec<String>>, String> {
        self.host.wake_kinds(&self.root, &self.actor)
    }
    /// Read as `msg inbox` reads it, the actor's own mailbox and the roles
    /// it holds, straight from the store, whose `inbox()` marks nothing as
    /// shown (lane 2): a hook names messages and never shows a body.
    fn unread(&self) -> Result<Vec<Mail>, String> {
        let repo = self
            .host
            .open(&self.root)
            .map_err(|e| e.diagnostic.message)?;
        let mut store = self.host.store(&repo).map_err(|e| e.diagnostic.message)?;
        let now = (self.host.clock())();
        let state = store.coordinator().map_err(|e| e.to_string())?;
        let mut mailboxes = vec![self.actor.clone()];
        mailboxes.extend(
            state
                .leases()
                .filter(|l| {
                    l.owner == self.actor
                        && l.confirmed
                        && l.status == Status::Active
                        && l.deadline > now
                        && l.scope.as_str().starts_with("role:")
                })
                .map(|l| l.scope.as_str().to_string()),
        );
        let q = InboxQuery {
            mailboxes,
            room: None,
            kinds: Vec::new(),
            room_kinds: Vec::new(),
            after: None,
            all: false,
            limit: None,
            now_ms: now,
            ..InboxQuery::default()
        };
        let inbox = store.inbox(&q).map_err(|e| e.to_string())?;
        Ok(inbox
            .messages
            .into_iter()
            .map(|m| Mail {
                own_reply: crate::hook::mail::own_reply(
                    &m.kind,
                    &m.reference_ids,
                    &self.actor,
                    |id| store.message(id, now).ok().map(|r| r.sender),
                ),
                seq: m.seq,
                kind: m.kind,
                sender: m.sender,
                room: m.room,
            })
            .collect())
    }
}

/// `wait`'s mail, read by a pure look at the store ([`Look`]) on each
/// doorbell ring or poll: the store is found once, from the common dir,
/// and a look opens no repository, starts no git and reads no coordinator
/// state. Unread as `Live` reads it: the actor's own mailbox and the
/// roles it holds when the look runs.
pub struct Rung<'a> {
    live: &'a Live<'a>,
    /// The coordinator store the doorbell rings for.
    pub store: PathBuf,
    look: RefCell<Look>,
    /// Whether the last look found mail. A role ends by time, with no
    /// commit, so a look that finds the store unchanged reads that mail
    /// again with the roles held then, instead of reusing it.
    had_mail: Cell<bool>,
}

impl std::fmt::Debug for Rung<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rung")
            .field("store", &self.store)
            .field("had_mail", &self.had_mail)
            .finish_non_exhaustive()
    }
}

impl MailSource for Rung<'_> {
    fn wake_kinds(&self) -> Result<Option<Vec<String>>, String> {
        self.live.wake_kinds()
    }

    fn unread(&self) -> Result<Vec<Mail>, String> {
        let now = (self.live.host.clock())();
        let q = InboxQuery {
            mailboxes: Vec::new(),
            room: None,
            kinds: Vec::new(),
            room_kinds: Vec::new(),
            after: None,
            all: false,
            limit: None,
            now_ms: now,
            ..InboxQuery::default()
        };
        let selection = LookQuery {
            actor: &self.live.actor,
            mailbox: None,
            senders: &[],
            query: &q,
        };
        let mut look = self.look.borrow_mut();
        let looked = (|| {
            let mut seen = look.look(&selection, now)?;
            // A store replaced or restored: the next look opens it again.
            if matches!(seen, Seen::Reset) {
                seen = look.look(&selection, now)?;
            }
            // Mail the last look found, read again: a role held then may
            // have ended since with no commit. Opened again, the look
            // reads, resolving the roles held now.
            if matches!(seen, Seen::Unchanged) && self.had_mail.get() {
                look.close();
                seen = look.look(&selection, now)?;
            }
            Ok::<_, LookError>(seen)
        })();
        let inbox = match looked {
            Ok(Seen::Mail(inbox)) => inbox,
            // No commit since a look that found nothing: still nothing.
            Ok(Seen::Unchanged | Seen::Nothing | Seen::Reset) => {
                self.had_mail.set(false);
                return Ok(Vec::new());
            }
            // A store to upgrade, or a hot journal: a read-only look
            // can't, so this look reads through
            // a writable open that upgrades or recovers it. The next look
            // opens the store again.
            Err(LookError::Upgrade { .. } | LookError::Recovery(_)) => {
                look.close();
                self.had_mail.set(false);
                return self.live.unread();
            }
            Err(e) => {
                self.had_mail.set(false);
                return Err(e.to_string());
            }
        };
        // Opened only for a note that replies, to name its sender.
        let mut reader: Option<Store> = None;
        let mut mail = Vec::with_capacity(inbox.messages.len());
        for m in inbox.messages {
            let own_reply =
                crate::hook::mail::own_reply(&m.kind, &m.reference_ids, &self.live.actor, |id| {
                    if reader.is_none() {
                        reader = Store::open_read_only(&self.store).ok().flatten();
                    }
                    reader.as_mut()?.message(id, now).ok().map(|r| r.sender)
                });
            mail.push(Mail {
                own_reply,
                seq: m.seq,
                kind: m.kind,
                sender: m.sender,
                room: m.room,
            });
        }
        self.had_mail.set(!mail.is_empty());
        Ok(mail)
    }
}

/// A path as the disk has it: its longest existing part resolved, links
/// followed, and the rest, which doesn't exist yet, as written. A host
/// checking a room root or an edit path can resolve it as [`place`] does,
/// after joining relative paths and normalizing `.` and `..`.
pub fn on_disk(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    while std::fs::symlink_metadata(&existing).is_err() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut out = std::fs::canonicalize(&existing).unwrap_or(existing);
    for part in rest.into_iter().rev() {
        out.push(part);
    }
    out
}

/// A hook's path as written: a relative one from the event's folder
/// `cwd`, or from `root` when the event names none.
fn requested(root: &Path, cwd: Option<&Path>, path: &str) -> PathBuf {
    let p = Path::new(path);
    match cwd {
        Some(cwd) if p.is_relative() => cwd.join(p),
        _ if p.is_relative() => root.join(p),
        _ => p.to_path_buf(),
    }
}

/// Where an edited path is, as the lease rules check it ([`place`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placed {
    /// Git's own folder: a worktree's `.git`, the folder a linked
    /// worktree's `.git` file names, or the repository's common dir.
    GitAdmin,
    /// In no worktree of the repository.
    External,
    /// In a worktree of the repository, as its lease scope there. `root`
    /// is where the lease is asked: the `root` placed from when the path
    /// is in that root's own worktree, else the top of the repository's
    /// worktree that holds it (a lease is the repository's, whatever
    /// checkout claimed it).
    Scope { root: PathBuf, scope: String },
}

/// Where `path`, edited from an event in `cwd` (`None`: none named), is for
/// the repository of the graph at `root`: joined to `cwd` (else `root`)
/// when relative, `.` and `..` resolved, its longest existing part
/// resolved on disk with links followed; then git's own folder, a scope
/// in the worktree holding it (the deepest, when one sits in another,
/// whether listed or discovered on disk), or external. `open` opens the
/// repository at a root with the host's inputs ([`Host::open`]): `root`
/// first, then the holding worktree when it's another.
pub fn place(
    open: &dyn Fn(&Path) -> Result<Repo, GraphError>,
    root: &Path,
    cwd: Option<&Path>,
    path: &str,
) -> Result<Placed, GraphError> {
    let repo = open(root)?;
    let abs = on_disk(&normalize(&requested(root, cwd, path)));
    let common = mdkg_coord_sqlite::git::common_dir(&repo.top)
        .ok()
        .and_then(|c| std::fs::canonicalize(c).ok());
    let mut tops = mdkg_coord_sqlite::git::worktrees(&repo.top).unwrap_or_default();
    tops.push(repo.top.clone());
    let tops: Vec<PathBuf> = tops
        .into_iter()
        .map(|t| std::fs::canonicalize(&t).unwrap_or(t))
        .collect();
    if common.as_ref().is_some_and(|c| abs.starts_with(c))
        || tops.iter().any(|t| abs.starts_with(t.join(".git")))
    {
        return Ok(Placed::GitAdmin);
    }
    // The worktree holding it, the deepest when one sits in another.
    // The list can miss a main checkout made with --separate-git-dir
    // under another name, so check the path's own repository too.
    let found = tops
        .iter()
        .filter(|t| abs.starts_with(t))
        .max_by_key(|t| t.components().count())
        .cloned();
    let top = match (found, common.as_deref()) {
        (Some(top), _) => top,
        (None, Some(common)) => {
            let Some(dir) = abs.ancestors().find(|dir| dir.is_dir()) else {
                return Ok(Placed::External);
            };
            match mdkg_git::discover::worktree_in_common(dir, common)
                .map_err(crate::store::git_error)?
            {
                Some(top) => top,
                None => return Ok(Placed::External),
            }
        }
        (None, None) => return Ok(Placed::External),
    };
    let here = std::fs::canonicalize(&repo.top).unwrap_or_else(|_| repo.top.clone());
    let (owner, root) = if top == here {
        (repo, root.to_path_buf())
    } else {
        (open(&top)?, top)
    };
    match owner.path_target(&abs.to_string_lossy()) {
        Ok(t) => Ok(Placed::Scope {
            root,
            scope: t.scope.as_str().to_string(),
        }),
        Err(e) if e.diagnostic.code == Code::UsagePathOutsideWorktree => Ok(Placed::GitAdmin),
        Err(e) => Err(e),
    }
}

impl Live<'_> {
    /// Whether the actor holds a lease covering a canonical scope, as
    /// `holds` answers it ([`crate::leases::holds::check_at`]).
    fn held(&self, root: &Path, scope: &str) -> Result<Lease, String> {
        let report = crate::leases::holds::check_at(
            root,
            &self.host.inputs(Some(self.actor.clone())),
            scope,
            None,
            self.host.clock(),
            &mut Vec::new(),
        )
        .map_err(|e| e.diagnostic.message)?;
        match report.data {
            Some(d) if d.holds => Ok(Lease::Held),
            Some(_) => Ok(Lease::Unheld(scope.to_string())),
            None => Err(report
                .diagnostics
                .first()
                .map_or_else(|| "no answer".to_string(), |d| d.message.clone())),
        }
    }

    fn common(&self) -> Option<PathBuf> {
        self.common
            .get_or_init(|| common_dir(self.host, &self.root))
            .clone()
    }
}

impl Holds for Live<'_> {
    /// The lease covering a path: through this worktree's own scope when
    /// it's here; through the sibling worktree's when it's in another of
    /// the repository's (a lease is the repository's, whatever checkout it
    /// was claimed from); refused in git's own folder, a checkout's `.git`
    /// or the common dir; external anywhere else.
    fn lease(&self, path: &str) -> Result<Lease, String> {
        let open = |root: &Path| self.host.open(root);
        match place(&open, &self.root, self.cwd.as_deref(), path)
            .map_err(|e| e.diagnostic.message)?
        {
            Placed::GitAdmin => Ok(Lease::GitAdmin),
            Placed::External => Ok(Lease::External),
            Placed::Scope { root, scope } => self.held(&root, &scope),
        }
    }
}

impl Changes for Live<'_> {
    /// The kernel's audit ([`crate::leases::audit`]), the one every host
    /// runs: the worktree's changes read in process under the host's
    /// budget, then each changed path's own lease, by the path itself, never
    /// through a link to its target (review of b02b639): a link is its own
    /// file.
    fn unleased(&self) -> Result<Vec<String>, AuditRefusal> {
        // A setting that can't be read is the audit's refusal, never the
        // default in its place.
        let budget = self.host.budget().map_err(|_| AuditRefusal {
            kind: "budget_setting",
            text: "the machine profile's checkout budget can't be read",
        })?;
        let inputs = self.host.inputs(Some(self.actor.clone()));
        crate::leases::audit(&self.root, &inputs, self.host.clock(), &budget)
            .map_err(|e| e.refusal())
    }
}

/// A worktree's own entries' leases, by the path git reports (a staged
/// file, say), never through a link to its target: a link is its own
/// file, whatever it points at.
#[derive(Debug)]
pub struct Entries<'a>(pub &'a Live<'a>);

impl Holds for Entries<'_> {
    fn lease(&self, path: &str) -> Result<Lease, String> {
        self.0.held(&self.0.root, path)
    }
}

impl Reminded for Live<'_> {
    fn last(&self, session: &str) -> u64 {
        self.common().map_or(0, |c| {
            crate::hook::mail::reminded_through(&c, &self.actor, session)
        })
    }

    fn claim(&self, session: &str, seq: u64) -> bool {
        self.common()
            .is_some_and(|c| crate::hook::mail::claim_reminder(&c, &self.actor, session, seq))
    }

    fn confirm(&self, session: &str, seq: u64) -> Result<bool, String> {
        let common = self
            .common()
            .ok_or_else(|| "can't find the reminder store".to_string())?;
        crate::hook::mail::confirm_reminder(&common, &self.actor, session, seq)
            .map_err(|e| e.to_string())
    }

    fn claim_audit(&self, session: &str, fingerprint: AuditFingerprint) -> Result<bool, String> {
        let common = self.common().ok_or("can't find the audit record")?;
        crate::hook::mail::claim_audit(&common, &self.actor, session, fingerprint)
            .map_err(|e| e.to_string())
    }

    fn claim_done(&self, session: &str, fingerprint: u64) -> bool {
        self.common()
            .is_some_and(|c| crate::hook::mail::claim_done(&c, &self.actor, session, fingerprint))
    }
}

impl Finished for Live<'_> {
    /// From the coordinator: the actor's latest `done` is its newest node
    /// lease that a commit ended; the leases still held are its active
    /// path leases (never a role, a turn or a node).
    fn held_after_done(&self, since_ms: u64) -> Result<Option<(u64, Vec<String>)>, String> {
        let repo = self
            .host
            .open(&self.root)
            .map_err(|e| e.diagnostic.message)?;
        let store = self.host.store(&repo).map_err(|e| e.diagnostic.message)?;
        let state = store.coordinator().map_err(|e| e.to_string())?;
        let now = (self.host.clock())();
        Ok(
            crate::leases::model::held_after_done(&state, &self.actor, since_ms, now).map(
                |(done, held)| {
                    let mut held: Vec<String> =
                        held.iter().map(|l| l.scope.as_str().to_string()).collect();
                    held.sort();
                    held.dedup();
                    (done, held)
                },
            ),
        )
    }
}

impl TurnClaims for Live<'_> {
    fn turn_claims(&self) -> Result<Vec<TurnClaim>, String> {
        let repo = self
            .host
            .open(&self.root)
            .map_err(|e| e.diagnostic.message)?;
        let store = self.host.store(&repo).map_err(|e| e.diagnostic.message)?;
        let state = store.coordinator().map_err(|e| e.to_string())?;
        let now = (self.host.clock())();
        Ok(
            crate::leases::turn::claimed_in_turn(&state, &self.actor, now)
                .into_iter()
                .filter_map(|l| {
                    Some(TurnClaim {
                        scope: l.scope.as_str().to_string(),
                        id: crate::leases::turn::node_id(l)?.to_string(),
                    })
                })
                .collect(),
        )
    }

    fn scope_of(&self, path: &str) -> Option<String> {
        let repo = self.host.open(&self.root).ok()?;
        let abs = on_disk(&normalize(&requested(
            &self.root,
            self.cwd.as_deref(),
            path,
        )));
        let abs = abs.to_string_lossy();
        // A profile C node lives in the store's work folder under `.git`,
        // leased by its named scope (`node:<uuid>`), which no path names.
        if let Some(scope) = repo.store_scope(&abs) {
            return Some(scope.as_str().to_string());
        }
        repo.path_target(&abs)
            .ok()
            .map(|t| t.scope.as_str().to_string())
    }

    fn message(&self, path: &str) -> Option<String> {
        use std::io::Read as _;
        // A commit message is small: read at most 1 MiB of it.
        let mut text = String::new();
        std::fs::File::open(requested(&self.root, self.cwd.as_deref(), path))
            .ok()?
            .take(1 << 20)
            .read_to_string(&mut text)
            .ok()?;
        Some(text)
    }
}

/// A session's wait, held while it runs: an OS lock on an open file, which
/// the kernel releases when this process ends however it ends, so a crash
/// leaves nothing stale to recover and no two waits hold it at once.
#[derive(Debug)]
pub struct Waiting(#[allow(dead_code)] std::fs::File);

impl Live<'_> {
    /// Takes the session's wait and opens its mail source for the same
    /// repository. Returns nothing if the session can't take the lock.
    pub fn waiting(&self, session: &str) -> Option<(Waiting, Rung<'_>)> {
        let common = self.common()?;
        let dir = mdkg_session::hooks::dir(&common).join("waiting");
        std::fs::create_dir_all(&dir).ok()?;
        let name: String = format!("{}-{session}", self.actor)
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '%'
                }
            })
            .take(160)
            .collect();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{name}.lock")))
            .ok()?;
        #[expect(
            clippy::disallowed_methods,
            reason = "serializes wake processing for this hook"
        )]
        file.try_lock().ok()?;
        let store = mdkg_coord_sqlite::git::store_in(&common);
        let source = Rung {
            live: self,
            look: RefCell::new(Look::new(&store)),
            store,
            had_mail: Cell::new(false),
        };
        Some((Waiting(file), source))
    }
}

/// A routed checkout's hook reads (REACHHOOKS): asked of the machine that
/// owns its graph's store over the checkout's reach transport
/// ([`crate::reach::Link`], the one `Transport` spawn site), as the actor
/// and read-only, so the owner neither creates nor changes its store for
/// them (review 1 F2). The hook has one budget, the rule's timeout, from
/// when it began: each call gets what's left of it (F3). One link serves
/// every call of the hook, and once a call has lost it (no answer in time,
/// a transport that exited or couldn't start), every later call fails at
/// once, starting nothing. A reach that can't be used fails every read, so
/// no hook reads the store behind a broken route.
pub struct Reaching<'a> {
    live: &'a Live<'a>,
    route: Result<crate::reach::Route, String>,
    link: RefCell<Option<crate::reach::Link>>,
    /// Why the owner was lost, once it was.
    lost: RefCell<Option<String>>,
    /// When the hook began, which its one budget counts from.
    began: Instant,
}

impl std::fmt::Debug for Reaching<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reaching")
            .field("route", &self.route)
            .field("lost", &self.lost)
            .finish_non_exhaustive()
    }
}

impl<'a> Reaching<'a> {
    /// The checkout of the graph at `root`, as `live` reads it, when it's
    /// routed: a route ([`crate::reach::route`]), or a reach config that
    /// can't be used. `None` when its store is here.
    pub fn of(live: &'a Live<'a>, root: &Path) -> Option<Self> {
        let route = match crate::reach::route(root) {
            Ok(None) => return None,
            Ok(Some(route)) => Ok(route),
            Err(e) => Err(e.diagnostic.message),
        };
        Some(Self {
            live,
            route,
            link: RefCell::new(None),
            lost: RefCell::new(None),
            began: Instant::now(),
        })
    }

    /// `op` with `body` on the owner, read-only, answered within what's
    /// left of the hook's `budget`: its data, or why there's none (a
    /// refusal, a link that didn't start or was lost, the budget spent, an
    /// answer not in time).
    fn call(&self, op: &str, body: Value, budget: Duration) -> Result<Value, String> {
        data(self.answer(op, body, budget)?)
    }

    /// [`Reaching::call`]'s report from the owner, refusals included; an
    /// `Err` when there's no answer, which loses the owner.
    fn answer(&self, op: &str, body: Value, budget: Duration) -> Result<crate::Report, String> {
        let route = self.route.as_ref().map_err(Clone::clone)?;
        if let Some(why) = self.lost.borrow().as_ref() {
            return Err(why.clone());
        }
        let left = budget.saturating_sub(self.began.elapsed());
        if left.is_zero() {
            return Err(self.lose("the hook's timeout was spent".into()));
        }
        let spec = crate::registry::find(op).ok_or_else(|| format!("this build has no {op}"))?;
        let mut link = self.link.borrow_mut();
        let link = match &mut *link {
            Some(link) => link,
            None => match crate::reach::Link::open(route) {
                Ok(opened) => link.insert(opened),
                Err(e) => return Err(self.lose(e.diagnostic.message)),
            },
        };
        let how = crate::reach::Calling {
            actor: Some(&self.live.actor),
            read_only: true,
            interface: crate::reach::Interface::Cli,
        };
        let report = link.call_within(spec, body, &how, left);
        if report.failure.is_some() && !link.alive() {
            let why = report
                .diagnostics
                .first()
                .map_or_else(|| "no answer".to_owned(), |d| d.message.clone());
            return Err(self.lose(why));
        }
        Ok(report)
    }

    /// Records the owner as lost, for every later call: `why`.
    fn lose(&self, why: String) -> String {
        *self.lost.borrow_mut() = Some(why.clone());
        why
    }

    /// Whether the owner says the actor holds a lease covering `scope` on
    /// the branch the worktree at `at` has checked out, as a local check
    /// asks it (review 1 F1); detached when it has none.
    fn held(&self, scope: &str, at: &Path, budget: Duration) -> Result<Lease, String> {
        let body = match crate::leases::engine::checked_out_branch(at) {
            Some(branch) => serde_json::json!({"scope": scope, "branch": branch}),
            None => serde_json::json!({"scope": scope, "detached": true}),
        };
        let data = self.call("lease.holds", body, budget)?;
        match data.get("holds").and_then(Value::as_bool) {
            Some(true) => Ok(Lease::Held),
            Some(false) => Ok(Lease::Unheld(scope.to_owned())),
            None => Err("the owner's answer names no lease".into()),
        }
    }
}

impl Reached for Reaching<'_> {
    /// As [`Live`]'s: `msg inbox` on the owner, marking nothing shown.
    /// A note's `own_reply` isn't asked for: the notice doesn't read it.
    /// An owner with no store yet has no mail (review 2 F2). The read-only
    /// refusal also covers stores that need an upgrade or crash recovery,
    /// so check the exact missing-store diagnostic.
    fn unread(&self, budget: Duration) -> Result<Vec<Mail>, String> {
        let report = self.answer("msg.inbox", serde_json::json!({"no_mark": true}), budget)?;
        let no_store = report.failure.is_some()
            && report.diagnostics.first().is_some_and(|d| {
                d.code == Code::StoreReadOnly && d.message == crate::mail::reads::NO_STORE_READ_ONLY
            });
        if no_store {
            return Ok(Vec::new());
        }
        let data = data(report)?;
        let inbox: crate::mail::InboxData =
            serde_json::from_value(data).map_err(|e| format!("the owner's inbox: {e}"))?;
        Ok(inbox
            .messages
            .into_iter()
            .map(|m| Mail {
                seq: m.seq,
                kind: m.kind,
                sender: m.sender,
                room: m.channel.or(m.room),
                own_reply: false,
            })
            .collect())
    }

    /// Placed here as [`Live`]'s is, since the path is this checkout's;
    /// then `holds` on the owner for its scope, on the branch of the
    /// worktree holding it.
    fn lease(&self, path: &str, budget: Duration) -> Result<Lease, String> {
        let open = |root: &Path| self.live.host.open(root);
        match place(&open, &self.live.root, self.live.cwd.as_deref(), path)
            .map_err(|e| e.diagnostic.message)?
        {
            Placed::GitAdmin => Ok(Lease::GitAdmin),
            Placed::External => Ok(Lease::External),
            Placed::Scope { root, scope } => self.held(&scope, &root, budget),
        }
    }
}

/// An owner's report as its data, or why it has none.
fn data(report: crate::Report) -> Result<Value, String> {
    match (report.failure, report.data) {
        (None, Some(data)) => Ok(data),
        _ => Err(report
            .diagnostics
            .first()
            .map_or_else(|| "no answer".to_owned(), |d| d.message.clone())),
    }
}

/// [`Entries`] on a routed checkout: each entry's lease asked of the
/// owner by the path git reports, on the branch of the worktree `at` (a
/// git hook's), all within the hook's one budget.
#[derive(Debug)]
pub struct ReachedEntries<'a> {
    pub reaching: &'a Reaching<'a>,
    pub at: &'a Path,
    pub budget: Duration,
}

impl Holds for ReachedEntries<'_> {
    fn lease(&self, path: &str) -> Result<Lease, String> {
        self.reaching.held(path, self.at, self.budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch folder holding a repository's checkout at `top`, removed
    /// when dropped.
    struct Scratch {
        dir: PathBuf,
        top: PathBuf,
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// git with no global or system config: the test reads none of the
    /// machine's.
    fn git(at: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(at)
            .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    /// A checkout with `src/lib.rs` and `README.md`, committed on `main`;
    /// with `separate`, its git folder lives beside it under another name.
    fn checkout(separate: bool) -> Scratch {
        let dir = std::env::temp_dir().join(format!("mdkg-place-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).expect("dir");
        let dir = std::fs::canonicalize(dir).expect("canonical");
        let top = dir.join("top");
        write(&top.join("src/lib.rs"), "// lib\n");
        write(&top.join("README.md"), "hi\n");
        let store = dir.join("store").to_string_lossy().into_owned();
        let options: &[&str] = if separate {
            &["--separate-git-dir", &store]
        } else {
            &[]
        };
        crate::test_git::init_with(&top, "main", options);
        git(&top, &["add", "-A"]);
        git(&top, &["commit", "-qm", "init"]);
        Scratch { dir, top }
    }

    fn worktree(from: &Path, at: &Path, branch: &str) -> PathBuf {
        let at_text = at.to_string_lossy().into_owned();
        git(
            from,
            &["worktree", "add", "-q", "-b", branch, &at_text, "main"],
        );
        std::fs::canonicalize(at).expect("canonical")
    }

    fn placed(root: &Path, cwd: Option<&Path>, path: &str) -> Placed {
        let open = |r: &Path| Repo::open(r, None, None);
        place(&open, root, cwd, path).expect("placed")
    }

    fn scope(root: &Path, scope: &str) -> Placed {
        Placed::Scope {
            root: root.to_path_buf(),
            scope: scope.to_string(),
        }
    }

    #[test]
    fn a_path_is_placed_from_the_events_folder_then_the_root() {
        let s = checkout(false);
        let (top, src) = (&s.top, s.top.join("src"));
        for (cwd, path, want) in [
            (Some(src.as_path()), "lib.rs", scope(top, "src/lib.rs")),
            (None, "src/lib.rs", scope(top, "src/lib.rs")),
            (Some(src.as_path()), "../README.md", scope(top, "README.md")),
            (None, "./src/./x/../lib.rs", scope(top, "src/lib.rs")),
            // Not written yet: placed as written.
            (Some(src.as_path()), "new/a.rs", scope(top, "src/new/a.rs")),
            (
                None,
                &*top.join("src/lib.rs").to_string_lossy(),
                scope(top, "src/lib.rs"),
            ),
            // git's own folder, however it's named.
            (None, ".git/config", Placed::GitAdmin),
            (Some(src.as_path()), "../.git/config", Placed::GitAdmin),
            (None, ".git", Placed::GitAdmin),
        ] {
            assert_eq!(placed(top, cwd, path), want, "{cwd:?} {path}");
        }
    }

    #[test]
    fn a_linked_worktrees_edit_is_placed_in_that_worktrees_scope() {
        let s = checkout(false);
        let sibling = worktree(&s.top, &s.dir.join("sibling"), "side");
        let file = sibling.join("src/lib.rs");
        assert_eq!(
            placed(&s.top, None, &file.to_string_lossy()),
            scope(&sibling, "src/lib.rs"),
        );
        // From the main checkout's folder, relatively.
        assert_eq!(
            placed(&s.top, Some(&s.top.join("src")), "../../sibling/README.md"),
            scope(&sibling, "README.md"),
        );
        // Its `.git` file and the folder it names are git's own.
        let admin = s.top.join(".git/worktrees/sibling/HEAD");
        for path in [sibling.join(".git"), admin] {
            assert_eq!(
                placed(&s.top, None, &path.to_string_lossy()),
                Placed::GitAdmin,
                "{path:?}"
            );
        }
        // And back: from the linked worktree, the main checkout's file.
        assert_eq!(
            placed(&sibling, None, &s.top.join("src/lib.rs").to_string_lossy()),
            scope(&s.top, "src/lib.rs"),
        );
    }

    #[test]
    fn a_worktree_nested_in_the_checkout_is_its_own_scope() {
        let s = checkout(false);
        let nested = worktree(&s.top, &s.top.join(".claude/worktrees/x"), "x");
        write(&nested.join("src/a.rs"), "// a\n");
        let file = s.top.join(".claude/worktrees/x/src/a.rs");
        assert_eq!(
            placed(&s.top, None, &file.to_string_lossy()),
            scope(&nested, "src/a.rs"),
        );
        assert_eq!(
            placed(&s.top, None, ".claude/worktrees/x/src/a.rs"),
            scope(&nested, "src/a.rs"),
        );
        // From inside the nested worktree, as its own root.
        assert_eq!(
            placed(&nested, Some(&nested.join("src")), "a.rs"),
            scope(&nested, "src/a.rs"),
        );
        // The checkout's own file beside it stays the checkout's.
        assert_eq!(
            placed(&s.top, None, ".claude/settings.json"),
            scope(&s.top, ".claude/settings.json"),
        );
    }

    #[test]
    fn a_path_outside_every_worktree_is_external() {
        let s = checkout(false);
        worktree(&s.top, &s.dir.join("sibling"), "side");
        let other = checkout(true);
        let elsewhere = s.dir.join("elsewhere");
        write(&elsewhere.join("x.rs"), "// x\n");
        for (cwd, path) in [
            (None, elsewhere.join("x.rs").to_string_lossy().into_owned()),
            (
                None,
                elsewhere.join("new.rs").to_string_lossy().into_owned(),
            ),
            (Some(s.top.join("src")), "../../elsewhere/x.rs".to_string()),
            (
                None,
                other.top.join("src/lib.rs").to_string_lossy().into_owned(),
            ),
        ] {
            assert_eq!(
                placed(&s.top, cwd.as_deref(), &path),
                Placed::External,
                "{path}"
            );
        }
    }

    #[test]
    fn an_unlisted_main_checkout_is_the_repositorys() {
        // A main checkout whose git folder lives elsewhere under another
        // name: discovery must resolve it when the worktree list misses it.
        let s = checkout(true);
        let linked = worktree(&s.top, &s.dir.join("linked"), "side");
        assert!(
            !mdkg_git::worktrees(&linked)
                .expect("worktrees")
                .contains(&s.top)
        );
        for path in ["src/lib.rs", "src/new/subdir/file.rs"] {
            assert_eq!(
                placed(&linked, None, &s.top.join(path).to_string_lossy()),
                scope(&s.top, path),
            );
        }
        assert_eq!(
            placed(&linked, None, &s.dir.join("store/HEAD").to_string_lossy()),
            Placed::GitAdmin,
        );
    }
}
