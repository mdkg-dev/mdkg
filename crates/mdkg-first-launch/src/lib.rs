//! A cargo target runner: a new test program's first launch runs
//! alone, machine-wide.
//!
//! When configured to use this runner, Cargo and nextest start each test
//! program as `mdkg-first-launch <program> <args...>`. nextest's list phase
//! starts every new test program at once. On macOS the system's malware
//! check scans each new program at its first launch, one at a time, and a
//! burst of them makes every new program on the machine wait behind it.
//!
//! So a program in a `deps` folder (cargo's test and bench programs) that
//! hasn't been seen takes a machine-wide lock and runs `<program> --list
//! --format terse` under it, with no input or output: the call nextest's
//! list phase makes anyway, so no test runs. A launch killed by a signal
//! (perhaps mid-scan) runs once more, still under the lock. Only a launch
//! that exits 0 records the program as seen, by a marker named for its
//! device, inode and modification time, so a relink is a new program.
//! Then the real command runs, unchanged, through `exec`: its exit status,
//! stdout and stderr are the program's own. A program seen before costs
//! two `stat`s and the `exec`; no process starts.
//!
//! The runner never writes to stdout (nextest parses the list phase's
//! stdout), except to answer `--protocol`. Anything that goes wrong (a
//! lock wait past its bound, a folder it can't make) warns on stderr and
//! still runs the program.
//!
//! Settings:
//! - `FIRST_LAUNCH_DIR`: the folder holding the lock. Else the machine
//!   profile's `first_launch_dir`, else `first-launch` in the account's
//!   cache folder. On macOS, `getconf DARWIN_USER_CACHE_DIR` finds it. On
//!   Linux, it is `$XDG_CACHE_HOME` or `$HOME/.cache`. Found on first
//!   launches only.
//! - `FIRST_LAUNCH_WAIT`: seconds to wait for the lock (default 120).
//! - `FIRST_LAUNCH_NEXT`: a runner to run the real command through, split
//!   on whitespace as cargo splits a runner setting, never globbed. The
//!   next runner runs without the setting, so a chain ends there.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Behaviour version reported by an explicit `--protocol` invocation.
pub const PROTOCOL: u32 = 2;

/// How long a first launch waits for the lock unless `FIRST_LAUNCH_WAIT`
/// says otherwise.
const DEFAULT_WAIT_S: u64 = 120;

/// The folder beside `deps/` that holds the markers.
const MARKERS: &str = ".first-launch";

/// The runner, given its arguments (the program and the program's own):
/// it `exec`s the program and returns only when it couldn't, with the
/// exit status a shell gives then. The executable supplies the environment
/// reader for resolving the Linux cache folder.
pub fn run(args: &[OsString], read_env: impl Fn(&str) -> Option<OsString>) -> i32 {
    let Some(program) = args.first() else {
        eprintln!("first-launch: usage: mdkg-first-launch <program> [args...]");
        return 64;
    };
    if args.len() == 1 && program == "--protocol" {
        println!("{PROTOCOL}");
        return 0;
    }
    let program = Path::new(program);
    if let Some(seen) = unseen_test_program(program) {
        first_launch(program, &seen, read_env);
    }
    exec(args)
}

/// The one place this crate starts a process: the first launch, the
/// cache folder's lookup and the real command's `exec`.
fn command(program: impl AsRef<OsStr>) -> Command {
    Command::new(program)
}

/// Where a test program's marker goes, and its name.
#[derive(Debug)]
struct Seen {
    folder: PathBuf,
    name: OsString,
    marker: PathBuf,
}

/// A test program (a file in a `deps` folder) with no marker for its
/// current file, or `None` for anything else, which runs directly.
fn unseen_test_program(program: &Path) -> Option<Seen> {
    let deps = program.parent()?;
    if deps.file_name()? != "deps" {
        return None;
    }
    let meta = fs::metadata(program).ok()?;
    if !meta.is_file() {
        return None;
    }
    let base = program.file_name()?.to_owned();
    let folder = deps.parent()?.join(MARKERS);
    let mut name = base.clone();
    name.push(format!(
        "-{}-{}-{}-{}",
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec()
    ));
    let marker = folder.join(&name);
    if fs::symlink_metadata(&marker).is_ok() {
        return None;
    }
    Some(Seen {
        folder,
        name: base,
        marker,
    })
}

/// How a first launch under the lock ended.
#[derive(Debug, PartialEq, Eq)]
enum Warm {
    /// It exited 0: recorded.
    Listed,
    /// It ran and failed, so it was scanned: not recorded, no warning.
    Failed,
    /// A signal killed it twice: not recorded.
    KilledTwice,
}

fn first_launch(program: &Path, seen: &Seen, read_env: impl Fn(&str) -> Option<OsString>) {
    let base = seen.name.to_string_lossy();
    let dir = match lock_folder(read_env) {
        Ok(dir) => dir,
        Err(why) => {
            eprintln!("first-launch: no cache folder ({why}); running {base} without the lock");
            return;
        }
    };
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!(
            "first-launch: no cache folder ({}: {e}); running {base} without the lock",
            dir.display()
        );
        return;
    }
    if let Err(e) = fs::create_dir_all(&seen.folder) {
        eprintln!(
            "first-launch: no marker folder ({}: {e}); running {base} without the lock",
            seen.folder.display()
        );
        return;
    }
    let lock = dir.join("lock");
    let wait = wait_setting();
    let _held = match mdkg_lock::take(&lock, wait) {
        Ok(held) => held,
        Err(mdkg_lock::LockError::TimedOut) => {
            eprintln!(
                "first-launch: waited {}s for {}; running {base} without it",
                wait.as_secs(),
                lock.display()
            );
            return;
        }
        Err(e) => {
            eprintln!(
                "first-launch: the lock at {} failed ({e}); running {base} without it",
                lock.display()
            );
            return;
        }
    };
    // Another run may have launched it while this one waited.
    if fs::symlink_metadata(&seen.marker).is_ok() {
        return;
    }
    match warm_up(program) {
        Warm::Listed => record(seen),
        Warm::Failed => {}
        Warm::KilledTwice => eprintln!(
            "first-launch: {base}'s first launch was killed twice under {}; running it without the lock",
            lock.display()
        ),
    }
    // Dropping `_held` here releases the lock before the real command runs.
}

/// The first launch, under the lock: once more if a signal killed it.
fn warm_up(program: &Path) -> Warm {
    for _ in 0..2 {
        let status = command(program)
            .args(["--list", "--format", "terse"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match status {
            Ok(status) if status.success() => return Warm::Listed,
            Ok(status) if status.signal().is_some() => {}
            _ => return Warm::Failed,
        }
    }
    Warm::KilledTwice
}

/// Records the program as seen, dropping its older markers (its earlier
/// links in this folder) first.
fn record(seen: &Seen) {
    if let Ok(entries) = fs::read_dir(&seen.folder) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if is_marker_of(&name, &seen.name) && entry.path() != seen.marker {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let _ = File::create(&seen.marker);
}

/// Whether `name` is a marker of the program called `program`:
/// `<program>-<device>-<inode>-<seconds>-<nanoseconds>`.
fn is_marker_of(name: &OsStr, program: &OsStr) -> bool {
    let name = name.as_bytes();
    let program = program.as_bytes();
    let Some(rest) = name.strip_prefix(program) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(b"-") else {
        return false;
    };
    let fields: Vec<&[u8]> = rest.split(|&b| b == b'-').collect();
    fields.len() == 4
        && fields
            .iter()
            .all(|f| !f.is_empty() && f.iter().all(u8::is_ascii_digit))
}

fn wait_setting() -> Duration {
    let seconds = std::env::var("FIRST_LAUNCH_WAIT")
        .ok()
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_WAIT_S);
    Duration::from_secs(seconds)
}

/// The folder holding the lock: `FIRST_LAUNCH_DIR`, else the machine
/// profile's `first_launch_dir`, else `first-launch` in the account's
/// cache folder.
fn lock_folder(read_env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("FIRST_LAUNCH_DIR").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    match mdkg_lock::first_launch_dir() {
        Ok(Some(dir)) => return Ok(dir),
        Ok(None) => {}
        Err(why) => eprintln!("first-launch: {why}; ignoring the profile's first_launch_dir"),
    }
    default_lock_folder(read_env)
}

#[cfg(target_os = "macos")]
fn default_lock_folder(_read_env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    let out = command("/usr/bin/getconf")
        .arg("DARWIN_USER_CACHE_DIR")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "getconf DARWIN_USER_CACHE_DIR failed".to_owned())?;
    let mut cache = out.stdout;
    while cache
        .last()
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/')
    {
        cache.pop();
    }
    if !out.status.success() || cache.is_empty() {
        return Err("getconf DARWIN_USER_CACHE_DIR failed".to_owned());
    }
    Ok(PathBuf::from(OsString::from_vec(cache)).join("first-launch"))
}

#[cfg(target_os = "linux")]
fn default_lock_folder(read_env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    let absolute = |name: &str| {
        read_env(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let cache = absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".cache")))
        .ok_or("no absolute XDG_CACHE_HOME or HOME")?;
    Ok(cache.join("first-launch"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn default_lock_folder(_read_env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    Err("no default cache folder for this platform".into())
}

/// The real command, through `FIRST_LAUNCH_NEXT` when that names a
/// runner. Returns only when `exec` failed, with a shell's status for it.
fn exec(args: &[OsString]) -> i32 {
    let next = std::env::var_os("FIRST_LAUNCH_NEXT").unwrap_or_default();
    let mut argv = runner_words(&next);
    argv.extend(args.iter().cloned());
    let Some((program, rest)) = argv.split_first() else {
        return 64;
    };
    let err = command(program)
        .args(rest)
        .env_remove("FIRST_LAUNCH_NEXT")
        .exec();
    eprintln!("first-launch: {}: {err}", Path::new(program).display());
    if err.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

/// A runner setting split on whitespace (space, tab, newline), as cargo
/// and a shell's default IFS split it; never globbed.
pub fn runner_words(setting: &OsStr) -> Vec<OsString> {
    setting
        .as_bytes()
        .split(|b| matches!(b, b' ' | b'\t' | b'\n'))
        .filter(|word| !word.is_empty())
        .map(|word| OsString::from_vec(word.to_vec()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_match_only_their_program() {
        let program = OsStr::new("fake_tests-0123456789abcdef");
        let ok = OsStr::new("fake_tests-0123456789abcdef-16777232-123-1700000000-5");
        assert!(is_marker_of(ok, program));
        for other in [
            "fake_tests-0123456789abcdef-x-123-1700000000-5",
            "fake_tests-0123456789abcdef-1-2-3",
            "fake_tests-0123456789abcdef-1-2-3-4-5",
            "fake_tests-0123456789abcdef",
            "fake_tests-0123456789abcdef-more-1-2-3-4",
            "other_tests-0123456789abcdef-1-2-3-4",
        ] {
            assert!(!is_marker_of(OsStr::new(other), program), "{other}");
        }
    }

    #[test]
    fn runner_settings_split_on_whitespace_only() {
        let words = runner_words(OsStr::new("  /usr/bin/env\tA=b  *\n"));
        assert_eq!(words, ["/usr/bin/env", "A=b", "*"]);
        assert!(runner_words(OsStr::new("   ")).is_empty());
    }
}
