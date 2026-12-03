//! A source's files at one commit, read in-process through gix: no `git`
//! child process (the architecture boundary rule, DECISION of 2026-11-12).
//!
//! A source is this repository (read at a checkout's `HEAD`) or a local
//! repository a `git+file://` URL names (read at its locked commit). A
//! SHA-1 and a SHA-256 repository read alike. A repository is opened as
//! the object reads open one ([`crate::objects::open_repo`]): no discovery
//! beyond the folder named, no `GIT_*` variables, only its own config, no
//! replacement objects. Nothing here touches the network: a source's
//! fetch runs in the graph layer through [`crate::bare_command`] with the
//! source fetch opt-in ([`crate::Git::source_fetch`]), into a bare
//! repository [`ensure_bare`] makes.
//!
//! Reads are bounded before any content is read: a file's size, the
//! target's total and its file count come from object headers. A target
//! over a bound is refused whole, never truncated, with an error of kind
//! [`io::ErrorKind::FileTooLarge`]. Submodules aren't read.

use std::io;
use std::path::{Path, PathBuf};

use gix::bstr::ByteSlice;
use gix::objs::tree::EntryKind;

use crate::{failure, history, objects};

/// One file of a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    /// Relative to the target, parts joined by `/`; empty when the target
    /// is this one file. Bytes: git doesn't require UTF-8.
    pub path: Vec<u8>,
    /// As git writes it: `100644`, `100755` or `120000` (a link, whose
    /// bytes are its target path).
    pub mode: &'static str,
    pub bytes: Vec<u8>,
}

/// The most a read takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub max_files: u64,
}

/// What a read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The target's files, sorted by path.
    Files(Vec<SourceFile>),
    /// The repository has no such commit.
    NoCommit,
    /// The commit has nothing at the path.
    NoPath,
}

/// A source repository, opened in-process.
pub struct SourceRepo {
    repo: gix::Repository,
    /// The common git folder, canonical.
    common: PathBuf,
    /// The checked worktree, when the repository was opened through one.
    checkout: Option<crate::Checkout>,
    /// Opened by [`SourceRepo::confined`]: names resolve only as
    /// [`SourceRepo::confined_name`] allows.
    confined: bool,
}

/// A regular file entry in a checkout's index.
#[derive(Debug)]
pub struct IndexedFile<'a> {
    pub path: PathBuf,
    id: gix::ObjectId,
    repo: &'a SourceRepo,
}

impl IndexedFile<'_> {
    /// Test the indexed blob's prefix without opening its working copy.
    pub fn starts_with<const N: usize>(&self, prefix: &[u8; N]) -> io::Result<bool> {
        objects::blob_starts_with(&self.repo.repo, self.id, prefix)
    }
}

impl std::fmt::Debug for SourceRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceRepo")
            .field("git_dir", &self.repo.git_dir())
            .finish()
    }
}

impl SourceRepo {
    /// This repository, as the worktree `dir` is in has it: the checkout a
    /// worktree check trusts ([`crate::checked_worktree`]).
    pub fn of_checkout(dir: &Path) -> io::Result<Self> {
        Self::from_checkout(crate::checkout_for(dir)?)
    }

    /// Open a named checkout root entirely in process. Reject a layout that
    /// cannot be validated here, including a gitdir belonging to another top.
    pub fn at_checkout_root(top: &Path) -> io::Result<Self> {
        let trust = crate::WorktreeTrust::current();
        if let Some(checkout) = crate::bound_checkout(top, &trust).transpose()?.flatten() {
            return Self::from_checkout(checkout);
        }
        let top = std::fs::canonicalize(top)?;
        let found = crate::discover::at_top(&top)
            .ok_or_else(|| {
                failure(format!(
                    "{}: cannot locate checkout in process",
                    top.display()
                ))
            })?
            .map_err(failure)?;
        if found.2 != top {
            return Err(failure(format!(
                "{} names a different worktree",
                top.display()
            )));
        }
        let checkout = crate::validate_checkout(&top, &trust, found, |common| {
            let value = crate::own_config_value(common, "core.worktree").ok()??;
            std::fs::canonicalize(common.join(value)).ok()
        })?;
        Self::from_checkout(checkout)
    }

    fn from_checkout(checkout: crate::Checkout) -> io::Result<Self> {
        let repo = objects::repo_for(&checkout)?.ok_or_else(reftable)?;
        Ok(Self {
            repo,
            common: checkout.common.clone(),
            checkout: Some(checkout),
            confined: false,
        })
    }

    /// The local repository at `path`: a worktree's top (its `.git` a
    /// folder or a linked worktree's file) or a bare repository's folder.
    /// A path that isn't absolute is refused. Reftable returns
    /// [`io::ErrorKind::Unsupported`].
    pub fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(failure(format!(
                "{}: a source repository's path must be absolute",
                path.display()
            )));
        }
        let git_dir = git_dir_of(path)?;
        let common = std::fs::canonicalize(common_of(&git_dir))?;
        if std::fs::symlink_metadata(common.join("reftable")).is_ok() {
            return Err(reftable());
        }
        Ok(Self {
            repo: objects::kept(&git_dir)?,
            common,
            checkout: None,
            confined: false,
        })
    }

    /// The checkout at `top` for a caller that names it and trusts nothing
    /// it leads to (the linked guard's `--base`): a main checkout, its
    /// `.git` a folder, or a linked worktree in git's own layout, its
    /// `.git` file naming `<common>/worktrees/<name>`, whose `commondir`
    /// leads back to `<common>` and whose link back names `top`.
    ///
    /// Nothing outside the checked paths is read before a refusal: the
    /// layout is read from the worktree's own small files first (its link
    /// back must name `top`, its `commondir` lead to its parent's), then
    /// [`confined_dirs`] and the config are checked, and only then do the
    /// checks [`SourceRepo::at_checkout_root`] makes (under the current
    /// trust pins) read the repository. Refused: a config include,
    /// includeIf or `core.worktree`, alternates, `config.worktree`, and a
    /// `commondir` or `gitdir` that isn't a linked worktree's. Names
    /// resolve only as [`SourceRepo::confined_name`] allows. Opened afresh,
    /// not from the thread's cache, so a repository opened before the
    /// check isn't reused and no other caller's cache is dropped. A
    /// refusal is of kind [`io::ErrorKind::PermissionDenied`].
    pub fn confined(top: &Path) -> io::Result<Self> {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let top = std::fs::canonicalize(top)?;
        let entry = top.join(".git");
        let kind = std::fs::symlink_metadata(&entry)?.file_type();
        let small = |path: &Path| -> io::Result<String> {
            if !std::fs::symlink_metadata(path)?.is_file() {
                return Err(denied());
            }
            let text = String::from_utf8(crate::read_capped(path, 4096)?).map_err(|_| denied())?;
            Ok(text.trim_end_matches(['\n', '\r']).to_owned())
        };
        let (git_dir, common) = if kind.is_dir() {
            (entry.clone(), entry)
        } else if kind.is_file() {
            let named = small(&entry)?;
            let named = named.strip_prefix("gitdir: ").ok_or_else(denied)?;
            let git_dir = std::fs::canonicalize(top.join(named))?;
            small(&git_dir.join("HEAD"))?;
            // The link back names this checkout, as git writes it
            // (absolute, or relative to the git folder; only its last part
            // may be a link): another repository's worktree folder is
            // refused before anything else in it is read.
            let back = git_dir.join(small(&git_dir.join("gitdir"))?);
            let back = back
                .parent()
                .and_then(|p| std::fs::canonicalize(p).ok())
                .zip(back.file_name())
                .map(|(p, name)| p.join(name));
            if back.as_ref() != Some(&entry) {
                return Err(denied());
            }
            let common = std::fs::canonicalize(git_dir.join(small(&git_dir.join("commondir"))?))?;
            // git's own layout, or a redirect: refused before anything in
            // the folder it names is read.
            if git_dir.parent() != Some(common.join("worktrees").as_path()) {
                return Err(denied());
            }
            (git_dir, common)
        } else {
            return Err(denied());
        };
        confined_dirs(&git_dir, &common)?;
        let config = std::fs::read(common.join("config"))?;
        let listing = crate::parse_config_snapshot(&common, &config)?;
        if listing.split(|byte| *byte == 0).any(|record| {
            let key = record.split(|b| *b == b'\n').next().unwrap_or_default();
            let key = String::from_utf8_lossy(key).to_ascii_lowercase();
            key.starts_with("include.") || key.starts_with("includeif.") || key == "core.worktree"
        }) {
            return Err(denied());
        }
        if std::fs::symlink_metadata(common.join("reftable")).is_ok() {
            return Err(reftable());
        }
        let found = crate::discover::at_top(&top)
            .and_then(Result::ok)
            .filter(|found| found.0 == git_dir && found.1 == common)
            .ok_or_else(denied)?;
        let trust = crate::WorktreeTrust::current();
        let checkout =
            crate::validate_checkout(&top, &trust, found, |_| None).map_err(|_| denied())?;
        Ok(Self {
            repo: objects::open_repo(&git_dir)?,
            common,
            checkout: Some(checkout),
            confined: true,
        })
    }

    /// The commit `name` names in a [`SourceRepo::confined`] repository,
    /// read only from the folders it checked: a full or abbreviated
    /// object id, `HEAD`, or a ref under `refs/` (a full name, or a short
    /// one as git's rules complete it under `refs/`), each symbolic hop
    /// staying under `refs/`. Every other form is refused before anything
    /// is resolved: revision syntax (`:path`, `@{..}`, `^{/..}`, `~`), a
    /// top-level pseudo-ref, and another worktree's refs (`worktrees/..`,
    /// `main-worktree/..`).
    fn confined_name(&self, name: &str) -> io::Result<Option<gix::ObjectId>> {
        let denied = || {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "a linked call names a commit id, HEAD or a ref under refs/",
            )
        };
        let hash = self.repo.object_hash();
        if (4..=hash.len_in_hex()).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let prefix =
                gix::hash::Prefix::from_hex(&name.to_ascii_lowercase()).map_err(read_error)?;
            return match self
                .repo
                .objects
                .lookup_prefix(prefix, None)
                .map_err(read_error)?
            {
                Some(Ok(id)) => self.peeled(id),
                Some(Err(())) => Err(failure(format!("{name} names more than one object"))),
                None => Ok(None),
            };
        }
        if !crate::refs::plain(name)
            || ["worktrees/", "main-worktree/"]
                .iter()
                .any(|p| name.starts_with(p))
        {
            return Err(denied());
        }
        let candidates = if name == "HEAD" || name.starts_with("refs/") {
            vec![name.to_owned()]
        } else {
            ["refs/", "refs/tags/", "refs/heads/", "refs/remotes/"]
                .iter()
                .map(|rule| format!("{rule}{name}"))
                .chain([format!("refs/remotes/{name}/HEAD")])
                .collect()
        };
        for candidate in candidates {
            if candidate != "HEAD" && !crate::check_ref_format(&candidate) {
                return Err(denied());
            }
            if let Some(id) = self.confined_ref(&candidate)? {
                return self.peeled(id);
            }
        }
        Ok(None)
    }

    /// The object the ref `name` (`HEAD` or under `refs/`) leads to,
    /// each symbolic hop staying under `refs/`.
    fn confined_ref(&self, name: &str) -> io::Result<Option<gix::ObjectId>> {
        let mut name = name.to_owned();
        for _ in 0..crate::refs::MAX_HOPS {
            let full = gix::refs::FullName::try_from(name.as_str()).map_err(read_error)?;
            let Some(found) = self.repo.try_find_reference(&full).map_err(read_error)? else {
                return Ok(None);
            };
            match found.target().into_owned() {
                gix::refs::Target::Object(id) => return Ok(Some(id)),
                gix::refs::Target::Symbolic(to) => {
                    let to = to.as_bstr().to_str().map_err(read_error)?.to_owned();
                    if !to.starts_with("refs/") || !crate::check_ref_format(&to) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("{name} leads outside refs/"),
                        ));
                    }
                    name = to;
                }
            }
        }
        Err(failure(format!("{name}: too many symbolic refs")))
    }

    /// `id` peeled to a commit, or None when it names none.
    fn peeled(&self, id: gix::ObjectId) -> io::Result<Option<gix::ObjectId>> {
        let Some(object) = self.repo.try_find_object(id).map_err(read_error)? else {
            return Ok(None);
        };
        Ok(object.peel_to_commit().ok().map(|commit| commit.id))
    }

    /// A checkout's top folder, canonical; `None` for a repository opened
    /// by its path ([`SourceRepo::open`]).
    pub fn top(&self) -> Option<&Path> {
        self.checkout
            .as_ref()
            .map(|checkout| checkout.top.as_path())
    }

    /// The checkout's regular index entries, including regular entries
    /// at conflict stages. No content, symlink target or submodule is read.
    pub fn index_regular_files(&self) -> io::Result<Vec<IndexedFile<'_>>> {
        use crate::status::{self, Budget, Spent};
        use gix::index::entry::Mode;

        let checkout = self
            .checkout
            .as_ref()
            .ok_or_else(|| failure("index paths require a checkout"))?;
        let mut spent = Spent::new(Budget::UNLIMITED);
        let (index, _) = status::decode_index(&self.repo, checkout, &mut spent)?;
        Ok(index
            .entries()
            .iter()
            .filter(|entry| matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE))
            .map(|entry| IndexedFile {
                path: status::path_of(entry.path(&index)),
                id: entry.id,
                repo: self,
            })
            .collect())
    }

    /// The repository's common git folder, canonical.
    pub fn common_dir(&self) -> &Path {
        &self.common
    }

    /// `sha1` or `sha256`.
    pub fn object_format(&self) -> &'static str {
        match self.repo.object_hash() {
            gix::hash::Kind::Sha1 => "sha1",
            _ => "sha256",
        }
    }

    /// The commit `HEAD` names, or `None` on an unborn branch.
    pub fn head_commit(&self) -> io::Result<Option<String>> {
        if self.confined {
            return Ok(self.confined_name("HEAD")?.map(|id| id.to_string()));
        }
        crate::refs::plain_ref_chain(&self.repo, "HEAD")?;
        let head = self
            .repo
            .head()
            .map_err(|e| failure(format!("HEAD can't be read: {e}")))?;
        Ok(head.id().map(|id| id.to_string()))
    }

    /// Resolves a revision to a commit in this worktree, peeling tags.
    /// Uses the same in-process object reader as a source file read.
    pub fn resolve_commit(&self, revision: &str) -> io::Result<Option<String>> {
        if self.confined {
            return Ok(self.confined_name(revision)?.map(|id| id.to_string()));
        }
        let spec = format!("{revision}^{{commit}}");
        Ok(objects::resolve(&self.repo, &spec)?.map(|id| id.to_string()))
    }

    /// The stored message of a resolved commit, independent of its encoding.
    pub fn commit_message(&self, id: &str) -> io::Result<Vec<u8>> {
        let id = gix::ObjectId::from_hex(id.as_bytes()).map_err(read_error)?;
        let commit = self.repo.find_commit(id).map_err(read_error)?;
        Ok(commit.decode().map_err(read_error)?.message.to_vec())
    }

    /// Read a range as in [`history::range_messages`], using this repository's
    /// worktree for worktree-local refs.
    pub fn range_messages(
        &self,
        base: &str,
        head: &str,
    ) -> io::Result<Option<Vec<history::CommitMessage>>> {
        if history::git_reads_differently(&self.common) {
            return Ok(None);
        }
        history::range_messages_in(&self.repo, base, head)
    }

    /// The files at `path` (relative, `/`-separated) in `commit` (a full
    /// commit id in this repository's hash): one file, or every file under
    /// a folder. Refused: a malformed commit or path, an object that isn't
    /// what its tree says, a submodule, an entry name a checkout couldn't
    /// write, and a target over `bounds`.
    pub fn read(&self, commit: &str, path: &str, bounds: &Bounds) -> io::Result<Found> {
        check_target(path)?;
        let Some(tree) = self.commit_tree(commit)? else {
            return Ok(Found::NoCommit);
        };
        let Some((kind, oid)) = self.entry_at(tree, path)? else {
            return Ok(Found::NoPath);
        };
        let mut files = Vec::new();
        let mut total = 0u64;
        match kind {
            EntryKind::Tree => self.walk(oid, bounds, &mut total, &mut files)?,
            EntryKind::Commit => {
                return Err(failure(format!("{path} is a submodule; it isn't read")));
            }
            kind => {
                let file = self.file(Vec::new(), kind, oid, bounds, &mut total)?;
                files.push(file);
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Found::Files(files))
    }

    /// Reads exactly one regular blob. A directory or link at `path`
    /// is left unread, as is a missing commit or path. A backslash is a
    /// plain byte of a part here, as in a tree entry's name and git's
    /// literal pathspec: nothing is written under the path, so no
    /// platform reads it as a separator.
    pub fn read_regular_file(
        &self,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> io::Result<Option<Vec<u8>>> {
        check_parts(path)?;
        let Some(tree) = self.commit_tree(commit)? else {
            return Ok(None);
        };
        let Some((kind @ (EntryKind::Blob | EntryKind::BlobExecutable), oid)) =
            self.entry_at(tree, path)?
        else {
            return Ok(None);
        };
        let bounds = Bounds {
            max_file_bytes: max_bytes,
            max_total_bytes: max_bytes,
            max_files: 1,
        };
        let mut total = 0;
        self.file(Vec::new(), kind, oid, &bounds, &mut total)
            .map(|file| Some(file.bytes))
    }

    fn commit_tree(&self, commit: &str) -> io::Result<Option<gix::ObjectId>> {
        let hash = self.repo.object_hash();
        if commit.len() != hash.len_in_hex()
            || !commit
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{commit:?} isn't a full {} commit id", self.object_format()),
            ));
        }
        let id = gix::ObjectId::from_hex(commit.as_bytes()).map_err(read_error)?;
        let Some(object) = self.repo.try_find_object(id).map_err(read_error)? else {
            return Ok(None);
        };
        let commit = object
            .try_into_commit()
            .map_err(|_| failure(format!("{id} isn't a commit")))?;
        Ok(Some(commit.tree_id().map_err(read_error)?.detach()))
    }

    /// `path`'s entry in `tree`, or `None` when it has none.
    fn entry_at(
        &self,
        tree: gix::ObjectId,
        path: &str,
    ) -> io::Result<Option<(EntryKind, gix::ObjectId)>> {
        let mut at = (EntryKind::Tree, tree);
        for part in path.split('/') {
            if at.0 != EntryKind::Tree {
                return Ok(None);
            }
            let found = self
                .entries(at.1)?
                .into_iter()
                .find(|(name, _, _)| name.as_slice() == part.as_bytes());
            let Some((_, kind, oid)) = found else {
                return Ok(None);
            };
            at = (kind, oid);
        }
        Ok(Some(at))
    }

    fn entries(&self, tree: gix::ObjectId) -> io::Result<Vec<(Vec<u8>, EntryKind, gix::ObjectId)>> {
        let object = self
            .repo
            .try_find_object(tree)
            .map_err(read_error)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("tree {tree} is missing"))
            })?;
        let tree = object
            .try_into_tree()
            .map_err(|_| failure(format!("{tree} isn't a tree")))?;
        let decoded = tree.decode().map_err(read_error)?;
        Ok(decoded
            .entries
            .iter()
            .map(|e| (e.filename.to_vec(), e.mode.kind(), e.oid.to_owned()))
            .collect())
    }

    /// Every file under `tree`, without recursion (a deep tree can't
    /// exhaust the stack), each checked against `bounds` before it's read.
    fn walk(
        &self,
        tree: gix::ObjectId,
        bounds: &Bounds,
        total: &mut u64,
        files: &mut Vec<SourceFile>,
    ) -> io::Result<()> {
        let mut todo = vec![(Vec::new(), tree)];
        while let Some((prefix, tree)) = todo.pop() {
            for (name, kind, oid) in self.entries(tree)? {
                check_name(&name)?;
                let mut path = prefix.clone();
                if !path.is_empty() {
                    path.push(b'/');
                }
                path.extend_from_slice(&name);
                match kind {
                    EntryKind::Tree => todo.push((path, oid)),
                    EntryKind::Commit => {
                        return Err(failure(format!(
                            "{} is a submodule; it isn't read",
                            path.as_bstr()
                        )));
                    }
                    kind => {
                        if files.len() as u64 >= bounds.max_files {
                            return Err(too_large(format!(
                                "the target has more than {} files",
                                bounds.max_files
                            )));
                        }
                        files.push(self.file(path, kind, oid, bounds, total)?);
                    }
                }
            }
        }
        Ok(())
    }

    fn file(
        &self,
        path: Vec<u8>,
        kind: EntryKind,
        oid: gix::ObjectId,
        bounds: &Bounds,
        total: &mut u64,
    ) -> io::Result<SourceFile> {
        let mode = match kind {
            EntryKind::Blob => "100644",
            EntryKind::BlobExecutable => "100755",
            EntryKind::Link => "120000",
            EntryKind::Tree | EntryKind::Commit => {
                return Err(failure("a folder isn't a file"));
            }
        };
        let header = self
            .repo
            .try_find_header(oid)
            .map_err(read_error)?
            .ok_or_else(|| failure(format!("object {oid} is missing")))?;
        let size = header.size();
        if size > bounds.max_file_bytes {
            return Err(too_large(format!(
                "{} is {size} bytes, over the {} allowed for one file",
                shown(&path),
                bounds.max_file_bytes
            )));
        }
        *total = total.saturating_add(size);
        if *total > bounds.max_total_bytes {
            return Err(too_large(format!(
                "the target is over the {} bytes allowed",
                bounds.max_total_bytes
            )));
        }
        let object = self.repo.find_object(oid).map_err(read_error)?;
        if object.kind != gix::object::Kind::Blob || object.data.len() as u64 != size {
            return Err(failure(format!(
                "{} isn't the blob its tree names",
                shown(&path)
            )));
        }
        Ok(SourceFile {
            path,
            mode,
            bytes: object.detach().data,
        })
    }
}

/// Where a fetch of a source's branch or tag writes in its cache
/// repository: `refs/mdkg/tip/<a name of the call's own>`, read right
/// after and removed.
pub const TIP_REF: &str = "refs/mdkg/tip";
/// The refs that keep each fetched commit a lock row names in its cache
/// repository: `refs/mdkg/pins/<commit>`.
pub const PIN_PREFIX: &str = "refs/mdkg/pins/";

/// Makes the bare repository `dir` (absolute) when nothing is there: built
/// in-process in a new folder beside it, then renamed into place, so no
/// reader sees one half made and two makers settle on one. `sha256` picks
/// the object format. A repository already there is kept as it is.
pub fn ensure_bare(dir: &Path, sha256: bool) -> io::Result<()> {
    if !dir.is_absolute() {
        return Err(failure(format!("{} isn't absolute", dir.display())));
    }
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(failure(format!(
                "{} isn't a folder (a link or file is there)",
                dir.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let parent = dir
        .parent()
        .ok_or_else(|| failure(format!("{} has no parent", dir.display())))?;
    let tmp = parent.join(format!(
        ".{}.{}-{}.partial",
        dir.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let options = gix::create::Options {
        object_hash: Some(if sha256 {
            gix::hash::Kind::Sha256
        } else {
            gix::hash::Kind::Sha1
        }),
        ..Default::default()
    };
    let made = gix::create::into(&tmp, gix::create::Kind::Bare, options)
        .map_err(|e| failure(format!("{}: can't make a repository: {e}", dir.display())));
    if let Err(e) = made {
        std::fs::remove_dir_all(&tmp).ok();
        return Err(e);
    }
    match std::fs::rename(&tmp, dir) {
        Ok(()) => Ok(()),
        // Another maker's is there first: use it.
        Err(_) if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) => {
            std::fs::remove_dir_all(&tmp).ok();
            Ok(())
        }
        Err(e) => {
            std::fs::remove_dir_all(&tmp).ok();
            Err(e)
        }
    }
}

/// What `git fetch` takes for a source, before its URL and refspecs: no
/// tags, no `FETCH_HEAD`, no maintenance, no submodule, quiet, and the URL
/// never read as an option. Run through [`crate::bare_command`] with
/// [`crate::Git::source_fetch`].
pub const FETCH_ARGS: &[&str] = &[
    "fetch",
    "--no-tags",
    "--no-write-fetch-head",
    "--no-auto-gc",
    "--no-recurse-submodules",
    "--quiet",
    "--end-of-options",
];

/// The transports a source fetch may use: of the three a source can
/// name, the ones a graph's settings allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transports {
    pub https: bool,
    pub ssh: bool,
    /// A local repository's path.
    pub file: bool,
}

impl Transports {
    /// All three: the default.
    pub const ALL: Self = Self {
        https: true,
        ssh: true,
        file: true,
    };

    /// Those of `names` that are `https`, `ssh` or `file`; any other name
    /// allows nothing.
    pub fn of_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut t = Self {
            https: false,
            ssh: false,
            file: false,
        };
        for name in names {
            match name {
                "https" => t.https = true,
                "ssh" => t.ssh = true,
                "file" => t.file = true,
                _ => {}
            }
        }
        t
    }

    /// The allowed ones' names, in the order `https`, `ssh`, `file`.
    pub fn names(self) -> Vec<&'static str> {
        [
            ("https", self.https),
            ("ssh", self.ssh),
            ("file", self.file),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect()
    }

    /// The transport git uses for the fetch URL `url`: `https://` and
    /// `ssh://` by their scheme, an absolute path `file`; `None` for
    /// anything else.
    pub fn of_url(url: &str) -> Option<&'static str> {
        if url.starts_with("https://") {
            Some("https")
        } else if url.starts_with("ssh://") {
            Some("ssh")
        } else if url.starts_with('/') {
            Some("file")
        } else {
            None
        }
    }

    /// Whether the transport named `name` is allowed.
    pub fn allows(self, name: &str) -> bool {
        self.names().contains(&name)
    }
}

/// Lets the bare repository `dir` read the objects of `objects` (another
/// repository's `objects` folder, absolute) as its own, through
/// `objects/info/alternates`, so a fetch into `dir` brings only what that
/// repository lacks. Written in-process.
pub fn borrow_objects(dir: &Path, objects: &Path) -> io::Result<()> {
    let line = objects
        .to_str()
        .filter(|p| objects.is_absolute() && !p.contains(['\n', '\r']))
        .ok_or_else(|| failure(format!("{} can't be borrowed from", objects.display())))?;
    let info = dir.join("objects").join("info");
    std::fs::create_dir_all(&info)?;
    std::fs::write(info.join("alternates"), format!("{line}\n"))
}

/// Moves the objects a fetch wrote into the bare repository `from` into
/// the bare repository `into`, both on one file system: each pack whole,
/// its index last (git and gix find a pack by its index), then each loose
/// object. Each move is a rename, so `into` is never seen holding part of
/// a pack. A file `into` already has (packs and objects are named by
/// their content) is left as it is; a pack's `.keep` isn't moved.
pub fn adopt_objects(from: &Path, into: &Path) -> io::Result<()> {
    let packs = from.join("objects").join("pack");
    let into_packs = into.join("objects").join("pack");
    let mut names: Vec<String> = match std::fs::read_dir(&packs) {
        Ok(dir) => dir
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("pack-") && !n.ends_with(".keep"))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    // Every pack's other files before any index.
    names.sort_by_key(|n| (n.ends_with(".idx"), n.clone()));
    if !names.is_empty() {
        std::fs::create_dir_all(&into_packs)?;
    }
    for name in names {
        move_new(&packs.join(&name), &into_packs.join(&name))?;
    }
    let objects = from.join("objects");
    for dir in std::fs::read_dir(&objects)? {
        let dir = dir?;
        let name = dir.file_name();
        let Some(fan) = name.to_str().filter(|n| {
            n.len() == 2 && n.bytes().all(|b| b.is_ascii_hexdigit()) && dir.path().is_dir()
        }) else {
            continue;
        };
        let into_fan = into.join("objects").join(fan);
        for object in std::fs::read_dir(dir.path())? {
            let object = object?;
            let file = object.file_name();
            if file
                .to_str()
                .is_none_or(|n| !n.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                continue;
            }
            std::fs::create_dir_all(&into_fan)?;
            move_new(&object.path(), &into_fan.join(&file))?;
        }
    }
    Ok(())
}

/// Renames `from` to `to` unless `to` is there already.
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Ok(());
    }
    std::fs::rename(from, to)
}

/// A target over a read bound: refused whole.
fn too_large(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, message.into())
}

/// The commit `git ls-remote <url> <name>`'s output `stdout` gives for
/// `name` (a branch or tag, or `HEAD`), a tag peeled. A short name matches
/// `refs/heads/<name>`, then `refs/tags/<name>`. `None` when it's not
/// there.
pub fn ls_remote_commit(stdout: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let refs: Vec<(&str, &str)> = text.lines().filter_map(|l| l.split_once('\t')).collect();
    let candidates: Vec<String> = if name == "HEAD" || name.starts_with("refs/") {
        vec![name.to_string()]
    } else {
        vec![format!("refs/heads/{name}"), format!("refs/tags/{name}")]
    };
    candidates.into_iter().find_map(|want| {
        let peeled = format!("{want}^{{}}");
        refs.iter()
            .find(|(_, r)| *r == peeled)
            .or_else(|| refs.iter().find(|(_, r)| *r == want))
            .map(|(id, _)| id.to_string())
    })
}

/// The last line or so of git's error output, bounded.
pub fn last_words(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let start = text.len().saturating_sub(600);
    let start = (start..=text.len())
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(text.len());
    let shown = text[start..].trim();
    if shown.is_empty() {
        "git gave no reason".to_string()
    } else {
        shown.to_string()
    }
}

impl SourceRepo {
    /// The commit the ref `name` names, a tag peeled; `None` when there's
    /// no such ref.
    pub fn ref_commit(&self, name: &str) -> io::Result<Option<String>> {
        if self.confined {
            return Ok(self.confined_name(name)?.map(|id| id.to_string()));
        }
        let Some(mut r) = self.repo.try_find_reference(name).map_err(read_error)? else {
            return Ok(None);
        };
        let id = r.peel_to_commit().map_err(read_error)?.id;
        Ok(Some(id.to_string()))
    }

    /// Removes the ref `name`, in-process; one that isn't there is no
    /// error.
    pub fn drop_ref(&self, name: &str) -> io::Result<()> {
        match self.repo.try_find_reference(name).map_err(read_error)? {
            Some(r) => r
                .delete()
                .map_err(|e| failure(format!("can't remove {name}: {e}"))),
            None => Ok(()),
        }
    }

    /// Keeps `commit` (one the repository has) under
    /// `refs/mdkg/pins/<commit>`, written in-process, so no maintenance
    /// drops it once its branch moves on.
    pub fn pin(&self, commit: &str) -> io::Result<()> {
        if !self.has_commit(commit)? {
            return Err(failure(format!("no commit {commit} to keep")));
        }
        let id = gix::ObjectId::from_hex(commit.as_bytes()).map_err(read_error)?;
        self.repo
            .reference(
                format!("{PIN_PREFIX}{commit}"),
                id,
                gix::refs::transaction::PreviousValue::Any,
                "mdkg source pin",
            )
            .map_err(|e| failure(format!("can't keep commit {commit}: {e}")))?;
        Ok(())
    }
}

/// The git folder of the repository at `path`.
fn git_dir_of(path: &Path) -> io::Result<PathBuf> {
    let dot_git = path.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Ok(m) if m.is_dir() => Ok(dot_git),
        Ok(m) if m.is_file() => {
            let text = crate::read_small(&dot_git)?;
            let named = text
                .trim_end_matches(['\n', '\r'])
                .strip_prefix("gitdir: ")
                .ok_or_else(|| failure(format!("{}: not a gitdir file", dot_git.display())))?;
            Ok(path.join(named))
        }
        Ok(_) => Err(failure(format!(
            "{} isn't a folder or a gitdir file",
            dot_git.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A bare repository: the folder itself.
            if path.join("objects").is_dir() && path.join("HEAD").is_file() {
                Ok(path.to_path_buf())
            } else {
                Err(failure(format!(
                    "{} isn't a git repository",
                    path.display()
                )))
            }
        }
        Err(e) => Err(e),
    }
}

/// What [`SourceRepo::confined`] reads is what it seems. In each git
/// folder (the common one and a linked worktree's own) every top-level
/// entry is a plain file or folder, or a link to a folder (a shared hooks
/// folder, which the reader never opens), and every entry under `refs/`
/// and `objects/` is a plain file or folder. `commondir` and `gitdir`
/// belong only in a linked worktree's own folder; neither folder has
/// `config.worktree` or alternates. Nested `.git` entries are ignored.
/// The index, logs, hooks and tools' scratch aren't walked.
fn confined_dirs(git_dir: &Path, common: &Path) -> io::Result<()> {
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    let mut folders = vec![(common, false)];
    if git_dir != common {
        folders.push((git_dir, true));
    }
    let mut walk = Vec::new();
    for (folder, worktree) in folders {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let kind = entry.file_type()?;
            let refused = match name.to_str() {
                Some("commondir" | "gitdir") => !worktree,
                Some("config.worktree") => true,
                Some("refs" | "objects") => !kind.is_dir(),
                _ if kind.is_symlink() => {
                    !std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
                }
                _ => !kind.is_file() && !kind.is_dir(),
            };
            if refused {
                return Err(denied());
            }
            if kind.is_dir() && matches!(name.to_str(), Some("refs" | "objects")) {
                walk.push(entry.path());
            }
        }
    }
    for alternates in ["alternates", "http-alternates"] {
        match std::fs::symlink_metadata(common.join("objects/info").join(alternates)) {
            Ok(_) => return Err(denied()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    while let Some(dir) = walk.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk.push(entry.path());
            } else if !kind.is_file() {
                return Err(denied());
            }
        }
    }
    Ok(())
}

/// A git folder's common folder: a linked worktree's `commondir`, else
/// itself.
fn common_of(git_dir: &Path) -> PathBuf {
    match crate::read_capped(&git_dir.join("commondir"), 4096) {
        Ok(text) => git_dir.join(String::from_utf8_lossy(&text).trim_end_matches(['\n', '\r'])),
        Err(_) => git_dir.to_path_buf(),
    }
}

/// Refuses a target path that isn't relative with plain parts, or that
/// holds a backslash (a separator where a target's files are written).
fn check_target(path: &str) -> io::Result<()> {
    if path.contains('\\') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{path:?} isn't a path in the source: relative, with plain parts"),
        ));
    }
    check_parts(path)
}

/// Refuses a path that isn't relative with plain parts: empty, holding a
/// NUL, or with an empty, `.` or `..` part.
fn check_parts(path: &str) -> io::Result<()> {
    let bad = path.is_empty()
        || path.contains('\0')
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..");
    if bad {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{path:?} isn't a path in the source: relative, with plain parts"),
        ));
    }
    Ok(())
}

/// Refuses a tree entry name a checkout couldn't write: empty, `.`, `..`,
/// or holding a `/` or NUL. A hostile repository can hold one; git's fsck
/// refuses them.
fn check_name(name: &[u8]) -> io::Result<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(failure(format!(
            "a tree entry is named {:?}, which a checkout can't write",
            name.as_bstr()
        )));
    }
    Ok(())
}

fn shown(path: &[u8]) -> String {
    if path.is_empty() {
        "the file".to_string()
    } else {
        path.as_bstr().to_string()
    }
}

fn reftable() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "a repository keeping its refs in reftable isn't read in-process",
    )
}

fn read_error(e: impl std::fmt::Display) -> io::Error {
    failure(format!("a source can't be read: {e}"))
}

/// Strict reads in this repository (STRICTGITREADS), each in-process
/// with no git started, and each name read in the ref context of the
/// folder it was opened from: a linked worktree's own refs (`HEAD`,
/// `refs/worktree/...`, `refs/bisect/...`, `refs/rewritten/...`) are that
/// worktree's, every other ref the common folder's, as git reads them.
impl SourceRepo {
    /// [`history::commits_with_prefix`]: the commits whose ids start with
    /// `prefix`, object ids only. `None` for a prefix under 4 digits.
    pub fn commits_with_prefix(&self, prefix: &str) -> io::Result<Option<Vec<String>>> {
        history::commits_with_prefix_in(&self.repo, prefix)
    }

    /// [`history::ref_commit`]: the full ref `full`, looked up literally.
    pub fn literal_ref(&self, full: &str) -> io::Result<history::RefCommit> {
        history::ref_commit_in(&self.repo, full)
    }

    /// [`history::commit_of_full`]: the commit a full id or a full ref
    /// names; `None` for a name that's neither, or an id of another hash's
    /// length.
    pub fn commit_of_full(&self, name: &str) -> io::Result<Option<Option<String>>> {
        history::commit_of_full_in(&self.repo, name)
    }

    /// [`history::own_commits_in`]: `head`'s own commits since `base`, and
    /// the landed commits they build on, given the landed tips (all full
    /// commit ids). With no tips, walks the first-parent line. `None` for
    /// grafts or replace refs.
    pub fn own_commits<'a>(
        &self,
        base: &str,
        head: &str,
        landed: impl IntoIterator<Item = &'a str>,
    ) -> io::Result<Option<history::OwnCommits>> {
        let id = |hex: &str| gix::ObjectId::from_hex(hex.as_bytes()).map_err(read_error);
        let tips = landed.into_iter().map(id).collect::<io::Result<Vec<_>>>()?;
        history::own_commits_in(&self.repo, id(base)?, id(head)?, tips)
    }

    /// The code base's ref as [`crate::code_main_ref`] names it, read
    /// from this repository's own config and refs in process: no git
    /// starts. It may name no commit.
    pub fn code_main_ref(&self) -> io::Result<String> {
        let configured = self
            .repo
            .config_snapshot()
            .string("mdkg.mainRef")
            .map(|v| v.to_string());
        crate::refs::main_ref_name(configured, |name| {
            if self.confined {
                return Ok(self.confined_name(name)?.is_some());
            }
            Ok(self
                .repo
                .try_find_reference(name)
                .map_err(read_error)?
                .is_some())
        })
    }

    /// [`history::in_history_of`]: whether each of `commits` is `tip` or
    /// in its history; `None` for grafts or replace refs, or a `tip` that
    /// names no commit.
    pub fn in_history_of(&self, commits: &[&str], tip: &str) -> io::Result<Option<Vec<bool>>> {
        history::in_history_of_in(&self.repo, commits, tip)
    }
}

impl SourceRepo {
    /// Whether the repository has `commit` (a full commit id in its hash)
    /// as a commit.
    pub fn has_commit(&self, commit: &str) -> io::Result<bool> {
        let hash = self.repo.object_hash();
        if commit.len() != hash.len_in_hex()
            || !commit
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Ok(false);
        }
        let id = gix::ObjectId::from_hex(commit.as_bytes()).map_err(read_error)?;
        let Some(object) = self.repo.try_find_object(id).map_err(read_error)? else {
            return Ok(false);
        };
        Ok(object.try_into_commit().is_ok())
    }
}

impl SourceRepo {
    /// The commits on `HEAD`'s first-parent line, newest first and at
    /// most `max_commits` of them, where `path` holds a version unlike the
    /// one the next newer commit holds: one commit per version of the
    /// target, by its git object id and mode. Commits where `path` names nothing
    /// are left out. Empty on an unborn branch.
    pub fn versions(&self, path: &str, max_commits: u64) -> io::Result<Vec<String>> {
        check_target(path)?;
        let Some(head) = self.head_commit()? else {
            return Ok(Vec::new());
        };
        let mut at = Some(gix::ObjectId::from_hex(head.as_bytes()).map_err(read_error)?);
        // The kind too: a mode change alone is a new version.
        let mut last: Option<(EntryKind, gix::ObjectId)> = None;
        let mut out = Vec::new();
        let mut walked = 0u64;
        while let Some(id) = at.take() {
            if walked >= max_commits {
                break;
            }
            walked += 1;
            let commit = self
                .repo
                .find_object(id)
                .map_err(read_error)?
                .try_into_commit()
                .map_err(|_| failure(format!("{id} isn't a commit")))?;
            let tree = commit.tree_id().map_err(read_error)?.detach();
            let entry = self.entry_at(tree, path)?;
            if entry.is_some() && last != entry {
                out.push(id.to_string());
            }
            last = entry;
            at = commit.parent_ids().next().map(|p| p.detach());
        }
        Ok(out)
    }
}

/// A unified diff of two texts by lines, three lines of context, `@@`
/// hunk headers and no file header; empty when they're the same. In-process
/// (gix's histogram diff), with no `git` process.
pub fn unified_diff(before: &str, after: &str) -> String {
    use gix::diff::blob::unified_diff::{ConsumeBinaryHunk, ContextSize};
    use gix::diff::blob::{Algorithm, InternedInput, UnifiedDiff, diff_with_slider_heuristics};
    let input = InternedInput::new(before.as_bytes(), after.as_bytes());
    let diff = diff_with_slider_heuristics(Algorithm::Histogram, &input);
    UnifiedDiff::new(
        &diff,
        &input,
        ConsumeBinaryHunk::new(String::new(), "\n"),
        ContextSize::symmetrical(3),
    )
    .consume()
    // Both sides are `str`, so every hunk is UTF-8.
    .unwrap_or_default()
}

#[cfg(test)]
mod diff_tests {
    use super::unified_diff;

    #[test]
    fn a_unified_diff_shows_the_changed_lines_with_context() {
        assert_eq!(unified_diff("a\nb\n", "a\nb\n"), "");
        let before = "one\ntwo\nthree\nfour\nfive\n";
        let after = "one\ntwo\nTHREE\nfour\nfive\nsix\n";
        assert_eq!(
            unified_diff(before, after),
            "@@ -1,5 +1,6 @@\n one\n two\n-three\n+THREE\n four\n five\n+six\n"
        );
        // A last line with no newline still ends its own line.
        assert_eq!(unified_diff("a", "b"), "@@ -1,1 +1,1 @@\n-a\n+b\n");
    }
}
