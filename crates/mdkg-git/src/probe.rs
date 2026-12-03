//! After a repository open was refused: whether the repository git finds
//! from a folder names a graph ref, asked with plain git, so a refused open
//! never falls back to a checkout's `.mdkg` in a clone that may be in ref
//! mode (Terra #10293).

use std::path::Path;
use std::time::Duration;

/// After a refused open: whether the repository git finds from `dir`
/// names a graph ref (`Some(true)` also when its config can't be read),
/// `None` when git opens no repository there. Plain git, not the checked
/// command builder (whose check just refused), with no inherited `GIT_*`
/// variable, no hooks, and includes never followed, so a relative include
/// can't make it fail open. Each git call runs within `limit`, at most
/// [`PROBE_LIMIT`]: the caller's setting, never read here.
pub fn probe_graph_ref(dir: &Path, limit: Duration) -> Option<bool> {
    // A folder that doesn't exist holds no repository; checked before
    // spawning, so a git that can't start for any other reason (no git,
    // no processes or descriptors left) fails closed (Terra #10802).
    if !dir.is_dir() {
        return None;
    }
    let (program, path) = crate::git_program();
    let git = |args: &[&std::ffi::OsStr]| {
        let mut c = std::process::Command::new(program);
        c.env("PATH", path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");
        for (key, _) in std::env::vars_os() {
            let k = key.to_string_lossy();
            if k.starts_with("GIT_") && k != "GIT_TERMINAL_PROMPT" && k != "GIT_OPTIONAL_LOCKS" {
                c.env_remove(&key);
            }
        }
        c.current_dir(dir)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args);
        bounded(c, limit)
    };
    // A git that doesn't answer in time (a FIFO planted in the git
    // folder), or can't start, is unknown: fail closed, as the refused
    // open already did. One that answers it's not a repository: checkout
    // mode.
    // Plain `--git-common-dir` (every git has it; `--path-format` needs
    // 2.31, and an old git is one reason an open is refused): a relative
    // answer is relative to `dir`, where git ran.
    let common = match git(&["rev-parse".as_ref(), "--git-common-dir".as_ref()]) {
        Ok(out) if out.status.success() => out,
        Ok(_) => return None,
        Err(Bounded::NoStart | Bounded::TimedOut) => return Some(true),
    };
    let common = String::from_utf8_lossy(&common.stdout).trim().to_owned();
    if common.is_empty() || common.starts_with('-') {
        // A repository git opened but whose answer makes no sense: unknown.
        return Some(true);
    }
    let common = dir.join(common);
    let config = common.join("config");
    // `config --file` reads a missing file as empty (exit 1, "unset"): a
    // common folder without its config file (an old git's answer from a
    // subfolder, relative to the top) is unknown, so fail closed (Terra
    // #10861).
    if !std::fs::symlink_metadata(&config).is_ok_and(|m| m.is_file()) {
        return Some(true);
    }
    let named = git(&[
        "config".as_ref(),
        "--no-includes".as_ref(),
        "--file".as_ref(),
        config.as_os_str(),
        "--get".as_ref(),
        "mdkg.graph.ref".as_ref(),
    ]);
    // Unset (exit 1) is checkout mode; anything else, an unreadable
    // config included, counts as named.
    Some(!matches!(named, Ok(o) if o.status.code() == Some(1)))
}

/// Why [`bounded`] has no output.
enum Bounded {
    /// The command couldn't start (no such folder, no git).
    NoStart,
    /// It didn't finish within the time limit, and was killed.
    TimedOut,
}

/// The longest one probe git call may run: it runs only after an open
/// was refused, which may itself have waited out the full git time limit
/// (a planted FIFO), so it gets a few seconds, or the caller's git time
/// limit when that is shorter (Terra #10725).
pub const PROBE_LIMIT: Duration = Duration::from_secs(5);

/// Runs `cmd` with no input, within `limit` (at most [`PROBE_LIMIT`]); one
/// that doesn't finish in time is killed.
fn bounded(
    mut cmd: std::process::Command,
    limit: Duration,
) -> Result<std::process::Output, Bounded> {
    use std::io::Read as _;
    let limit = limit.min(PROBE_LIMIT);
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|_| Bounded::NoStart)?;
    let mut stdout = child.stdout.take().ok_or(Bounded::NoStart)?;
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).ok();
        send.send(out).ok();
    });
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = recv
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap_or_default();
                return Ok(std::process::Output {
                    status,
                    stdout,
                    stderr: Vec::new(),
                });
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                child.kill().ok();
                child.wait().ok();
                return Err(Bounded::TimedOut);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PROBE_LIMIT, probe_graph_ref};
    use std::path::Path;
    use std::process::Command;

    fn nanos() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    }

    /// The refused-open probe asks git only what every supported git
    /// answers: an old git is one reason an open is refused (Terra #10725).
    #[test]
    fn the_probe_needs_no_new_git_option() {
        let src =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/probe.rs"))
                .expect("source");
        let start = src.find("fn probe_graph_ref").expect("probe");
        let end = src[start..].find("\n}\n").expect("end") + start;
        let probe: String = src[start..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!probe.contains("--path-format"), "{probe}");
        assert!(probe.contains("\"--git-common-dir\""), "{probe}");
    }

    #[test]
    fn a_relative_common_dir_resolves_against_the_folder() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-probe-{}-{}", std::process::id(), nanos()));
        std::fs::create_dir_all(&dir).expect("fixture");
        let dir = dir.canonicalize().expect("canonical");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}");
        };
        crate::test_git::init(&dir, "trunk");
        git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
        // From the top, git answers `.git`, relative.
        assert_eq!(probe_graph_ref(&dir, PROBE_LIMIT), Some(true));
        git(&["config", "--unset", "mdkg.graph.ref"]);
        assert_eq!(probe_graph_ref(&dir, PROBE_LIMIT), Some(false));
        // A folder that doesn't exist holds no repository.
        assert_eq!(
            probe_graph_ref(&dir.join("missing/nested"), PROBE_LIMIT),
            None
        );
        // A repository whose common folder has no config file can't say,
        // so the probe fails closed rather than reading "unset".
        std::fs::rename(dir.join(".git/config"), dir.join(".git/config.away"))
            .expect("move config");
        assert_eq!(probe_graph_ref(&dir, PROBE_LIMIT), Some(true));
        std::fs::rename(dir.join(".git/config.away"), dir.join(".git/config"))
            .expect("restore config");
        std::fs::remove_dir_all(&dir).ok();
        let outside =
            std::env::temp_dir().join(format!("mdkg-nogit-{}-{}", std::process::id(), nanos()));
        std::fs::create_dir_all(&outside).expect("dir");
        assert_eq!(probe_graph_ref(&outside, PROBE_LIMIT), None);
        std::fs::remove_dir_all(&outside).ok();
    }
}
