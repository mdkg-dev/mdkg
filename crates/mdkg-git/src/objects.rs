//! Object reads in-process, through gix: no `git` child process.
//!
//! A read path starts no process (the architecture boundary rule, DECISION
//! of 2026-11-12: "mdkg reads git in-process, never by running `git`"). The
//! repository is opened from the folders a worktree check already trusted
//! ([`crate::Checkout`]), never discovered again, with the environment and
//! the user's and system's config ignored, and replacement objects off, as
//! the hardened `git` runs with `--no-replace-objects`.

use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::Path;

use crate::{Checkout, ObjectInfo, failure};

/// One repository's object database, opened in-process.
pub(crate) struct Objects {
    repo: gix::Repository,
}

impl std::fmt::Debug for Objects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Objects")
            .field("git_dir", &self.repo.git_dir())
            .finish()
    }
}

impl Objects {
    /// Opens the checked worktree's repository. `None` for a repository
    /// whose refs gix can't read (reftable), which the caller reads
    /// through `git` instead.
    pub(crate) fn open(checkout: &Checkout) -> io::Result<Option<Self>> {
        Ok(repo_for(checkout)?.map(|repo| Self { repo }))
    }

    /// How many bytes an object id takes in a tree: 20 for SHA-1, 32 for
    /// SHA-256.
    pub(crate) fn oid_bytes(&self) -> usize {
        self.repo.object_hash().len_in_bytes()
    }

    /// An object's identity, or `None` when the name resolves to nothing,
    /// as `cat-file` answers `missing`.
    pub(crate) fn info(&self, name: &str) -> io::Result<Option<ObjectInfo>> {
        let Some(id) = resolve(&self.repo, name)? else {
            return Ok(None);
        };
        let Some(header) = self.repo.try_find_header(id).map_err(read_error)? else {
            // gix permits an alternate that is currently absent and can
            // then answer None. Git reports that object-store problem on
            // stderr even when cat-file prints `missing`: a caller that
            // judges settlement must not confuse it with a known absence.
            // Use gix's resolver, including relative/nested alternates,
            // and check only those named databases, without a git child.
            let objects = self.repo.objects.store_ref().path();
            for alternate in
                gix::odb::alternate::resolve(objects.to_path_buf(), self.repo.common_dir())
                    .map_err(read_error)?
            {
                drop(std::fs::read_dir(alternate)?);
            }
            return Ok(None);
        };
        Ok(Some(ObjectInfo {
            oid: id.to_string(),
            kind: header.kind().to_string(),
            size: header.size(),
        }))
    }

    /// An object's identity and contents, or `None` when the name resolves
    /// to nothing. Its size is checked against `cap` before it's read.
    pub(crate) fn contents(
        &self,
        name: &str,
        cap: u64,
    ) -> io::Result<Option<(ObjectInfo, Vec<u8>)>> {
        let Some(info) = self.info(name)? else {
            return Ok(None);
        };
        if info.size > cap {
            return Err(failure(format!(
                "object {} is {} bytes, over the {cap} allowed",
                info.oid, info.size
            )));
        }
        let id = gix::ObjectId::from_hex(info.oid.as_bytes()).map_err(read_error)?;
        let Some(object) = self.repo.try_find_object(id).map_err(read_error)? else {
            return Ok(None);
        };
        if object.data.len() as u64 != info.size {
            return Err(failure(format!(
                "object {} changed size while it was read",
                info.oid
            )));
        }
        Ok(Some((info, object.detach().data)))
    }
}

/// Compare the start of a blob without inflating the rest of a loose object.
/// The object database's decoder handles packed objects and alternates.
pub(crate) fn blob_starts_with<const N: usize>(
    repo: &gix::Repository,
    id: gix::ObjectId,
    prefix: &[u8; N],
) -> io::Result<bool> {
    if id == gix::ObjectId::empty_blob(repo.object_hash()) {
        return Ok(N == 0);
    }
    let objects = repo.objects.store_ref().path();
    let hex = id.to_string();
    let (fanout, name) = hex.split_at(2);
    let folder = objects.join(fanout);
    for path in [objects, folder.as_path()] {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(failure("the loose object folder isn't a plain directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    let Some(fd) = crate::status::admin_file(&folder.join(name))? else {
        return repo
            .find_blob(id)
            .map(|blob| blob.data.starts_with(prefix))
            .map_err(read_error);
    };
    let mut reader = BufReader::new(File::from(fd));
    let mut inflate = gix::zlib::Decompress::default();
    let mut read = |bytes: &mut [u8]| -> io::Result<()> {
        if gix::zlib::stream::inflate::read(&mut reader, &mut inflate, bytes)? == bytes.len() {
            Ok(())
        } else {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    };
    // "blob " plus up to 20 decimal digits of size and the NUL separator.
    let mut header = [0; 26];
    for byte in &mut header {
        read(std::slice::from_mut(byte))?;
        if *byte == 0 {
            break;
        }
    }
    let (kind, size, _) = gix::objs::decode::loose_header(&header).map_err(read_error)?;
    if kind != gix::object::Kind::Blob {
        return Err(failure("the index entry doesn't name a blob"));
    }
    if size < N as u64 {
        return Ok(false);
    }
    let mut bytes = [0; N];
    read(&mut bytes)?;
    Ok(&bytes == prefix)
}

/// Read up to `max_bytes` from the start of a blob without inflating the rest
/// of a loose object. Packed objects and alternates use the object database.
pub(crate) fn blob_prefix(
    repo: &gix::Repository,
    id: gix::ObjectId,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    if id == gix::ObjectId::empty_blob(repo.object_hash()) || max_bytes == 0 {
        return Ok(Vec::new());
    }
    let objects = repo.objects.store_ref().path();
    let hex = id.to_string();
    let (fanout, name) = hex.split_at(2);
    let folder = objects.join(fanout);
    for path in [objects, folder.as_path()] {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(failure("the loose object folder isn't a plain directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    let Some(fd) = crate::status::admin_file(&folder.join(name))? else {
        let blob = repo.find_blob(id).map_err(read_error)?;
        let take = blob.data.len().min(max_bytes);
        return Ok(blob.data[..take].to_vec());
    };
    let mut reader = BufReader::new(File::from(fd));
    let mut inflate = gix::zlib::Decompress::default();
    let mut read = |bytes: &mut [u8]| -> io::Result<()> {
        if gix::zlib::stream::inflate::read(&mut reader, &mut inflate, bytes)? == bytes.len() {
            Ok(())
        } else {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    };
    // "blob " plus up to 20 decimal digits of size and the NUL separator.
    let mut header = [0; 26];
    for byte in &mut header {
        read(std::slice::from_mut(byte))?;
        if *byte == 0 {
            break;
        }
    }
    let (kind, size, _) = gix::objs::decode::loose_header(&header).map_err(read_error)?;
    if kind != gix::object::Kind::Blob {
        return Err(failure("the object id doesn't name a blob"));
    }
    let take = usize::try_from(size.min(max_bytes as u64)).unwrap_or(max_bytes);
    let mut bytes = vec![0; take];
    read(&mut bytes)?;
    Ok(bytes)
}

/// Resolves a full object id, a ref or a revision expression in-process.
/// Checks the starting ref and its targets for special files first.
pub(crate) fn resolve(repo: &gix::Repository, name: &str) -> io::Result<Option<gix::ObjectId>> {
    if name.len() == repo.object_hash().len_in_hex()
        && let Ok(id) = gix::ObjectId::from_hex(name.as_bytes())
    {
        return Ok(Some(id));
    }
    let start = name
        .split([':', '^', '~', '@', '{'])
        .next()
        .unwrap_or_default();
    if !start.is_empty() {
        crate::refs::plain_ref_chain(repo, start)?;
    }
    Ok(repo.rev_parse_single(name).ok().map(gix::Id::detach))
}

thread_local! {
    /// Repositories this thread opened, by git folder, each with the stamp
    /// of the packed refs it last read. A repository reads loose refs from
    /// disk at each lookup and looks for new packs when an object is
    /// missing. It rereads the packed refs only when their modification
    /// time is later, which a rewrite within one tick of a coarse file
    /// clock (as on Linux) doesn't make: [`kept`] has it reread them
    /// whenever their full stamp changed. Its config is read once, at the
    /// open, so a change to a config file's stamp opens it again. Keeping
    /// one is then safe; [`forget`] drops them with the read cache.
    static OPENED: std::cell::RefCell<Vec<Opened>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The checked worktree's repository, opened in-process once per thread,
/// SHA-1 or SHA-256. `None` for refs kept in reftable, which gix can't
/// read (it reads ref files and packed refs only): the caller reads those
/// through `git` instead.
pub(crate) fn repo_for(checkout: &Checkout) -> io::Result<Option<gix::Repository>> {
    if std::fs::symlink_metadata(checkout.common.join("reftable")).is_ok() {
        return Ok(None);
    }
    kept(&checkout.git_dir).map(Some)
}

/// The repository whose common folder is `common` (one a worktree check
/// already found), opened in-process once per thread, as [`repo_for`]
/// opens a worktree's. `None` for refs kept in reftable.
pub(crate) fn repo_at_common(common: &Path) -> io::Result<Option<gix::Repository>> {
    if std::fs::symlink_metadata(common.join("reftable")).is_ok() {
        return Ok(None);
    }
    kept(common).map(Some)
}

pub(crate) fn kept(git_dir: &Path) -> io::Result<gix::Repository> {
    let kept = OPENED.with(|o| {
        o.borrow()
            .iter()
            .find(|(dir, _, _, _)| dir == git_dir)
            .map(|(_, repo, packed, config)| (repo.clone(), *packed, config.clone()))
    });
    // A repository whose config files changed since it was opened is opened
    // again: its config is read once, at the open (1a04 review V2 F5).
    let kept = kept.filter(|(_, _, config)| {
        config
            .as_ref()
            .is_some_and(|(files, stamps)| stamps_of(files).as_ref() == Some(stamps))
    });
    if kept.is_none() {
        OPENED.with(|o| o.borrow_mut().retain(|(dir, _, _, _)| dir != git_dir));
    }
    if let Some((repo, was, _)) = kept {
        // Stamped before rereading, so a change during the reread is seen
        // next time.
        let now = packed_stamp(&repo);
        if now.is_some() && now == was {
            return Ok(repo);
        }
        if repo.refs.force_refresh_packed_buffer().is_ok() {
            OPENED.with(|o| {
                if let Some(entry) = o
                    .borrow_mut()
                    .iter_mut()
                    .find(|(dir, _, _, _)| dir == git_dir)
                {
                    entry.2 = now;
                }
            });
            return Ok(repo);
        }
        OPENED.with(|o| o.borrow_mut().retain(|(dir, _, _, _)| dir != git_dir));
    }
    // Stamped before the open, so a change during it is seen next time.
    let config = config_stamp(git_dir);
    let repo = open_repo(git_dir)?;
    let packed = packed_stamp(&repo);
    OPENED.with(|o| {
        let mut o = o.borrow_mut();
        if o.len() >= 8 {
            o.remove(0);
        }
        o.push((git_dir.to_path_buf(), repo.clone(), packed, config));
    });
    Ok(repo)
}

/// The stamp of `repo`'s packed refs, `None` when it can't be stamped
/// (then every use rereads them).
/// A repository this thread opened: its git folder, the repository, its
/// packed refs' stamp and its config files' stamps.
type Opened = (
    std::path::PathBuf,
    gix::Repository,
    Option<crate::FileStamp>,
    Option<(Vec<std::path::PathBuf>, Vec<crate::FileStamp>)>,
);

/// The config files an open of the git folder `git_dir` reads, and their
/// stamps: its own `config` and `config.worktree`, and its common folder's,
/// as `commondir` names it. The files are kept with the repository, so a
/// later check stamps the same ones (a pruned worktree's git folder no
/// longer names its common one). `None` when one can't be stamped, so the
/// repository is opened again each time.
fn config_stamp(git_dir: &Path) -> Option<(Vec<std::path::PathBuf>, Vec<crate::FileStamp>)> {
    // Read as the other administrative files are: never through a link,
    // never waiting on a FIFO, and no more than a marker's worth (V3 F22).
    let common = match crate::status::admin_file(&git_dir.join("commondir")) {
        Ok(Some(fd)) => {
            let mut text = Vec::new();
            std::io::Read::read_to_end(
                &mut std::io::Read::take(std::fs::File::from(fd), COMMONDIR_CAP + 1),
                &mut text,
            )
            .ok()?;
            if text.len() as u64 > COMMONDIR_CAP {
                return None;
            }
            Some(git_dir.join(String::from_utf8_lossy(&text).trim_end()))
        }
        Ok(None) => None,
        Err(_) => return None,
    };
    let mut files = vec![git_dir.join("config"), git_dir.join("config.worktree")];
    if let Some(common) = common {
        files.push(common.join("config"));
        files.push(common.join("config.worktree"));
    }
    let stamps = stamps_of(&files)?;
    Some((files, stamps))
}

/// The most of a `commondir` file [`config_stamp`] reads.
const COMMONDIR_CAP: u64 = 4096;

/// Each of `files`' stamps, `None` when one can't be stamped.
fn stamps_of(files: &[std::path::PathBuf]) -> Option<Vec<crate::FileStamp>> {
    files.iter().map(|f| crate::file_stamp(f)).collect()
}

fn packed_stamp(repo: &gix::Repository) -> Option<crate::FileStamp> {
    crate::file_stamp(&repo.common_dir().join("packed-refs"))
}

/// Drops the repositories this thread opened ([`crate::fresh_reads`]).
pub(crate) fn forget() {
    OPENED.with(|o| o.borrow_mut().clear());
}

/// Drops the repository this thread opened for `git_dir`, so the next read
/// opens it again (a checkout found moved and checked once more).
pub(crate) fn forget_dir(git_dir: &Path) {
    OPENED.with(|o| o.borrow_mut().retain(|(dir, _, _, _)| dir != git_dir));
}

/// Opens the repository at a git folder already checked, as is: no
/// discovery, no `GIT_*` variables, only the repository's own config, and
/// no replacement objects. Reads keep a delta-base cache
/// ([`delta_base_cache_bytes`]).
pub(crate) fn open_repo(git_dir: &Path) -> io::Result<gix::Repository> {
    plain_files(git_dir)?;
    let options = gix::open::Options::isolated()
        .open_path_as_is(true)
        .cli_overrides(["core.useReplaceRefs=false"]);
    let mut repo = gix::open_opts(git_dir, options).map_err(|e| {
        failure(format!(
            "{}: the repository can't be opened in-process: {e}",
            git_dir.display()
        ))
    })?;
    let bytes = delta_base_cache_bytes(&repo);
    if bytes > 0 {
        repo.objects.set_pack_cache(move || {
            Box::new(gix::odb::pack::cache::lru::MemoryCappedHashmap::new(bytes))
        });
    }
    Ok(repo)
}

/// The delta-base cache a repository's reads keep, in bytes: the
/// repository's own `core.deltaBaseCacheLimit` (0 turns it off), else
/// 4 MiB. Without one, every object stored as a delta in a pack is rebuilt
/// from its whole chain, so reading many files of one commit (the agents'
/// definitions) decodes their shared bases again and again. 1 MiB already
/// gives all of the gain measured on 126 definitions (2 MB); git's
/// own default, 96 MiB, would mostly sit in a long-lived supervisor's
/// memory.
pub(crate) fn delta_base_cache_bytes(repo: &gix::Repository) -> usize {
    const DEFAULT: usize = 4 << 20;
    repo.config_snapshot()
        .integer("core.deltaBaseCacheLimit")
        .map_or(DEFAULT, |n| usize::try_from(n).unwrap_or(0))
}

/// Refuses a repository where one of the single files gix reads is
/// anything but a regular file or folder: a FIFO there would block the
/// read for good, where git's run is bounded in time (the coordinator's
/// hardening, 2026-10-21). Read through links, as gix reads them.
fn plain_files(git_dir: &Path) -> io::Result<()> {
    let common = match crate::read_capped(&git_dir.join("commondir"), 4096) {
        Ok(text) => git_dir.join(String::from_utf8_lossy(&text).trim_end_matches(['\n', '\r'])),
        Err(_) => git_dir.to_path_buf(),
    };
    let mut paths = vec![
        git_dir.join("HEAD"),
        git_dir.join("commondir"),
        git_dir.join("config.worktree"),
    ];
    for name in [
        "config",
        "packed-refs",
        "shallow",
        "info/grafts",
        "objects/info/alternates",
        "objects/info/http-alternates",
        "objects/info/commit-graph",
        "objects/info/packs",
    ] {
        paths.push(common.join(name));
    }
    special(&paths)
}

/// An error naming the first of `paths` that exists as anything but a
/// regular file or folder.
pub(crate) fn special(paths: &[std::path::PathBuf]) -> io::Result<()> {
    for path in paths {
        if let Ok(meta) = std::fs::metadata(path)
            && !meta.is_file()
            && !meta.is_dir()
        {
            return Err(failure(format!(
                "{} isn't a regular file; it isn't read",
                path.display()
            )));
        }
    }
    Ok(())
}

fn read_error(e: impl std::fmt::Display) -> io::Error {
    failure(format!("an object can't be read: {e}"))
}
