//! The environment xtask gives its children: a trusted PATH, git's
//! configuration, the runner chain and the tests' symlinked temporary folder.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use mdkg_session::install::at::{Folder, Kind, entries};
use rustix::fs::{self as at, AtFlags, Mode, OFlags};

/// The runner xtask supplies to its macOS test commands, as an executable built from the checkout.
pub const RUNNER: &str = "mdkg-first-launch";

/// The caller's PATH with every entry that isn't an absolute, existing
/// folder outside the checkout dropped: no program a change could plant
/// (a `cargo` or `git` in the tree) runs as a tool.
pub fn trusted_path(root: &Path, path: &OsStr) -> OsString {
    let root_id = std::fs::metadata(root).ok().map(|m| (m.dev(), m.ino()));
    let kept: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .filter(|dir| match root_id {
            Some(id) => !within(dir, id),
            None => true,
        })
        .collect();
    std::env::join_paths(kept).unwrap_or_default()
}

/// Whether `dir`, resolved, is the folder `id` names or under it: by
/// identity, so a link or a case alias can't hide it.
pub(crate) fn within(dir: &Path, id: (u64, u64)) -> bool {
    let Ok(resolved) = dir.canonicalize() else {
        return true;
    };
    resolved.ancestors().any(|p| {
        std::fs::metadata(p)
            .map(|m| (m.dev(), m.ino()) == id)
            .unwrap_or(false)
    })
}

/// What an affected run's children see of git: no user or system config,
/// no optional locks, and only the local `file` transport (the selected
/// tests clone and fetch fixture repositories on disk; every network
/// transport stays refused). Every inherited `GIT_*` variable goes first.
pub const GIT_ISOLATION: &[(&str, &str)] = &[
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_ALLOW_PROTOCOL", "file"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

pub(crate) const GIT_USER_NAME: &str = "mdkg CI";
pub(crate) const GIT_USER_EMAIL: &str = "ci@mdkg.invalid";

/// Write the Git config shared by full checks and the fresh CI home.
pub(crate) fn seed_git_config(path: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    let config = format!(
        "[user]\n\tname = {GIT_USER_NAME}\n\temail = {GIT_USER_EMAIL}\n\tuseConfigOnly = true\n[init]\n\tdefaultBranch = main\n"
    );
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(config.as_bytes())
}

/// The full check's Git config, valid for as long as its children can run.
#[derive(Debug)]
pub(crate) struct GitSeed {
    _folder: PrivateTmp,
    pub path: PathBuf,
}

impl GitSeed {
    pub(crate) fn new() -> std::io::Result<Self> {
        let folder = PrivateTmp::in_temp_dir()?;
        let path = folder.path.join(".gitconfig");
        seed_git_config(&path)?;
        Ok(Self {
            _folder: folder,
            path,
        })
    }
}

/// The two macOS triples' runner variables.
pub const ARM_RUNNER: &str = "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER";
pub const X86_RUNNER: &str = "CARGO_TARGET_X86_64_APPLE_DARWIN_RUNNER";

/// The caller's runner settings, and what the tests get instead.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chain {
    pub arm: Option<String>,
    pub x86: Option<String>,
    pub next: Option<String>,
    /// What changed or was left, for the log.
    pub notes: Vec<String>,
}

/// On macOS xtask defaults both test runners to [`RUNNER`]. A caller's
/// `CARGO_TARGET_<triple>_RUNNER` (a machine's build-slot runner, say)
/// can run behind it through `FIRST_LAUNCH_NEXT`:
/// - a runner that is itself a first-launch runner (this one or the old
///   `first-launch.sh`, any spelling) becomes [`RUNNER`], and the caller's
///   `FIRST_LAUNCH_NEXT` stays: it is already the chain;
/// - with `FIRST_LAUNCH_NEXT` set by the caller, any other runner stays:
///   the caller built its own chain;
/// - otherwise another runner moves into `FIRST_LAUNCH_NEXT`. There is
///   one for both triples, so the host's goes first; the other triple is
///   wrapped too when its runner is the same, and left as it is when it
///   differs (cargo uses the host's for a host build).
pub fn runner_chain(host_x86: bool, caller: &Chain, executable: &str) -> Chain {
    let mut out = Chain {
        arm: caller.arm.clone(),
        x86: caller.x86.clone(),
        next: caller.next.clone(),
        notes: Vec::new(),
    };
    let caller_next = caller.next.as_deref().filter(|n| !n.is_empty());
    let order = if host_x86 {
        [(X86_RUNNER, true), (ARM_RUNNER, false)]
    } else {
        [(ARM_RUNNER, false), (X86_RUNNER, true)]
    };
    for (var, x86) in order {
        let given = if x86 { &caller.x86 } else { &caller.arm };
        let slot = if x86 { &mut out.x86 } else { &mut out.arm };
        let Some(runner) = given.as_deref().filter(|r| !r.is_empty()) else {
            *slot = Some(executable.to_owned());
            continue;
        };
        let program = runner.split_whitespace().next().unwrap_or("");
        let base = program.rsplit('/').next().unwrap_or("");
        if base == "first-launch.sh" || base == RUNNER {
            *slot = Some(executable.to_owned());
        } else if caller_next.is_some() {
            out.notes.push(format!(
                "first-launch runner: {var} and FIRST_LAUNCH_NEXT are both set by the caller; leaving them, so first launches take no lock"
            ));
        } else if out
            .next
            .as_deref()
            .is_none_or(|n| n.is_empty() || n == runner)
        {
            out.next = Some(runner.to_owned());
            *slot = Some(executable.to_owned());
            out.notes.push(format!(
                "first-launch runner: {var} now runs through {executable}, then {runner}"
            ));
        } else {
            out.notes.push(format!(
                "first-launch runner: {var} differs from the host's runner; leaving it, so its first launches take no lock"
            ));
        }
    }
    out
}

/// A temporary folder the tests see through a symlink (`TMPDIR`), on
/// every platform, so a path bug only a symlinked folder shows (macOS's
/// `/var` is one) fails here. Its base is short, under `/tmp` or `/var/tmp`: a Unix
/// socket path must fit 104 bytes on macOS. Removed on drop.
#[derive(Debug)]
pub struct LinkedTmp {
    _base: PrivateTmp,
    /// The link the tests get as `TMPDIR`.
    pub linked: PathBuf,
}

impl LinkedTmp {
    pub fn new() -> io::Result<Self> {
        Self::new_from_candidates([Path::new("/tmp"), Path::new("/var/tmp")])
    }

    fn new_from_candidates<'a>(candidates: impl IntoIterator<Item = &'a Path>) -> io::Result<Self> {
        let mut error = io::Error::other("no clean temporary parent outside a .git ancestor");
        for parent in candidates {
            let resolved = match parent.canonicalize() {
                Ok(path) => path,
                Err(e) => {
                    error = e;
                    continue;
                }
            };
            if has_git_ancestor(parent) || has_git_ancestor(&resolved) {
                continue;
            }
            // Use the shorter spelling for TMPDIR after checking both paths.
            match Self::in_parent(parent) {
                Ok(tmp) => return Ok(tmp),
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    fn in_parent(parent: &Path) -> io::Result<Self> {
        let base = PrivateTmp::new(parent)?;
        let linked = base.path.join("linked");
        std::fs::create_dir(base.path.join("real"))?;
        std::os::unix::fs::symlink("real", &linked)?;
        if !(linked.is_symlink() && linked.is_dir()) {
            return Err(std::io::Error::other("can't make the symlinked TMPDIR"));
        }
        Ok(Self {
            _base: base,
            linked,
        })
    }
}

fn has_git_ancestor(path: &Path) -> bool {
    path.ancestors().any(|dir| {
        !matches!(dir.join(".git").symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
    })
}

#[derive(Debug)]
pub(super) struct PrivateTmp {
    pub(super) path: PathBuf,
    parent: OwnedFd,
    dir: Folder,
}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl PrivateTmp {
    pub(super) fn in_temp_dir() -> std::io::Result<Self> {
        Self::new(&std::env::temp_dir().canonicalize()?)
    }

    pub(super) fn dir_fd(&self) -> BorrowedFd<'_> {
        self.dir.fd.as_fd()
    }

    fn new(parent: &Path) -> std::io::Result<Self> {
        // We only resolve names in the parent. Its permissions may allow
        // creation and removal without allowing listing, and /tmp may be a link.
        let parent_flags = DIR_FLAGS - OFlags::NOFOLLOW;
        #[cfg(target_os = "linux")]
        let parent_flags = parent_flags | OFlags::PATH;
        #[cfg(target_os = "macos")]
        let parent_flags = {
            // Darwin <sys/fcntl.h> defines O_SEARCH as O_EXEC | O_DIRECTORY.
            const O_EXEC: OFlags = OFlags::from_bits_retain(0x4000_0000);
            parent_flags | O_EXEC
        };
        let parent_fd = at::open(parent, parent_flags, Mode::empty())?;
        let pid = std::process::id();
        let mut attempt = 0u32;
        loop {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let name = format!("mck.{pid:x}{nanos:x}{attempt}");
            match at::mkdirat(&parent_fd, &name, Mode::RWXU) {
                Ok(()) => {
                    let dir = at::openat(&parent_fd, &name, DIR_FLAGS, Mode::empty()).inspect_err(
                        |_| {
                            let _ = at::unlinkat(&parent_fd, &name, AtFlags::REMOVEDIR);
                        },
                    )?;
                    return Ok(Self {
                        path: parent.join(name),
                        parent: parent_fd,
                        dir: Folder {
                            fd: dir,
                            rel: PathBuf::new(),
                        },
                    });
                }
                Err(rustix::io::Errno::EXIST) if attempt < 16 => attempt += 1,
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn remove(&self, warn: &mut dyn FnMut(&Path, io::Error)) -> io::Result<()> {
        let name = self.path.file_name().expect("generated temp name");
        let root = at::fstat(&self.dir.fd)?;
        let check_identity = || {
            same_directory(
                &root,
                at::statat(&self.parent, name, AtFlags::SYMLINK_NOFOLLOW)?,
            )
        };
        check_identity()?;
        empty_tmp_dir(&self.dir, &self.path, root.st_dev, warn)?;
        check_identity()?;
        Ok(at::unlinkat(&self.parent, name, AtFlags::REMOVEDIR)?)
    }
}

impl Drop for PrivateTmp {
    fn drop(&mut self) {
        let mut warn = |path: &Path, e: io::Error| {
            eprintln!(
                "warning: couldn't remove check temp folder: {}: {e}",
                path.display()
            );
        };
        if let Err(e) = self.remove(&mut warn) {
            warn(&self.path, e);
        }
    }
}

fn same_directory(expected: &at::Stat, actual: at::Stat) -> io::Result<()> {
    if (expected.st_dev, expected.st_ino) == (actual.st_dev, actual.st_ino) {
        Ok(())
    } else {
        Err(io::Error::other("check temp directory was replaced"))
    }
}

/// Unlinking a file needs write and search permission on its parent.
/// Only directories get permission changes, so external hard links keep their mode.
fn empty_tmp_dir(
    dir: &Folder,
    base: &Path,
    device: at::Dev,
    warn: &mut dyn FnMut(&Path, io::Error),
) -> io::Result<()> {
    let stat = at::fstat(&dir.fd)?;
    let mode = Mode::from_raw_mode(stat.st_mode);
    if !mode.contains(Mode::RWXU) {
        at::fchmod(&dir.fd, mode | Mode::RWXU)?;
    }
    for (name, kind) in entries(dir)? {
        let result = if kind == Kind::Dir {
            remove_tmp_dir(dir, &name, base, device, warn)
        } else {
            at::unlinkat(&dir.fd, &name, AtFlags::empty()).map_err(Into::into)
        };
        if let Err(e) = result
            && !matches!(
                at::statat(&dir.fd, &name, AtFlags::SYMLINK_NOFOLLOW),
                Err(rustix::io::Errno::NOENT)
            )
        {
            warn(&base.join(&dir.rel).join(name), e);
        }
    }
    Ok(())
}

fn remove_tmp_dir(
    parent: &Folder,
    name: &OsStr,
    base: &Path,
    device: at::Dev,
    warn: &mut dyn FnMut(&Path, io::Error),
) -> io::Result<()> {
    let parent_fd = &parent.fd;
    let stat = at::statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if stat.st_dev != device {
        return Err(io::Error::other("refusing to cross a filesystem boundary"));
    }
    let open = || open_child_dir(parent_fd, name, DIR_FLAGS);
    let fd = match open() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            restore_directory_access(parent_fd, name, &stat)?;
            open()?
        }
        result => result?,
    };
    same_directory(&stat, at::fstat(&fd)?)?;
    let dir = Folder {
        fd,
        rel: parent.rel.join(name),
    };
    empty_tmp_dir(&dir, base, device, warn)?;
    same_directory(
        &stat,
        at::statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW)?,
    )?;
    Ok(at::unlinkat(parent_fd, name, AtFlags::REMOVEDIR)?)
}

fn open_child_dir(parent: &OwnedFd, name: &OsStr, flags: OFlags) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        // A bind mount can have the same device number as its parent.
        match at::openat2(
            parent,
            name,
            flags,
            Mode::empty(),
            at::ResolveFlags::NO_XDEV,
        ) {
            Err(rustix::io::Errno::NOSYS | rustix::io::Errno::PERM) => {}
            result => return Ok(result?),
        }
    }
    let fd = at::openat(parent, name, flags, Mode::empty())?;
    #[cfg(target_os = "linux")]
    {
        // Older kernels and some sandboxes lack openat2. Compare the two
        // opened handles' mount IDs before using the child.
        use std::os::fd::AsRawFd as _;
        let mount = |dir: &OwnedFd| -> io::Result<String> {
            std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?
                .lines()
                .find(|line| line.starts_with("mnt_id:"))
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("cannot identify temp directory mount"))
        };
        if mount(parent)? != mount(&fd)? {
            return Err(io::Error::other("refusing to cross a filesystem boundary"));
        }
    }
    Ok(fd)
}

/// A mode-000 directory needs owner access even to open it for enumeration.
fn restore_directory_access(parent: &OwnedFd, name: &OsStr, stat: &at::Stat) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // fchmod cannot operate directly on an O_PATH descriptor.
        use std::os::fd::AsRawFd as _;
        let fd = open_child_dir(parent, name, DIR_FLAGS | OFlags::PATH)?;
        let pinned = at::fstat(&fd)?;
        same_directory(stat, pinned)?;
        Ok(at::chmod(
            format!("/proc/self/fd/{}", fd.as_raw_fd()),
            Mode::from_raw_mode(pinned.st_mode) | Mode::RWXU,
        )?)
    }
    #[cfg(target_os = "macos")]
    {
        // Darwin <sys/fcntl.h>. The trailing slash requires a directory; ANY
        // rejects a symlink even before that slash, unlike SYMLINK_NOFOLLOW.
        const AT_SYMLINK_NOFOLLOW_ANY: AtFlags = AtFlags::from_bits_retain(0x0800);
        Ok(at::chmodat(
            parent,
            Path::new(name).join(""),
            Mode::from_raw_mode(stat.st_mode) | Mode::RWXU,
            AT_SYMLINK_NOFOLLOW_ANY,
        )?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (parent, name, stat);
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(arm: Option<&str>, x86: Option<&str>, next: Option<&str>) -> Chain {
        Chain {
            arm: arm.map(str::to_owned),
            x86: x86.map(str::to_owned),
            next: next.map(str::to_owned),
            notes: Vec::new(),
        }
    }

    fn settings(chain: &Chain) -> (Option<&str>, Option<&str>, Option<&str>) {
        (
            chain.arm.as_deref(),
            chain.x86.as_deref(),
            chain.next.as_deref(),
        )
    }

    /// The runner defaults and explicit chains on Apple silicon and Intel.
    #[test]
    fn the_chain_table() {
        let path = "/private/mdkg-runner-fixture/mdkg-first-launch";
        let ours = Some(path);
        for host_x86 in [false, true] {
            let chain = |arm, x86, next| runner_chain(host_x86, &caller(arm, x86, next), path);
            // Another runner moves behind ours.
            let got = chain(Some("/opt/slot-run --x"), None, None);
            assert_eq!(settings(&got), (ours, ours, Some("/opt/slot-run --x")));
            // A first-launch runner by any spelling becomes ours; the
            // caller's chain stays.
            for spelling in [
                ".cargo/first-launch.sh",
                "  /elsewhere/.cargo/first-launch.sh",
                "mdkg-first-launch",
                "/Users/u/.cargo/bin/mdkg-first-launch",
            ] {
                let got = chain(Some(spelling), None, Some("/opt/slot-run"));
                assert_eq!(
                    settings(&got),
                    (ours, ours, Some("/opt/slot-run")),
                    "{spelling}"
                );
                let got = chain(Some(spelling), None, None);
                assert_eq!(settings(&got), (ours, ours, None), "{spelling}");
            }
            // Both triples set to one runner: both wrapped.
            let got = chain(Some("/opt/slot-run"), Some("/opt/slot-run"), None);
            assert_eq!(settings(&got), (ours, ours, Some("/opt/slot-run")));
            // Two different runners: the host's is chained, the other
            // left as it is.
            let got = chain(Some("/opt/arm-run"), Some("/opt/x86-run"), None);
            if host_x86 {
                assert_eq!(
                    settings(&got),
                    (Some("/opt/arm-run"), ours, Some("/opt/x86-run"))
                );
            } else {
                assert_eq!(
                    settings(&got),
                    (ours, Some("/opt/x86-run"), Some("/opt/arm-run"))
                );
            }
            assert!(
                got.notes
                    .iter()
                    .any(|n| n.contains("differs from the host's"))
            );
            // Only the other triple set: it is chained.
            let got = if host_x86 {
                chain(Some("/opt/slot-run"), None, None)
            } else {
                chain(None, Some("/opt/slot-run"), None)
            };
            assert_eq!(settings(&got), (ours, ours, Some("/opt/slot-run")));
            // One triple a first-launch runner, the other slot-run: both
            // end on ours, with slot-run chained.
            let got = chain(Some(".cargo/first-launch.sh"), Some("/opt/slot-run"), None);
            assert_eq!(settings(&got), (ours, ours, Some("/opt/slot-run")));
            // A caller that set both keeps both.
            let got = chain(Some("/opt/slot-run"), None, Some("/opt/other"));
            assert_eq!(
                settings(&got),
                (Some("/opt/slot-run"), ours, Some("/opt/other"))
            );
            assert!(got.notes[0].contains("both set by the caller"));
            // Unset or empty caller settings keep the defaults for both targets.
            assert_eq!(settings(&chain(None, None, None)), (ours, ours, None));
            assert_eq!(
                settings(&chain(Some(""), Some(""), None)),
                (ours, ours, None)
            );
        }
    }

    #[test]
    fn the_trusted_path_drops_the_checkout_and_relative_entries() {
        let root = std::env::temp_dir().join(format!("xtask-path-{}", std::process::id()));
        let inside = root.join("bin");
        std::fs::create_dir_all(&inside).unwrap();
        let link = root.with_extension("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        let path = std::env::join_paths([
            Path::new("/usr/bin"),
            &inside,
            &link,
            Path::new("relative/bin"),
            Path::new("/no/such/folder"),
            Path::new("/bin"),
        ])
        .unwrap();
        let kept = trusted_path(&root, &path);
        assert_eq!(kept, std::env::join_paths(["/usr/bin", "/bin"]).unwrap());
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_tests_temporary_folder_is_a_short_symlink() {
        let tmp = LinkedTmp::new().unwrap();
        assert!(tmp.linked.is_symlink() && tmp.linked.is_dir());
        assert_eq!(tmp.linked.read_link().unwrap(), Path::new("real"));
        assert!(
            tmp.linked.as_os_str().len() < 40,
            "{}",
            tmp.linked.display()
        );
        let base = tmp.linked.parent().unwrap().to_owned();
        drop(tmp);
        assert!(!base.exists());
    }

    #[test]
    fn linked_tmp_skips_git_ancestors_in_lexical_and_resolved_paths() {
        let fixture = LinkedTmp::new().unwrap();
        let poisoned = fixture.linked.join("poisoned");
        let nested = poisoned.join("nested");
        let clean = fixture.linked.join("clean");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(poisoned.join(".git")).unwrap();
        std::fs::create_dir(&clean).unwrap();
        let link_in = fixture.linked.join("link-in");
        let link_out = poisoned.join("link-out");
        std::os::unix::fs::symlink(&nested, &link_in).unwrap();
        std::os::unix::fs::symlink(&clean, &link_out).unwrap();

        let tmp = LinkedTmp::new_from_candidates([
            nested.as_path(),
            link_in.as_path(),
            link_out.as_path(),
            clean.as_path(),
        ])
        .unwrap();
        assert_eq!(tmp.linked.parent().unwrap().parent(), Some(clean.as_path()));
        assert_eq!(tmp.linked.read_link().unwrap(), Path::new("real"));
        assert!(tmp.linked.is_dir());
        assert!(tmp.linked.join("control.sock").as_os_str().len() < 104);
    }

    #[test]
    fn private_temp_works_under_a_writable_non_listable_parent() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        let outer = LinkedTmp::new().unwrap();
        let parent = outer.linked.join("write-and-search");
        fs::create_dir(&parent).unwrap();
        let sibling = parent.join("sibling");
        fs::write(&sibling, "keep").unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();

        let temp = PrivateTmp::new(&parent).unwrap();
        let path = temp.path.clone();
        fs::write(path.join("scratch"), "remove").unwrap();
        drop(temp);

        assert!(!path.try_exists().unwrap());
        assert_eq!(fs::metadata(&parent).unwrap().mode() & 0o777, 0o300);
        assert_eq!(fs::read_to_string(&sibling).unwrap(), "keep");
    }

    #[test]
    fn drop_removes_read_only_graph_caches() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = LinkedTmp::new().unwrap();
        let base = tmp.linked.parent().unwrap().to_owned();
        let cache = base.join("real/repo/.git/mdkg/graph/cache");
        let nested = cache.join(".mdkg");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("node.md"), "fixture").unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
        drop(tmp);

        let removed = !base.try_exists().unwrap();
        if !removed {
            // Also clean the fixture when exercising the broken implementation.
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_dir_all(&base).unwrap();
        }
        assert!(removed, "check left {}", cache.display());
    }

    #[test]
    fn cleanup_reports_the_retained_path_and_removes_siblings() {
        let tmp = LinkedTmp::new().unwrap();
        let base = &tmp._base;
        let real = base.path.join("real");
        let sibling = base.path.join("sibling");
        std::fs::write(&sibling, "remove me").unwrap();
        // Model a mounted child on a different device without mounting a filesystem.
        let other_device = at::fstat(&base.dir.fd).unwrap().st_dev.wrapping_add(1);
        let mut warnings = Vec::new();
        empty_tmp_dir(&base.dir, &base.path, other_device, &mut |path, error| {
            warnings.push((path.to_owned(), error.to_string()));
        })
        .unwrap();
        assert!(real.is_dir());
        assert!(!sibling.try_exists().unwrap());
        assert_eq!(
            warnings,
            [(real, "refusing to cross a filesystem boundary".into())]
        );
    }

    #[test]
    fn cleanup_preserves_external_link_targets() {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let outside = LinkedTmp::new().unwrap();
        let dir = outside.linked.join("outside");
        let file = dir.join("sentinel");
        fs::create_dir(&dir).unwrap();
        fs::write(&file, "keep").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let tmp = LinkedTmp::new().unwrap();
        let base = tmp.linked.parent().unwrap().to_owned();
        symlink(&dir, tmp.linked.join("dir-link")).unwrap();
        symlink(&file, tmp.linked.join("file-link")).unwrap();
        fs::hard_link(&file, tmp.linked.join("hard-link")).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        // A name can also change between a failed open and permission repair.
        let base_fd = &tmp._base.dir.fd;
        let real_fd = at::openat(base_fd, "real", DIR_FLAGS, Mode::empty()).unwrap();
        let original_dir = at::fstat(&real_fd).unwrap();
        for name in ["dir-link", "file-link", "hard-link"] {
            assert!(restore_directory_access(&real_fd, OsStr::new(name), &original_dir).is_err());
        }
        drop(tmp);

        let dir_mode = fs::metadata(&dir).unwrap().mode() & 0o777;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(dir_mode, 0o555);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o444);
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        assert!(!base.try_exists().unwrap());
    }
}
