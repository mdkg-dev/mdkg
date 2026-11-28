//! The environment xtask gives its children: a trusted PATH, git's
//! isolation in affected runs, the runner chain and the tests' symlinked
//! temporary folder.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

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
/// `/var` is one) fails here. Its base is short, under `/tmp`: a Unix
/// socket path must fit 104 bytes on macOS. Removed on drop.
#[derive(Debug)]
pub struct LinkedTmp {
    base: PathBuf,
    /// The link the tests get as `TMPDIR`.
    pub linked: PathBuf,
}

impl LinkedTmp {
    pub fn new() -> std::io::Result<Self> {
        let pid = std::process::id();
        let mut attempt = 0u32;
        let base = loop {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let candidate = PathBuf::from(format!("/tmp/mck.{pid:x}{nanos:x}{attempt}"));
            match std::fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 16 => {
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        };
        let made = LinkedTmp {
            linked: base.join("linked"),
            base,
        };
        std::fs::create_dir(made.base.join("real"))?;
        std::os::unix::fs::symlink("real", &made.linked)?;
        if !(made.linked.is_symlink() && made.linked.is_dir()) {
            return Err(std::io::Error::other("can't make the symlinked TMPDIR"));
        }
        Ok(made)
    }
}

impl Drop for LinkedTmp {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.base) {
            eprintln!(
                "warning: couldn't remove check temp folder: {}: {e}",
                self.base.display()
            );
        }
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
        assert!(
            tmp.linked.as_os_str().len() < 40,
            "{}",
            tmp.linked.display()
        );
        let base = tmp.base.clone();
        drop(tmp);
        assert!(!base.exists());
    }
}
