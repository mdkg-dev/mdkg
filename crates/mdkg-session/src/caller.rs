//! Who may have a command judged as another process, and that process's
//! folder and program, read in place.
//!
//! A command's turn checks judge its caller: the ancestry from a process
//! (the launcher and the pid-bound harness of a live turn), and the turn
//! mark, `$MDKG_ACTOR` and working folder that process runs with. Each
//! check takes the caller (`mdkg_ops::caller::Caller`), so a judgment is
//! per call, never a property of the process that runs it.
//!
//! The CLI judges itself unless a trusted service passes
//! `--as-caller-pid <pid>`. A local service that runs mail and status
//! commands for its own clients is no turn's child, so it would be judged
//! instead of them. With the flag, the pid is the proof: the ancestry
//! walked is the caller's, and the turn it runs in is found from the
//! repository's live-turn records by that ancestry alone
//! ([`crate::approval::turn_of`]; the kernel's `caller::of_pid` builds the
//! caller from it). That turn's mark and agent are the caller's, and its
//! worktree is the caller's folder. A caller in no turn is a session with
//! none: no mark, no named actor, and its own folder ([`folder`](crate::seam::procs::folder)).
//! Nothing is read from the service's or the caller's environment. Nothing else
//! changes: no new authority, only today's checks aimed at the real caller.
//!
//! Only a trusted service may pass the flag: the process that ran this
//! command (its parent) must be an executable that
//! `coordination.trusted_callers` names, in the user config alone
//! (`~/.config/mdkg/config.json`, or `$XDG_CONFIG_HOME/mdkg/config.json`).
//! The project config is committed and the machine-local one sits in the
//! shared `.git` folder every worker can write, so neither widens who is
//! trusted, as for delegations and `serve.listen`. The default is none.
//! Otherwise the flag is refused with `run.caller_untrusted`. A program
//! that links the library instead is trusted by linking, and builds its
//! caller itself.
//!
//! A caller that has exited, or can't be seen, is refused with
//! `run.caller_unreadable`: never judged as this process.
//!
//! Like every turn check, a guard rail on one machine, not a boundary: a
//! pid can be reused between the service reading it and this check, and a
//! trusted service is believed about whose pid it passes.

use std::path::{Path, PathBuf};

use crate::error::{CODE_CALLER_UNREADABLE, CODE_CALLER_UNTRUSTED, RunError};

/// The setting that names trusted callers, in the user config.
pub const SETTING: &str = "coordination.trusted_callers";

/// What `coordination.trusted_callers` trusts: listed programs, and
/// listed folders, any executable directly in one of which is trusted (a
/// service that restages its binary under a new name for each build).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Trusted {
    /// Real paths of listed programs.
    pub programs: Vec<PathBuf>,
    /// Real paths of listed folders.
    pub folders: Vec<PathBuf>,
    /// Entries left out, as listed, each with why (for `doctor`).
    pub ignored: Vec<(PathBuf, String)>,
}

impl Trusted {
    /// Whether nothing is trusted.
    pub fn is_empty(&self) -> bool {
        self.programs.is_empty() && self.folders.is_empty()
    }

    /// Whether the executable at real path `exe` is trusted: a listed
    /// program, or a file fit to run ([`fit`]) directly in a listed folder,
    /// never in one of its subfolders.
    pub fn trusts(&self, exe: &Path) -> bool {
        self.programs.iter().any(|p| p == exe)
            || (exe
                .parent()
                .is_some_and(|dir| self.folders.iter().any(|f| f == dir))
                && fit(exe))
    }
}

/// The trusted callers, from the user config at `user` alone: none when
/// the file or the setting is absent. A value that isn't a list of
/// absolute paths is an error, and so is a user config inside a Git
/// worktree (as for delegations): an agent can point `$XDG_CONFIG_HOME` at
/// a file it wrote in its checkout.
///
/// An entry ending in `/`, or naming a folder, is a folder entry: kept
/// only when the path as listed isn't a link and the folder is owned by
/// this user and writable by neither group nor others, so no one else can
/// put a program in it. Any other entry is a program, kept only when its
/// real path is a file owned by this user or by root that no group or
/// other user can write, as for the other programs mdkg runs for software
/// around it. Both are compared by their real paths. An entry left out is
/// listed in [`Trusted::ignored`] with why.
pub fn trusted_callers(user: Option<&Path>) -> Result<Trusted, String> {
    let mut out = Trusted::default();
    let Some(path) = user else {
        return Ok(out);
    };
    let Some(input) = crate::approval::user_settings(path)? else {
        return Ok(out);
    };
    let Some(value) = input.value.pointer("/coordination/trusted_callers") else {
        return Ok(out);
    };
    let bad = || format!("{SETTING} in the user config must be a list of absolute paths");
    let list = value.as_array().ok_or_else(bad)?;
    for item in list {
        let listed = item.as_str().ok_or_else(bad)?;
        let p = Path::new(listed);
        if !p.is_absolute() {
            return Err(bad());
        }
        match entry(listed) {
            Ok(Entry::Program(real)) => out.programs.push(real),
            Ok(Entry::Folder(real)) => out.folders.push(real),
            Err(why) => out.ignored.push((p.to_path_buf(), why)),
        }
    }
    Ok(out)
}

/// [`trusted_callers`] from this user's config, found as every command
/// finds it (`$XDG_CONFIG_HOME/mdkg/config.json`, else
/// `~/.config/mdkg/config.json`).
pub fn user_trusted_callers() -> Result<Trusted, String> {
    user_config().and_then(|user| trusted_callers(user.as_deref()))
}

/// This user's config file, as every command finds it from this process's
/// environment (`$XDG_CONFIG_HOME/mdkg/config.json`, else
/// `~/.config/mdkg/config.json`); `None` with neither variable set.
pub fn user_config() -> Result<Option<PathBuf>, String> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let environment = mdkg_format::settings::Environment {
        home: home.as_deref(),
        xdg_config_home: xdg.as_deref(),
        git: None,
    };
    mdkg_format::settings::Paths::user_path(environment).map_err(|e| e.to_string())
}

enum Entry {
    Program(PathBuf),
    Folder(PathBuf),
}

/// One listed entry, judged; `Err` says why it's left out.
fn entry(listed: &str) -> Result<Entry, String> {
    use std::os::unix::fs::MetadataExt as _;
    // Looked up without its trailing `/`, which would follow a link at the
    // end.
    let trimmed = listed.trim_end_matches('/');
    let path = Path::new(if trimmed.is_empty() { "/" } else { trimmed });
    let slash = listed.ends_with('/');
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("it can't be read: {e}"))?;
    let program = || {
        let real = std::fs::canonicalize(path).map_err(|e| format!("it can't be resolved: {e}"))?;
        if fit(&real) {
            Ok(Entry::Program(real))
        } else {
            Err("it isn't a file owned by you or root that only its owner can write".to_string())
        }
    };
    if meta.file_type().is_symlink() {
        // A link to a program is followed, as before folders were listed;
        // a link to a folder never is.
        if slash || std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
            return Err("it is a link to a folder; list the folder itself".into());
        }
        return program();
    }
    if !meta.is_dir() {
        if slash {
            return Err("it ends in `/` but isn't a folder".into());
        }
        return program();
    }
    // A `.` or `..` part looks up the part before it first: `link/.` is
    // the folder a link points to, and isn't a link itself.
    if listed.split('/').any(|part| part == "." || part == "..") {
        return Err("it has a `.` or `..` part; list the folder by its plain path".into());
    }
    if meta.uid() != rustix::process::getuid().as_raw() {
        return Err("the folder isn't yours".into());
    }
    if meta.mode() & 0o022 != 0 {
        return Err("the folder can be written by group or others".into());
    }
    std::fs::canonicalize(path)
        .map(Entry::Folder)
        .map_err(|e| format!("it can't be resolved: {e}"))
}

/// A file owned by this user or root, writable by neither group nor others.
fn fit(real: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(real).is_ok_and(|m| {
        m.is_file()
            && (m.uid() == rustix::process::getuid().as_raw() || m.uid() == 0)
            && m.mode() & 0o022 == 0
    })
}

/// Checks that this process may judge the process `pid` instead of
/// itself (`--as-caller-pid`): the process that ran this one must be one
/// `trusted` ([`Trusted::trusts`], by its real path), and `pid` a live process of
/// this user's other than this one and its parent. Nothing is read from
/// `pid` but that it runs.
pub fn vouch(pid: u32, trusted: &Trusted) -> Result<(), RunError> {
    const FLAG: &str = "--as-caller-pid";
    vouch_parent(pid, trusted, FLAG).map_err(|e| {
        if e.code == CODE_CALLER_UNTRUSTED {
            e.with_hint(listed("passes --as-caller-pid; run the command without it"))
        } else {
            e
        }
    })
}

/// The parent rule of [`vouch`], its refusals naming `what`.
fn vouch_parent(pid: u32, trusted: &Trusted, what: &str) -> Result<(), RunError> {
    let unreadable = |why: &str| unreadable(what, why);
    let untrusted = |why: &str| untrusted(what, why);
    if trusted.is_empty() {
        return Err(untrusted(&format!("{SETTING} names no program")));
    }
    let parent = rustix::process::getppid()
        .map(|p| p.as_raw_nonzero().get() as u32)
        .filter(|p| *p > 1)
        .ok_or_else(|| untrusted("this command's parent process is gone"))?;
    if pid <= 1 || pid == std::process::id() || pid == parent {
        return Err(unreadable(
            "it names this command or its parent, not a caller",
        ));
    }
    let exe = program(parent)
        .and_then(|e| std::fs::canonicalize(e).ok())
        .ok_or_else(|| untrusted("this command's parent's program can't be read"))?;
    if !trusted.trusts(&exe) {
        return Err(untrusted(&format!(
            "this command's parent isn't a program {SETTING} names, or one directly in a \
             folder it names"
        )));
    }
    require_running(
        what,
        "the caller has exited, or isn't this user's process",
        crate::seam::procs::running(pid),
    )
}

/// Checks that a program linking the kernel's library may have a call
/// judge the process `pid` instead of itself. `trusted` must trust either
/// `host`, the real path of the host's own executable (DECISION 3,
/// 2026-11-12), or the program that ran this process, read from the OS
/// as [`vouch`] reads it (the `--as-caller-pid` rule). `pid` must be a
/// live process of this user's other than the host (and, by the second
/// rule, other than its parent).
pub fn vouch_call(pid: u32, host: &Path, trusted: &Trusted) -> Result<(), RunError> {
    const WHAT: &str = "a call for another process";
    if !trusted.trusts(host) {
        return vouch_parent(pid, trusted, WHAT).map_err(|e| {
            if e.code == CODE_CALLER_UNTRUSTED {
                untrusted(
                    WHAT,
                    &format!(
                        "neither this program nor the program that ran it is one {SETTING} \
                         names, or one directly in a folder it names"
                    ),
                )
                .with_hint(listed("may judge another process; judge this one instead"))
            } else {
                e
            }
        });
    }
    let why = "the caller has exited, or isn't another process of this user's";
    if pid <= 1 || pid == std::process::id() {
        return Err(unreadable(WHAT, why));
    }
    require_running(WHAT, why, crate::seam::procs::running(pid))
}

fn require_running(what: &str, why: &str, running: std::io::Result<bool>) -> Result<(), RunError> {
    match running {
        Ok(true) => Ok(()),
        Ok(false) => Err(unreadable(what, why)),
        Err(error) => Err(RunError::failure(
            CODE_CALLER_UNREADABLE,
            format!("{what} was refused: {error}; nothing ran"),
        )),
    }
}

/// `run.caller_untrusted`: `what` (the flag, or a library call) was
/// refused because no trusted program asked for it.
fn untrusted(what: &str, why: &str) -> RunError {
    RunError::usage(CODE_CALLER_UNTRUSTED, format!("{what} was refused: {why}"))
}

/// The hint for [`untrusted`]: only a listed program `does` it.
fn listed(does: &str) -> String {
    format!(
        "only a program that `{SETTING}` in your user config (~/.config/mdkg/config.json) \
         names {does}"
    )
}

/// `run.caller_unreadable`: the caller `what` names can't be judged.
fn unreadable(what: &str, why: &str) -> RunError {
    RunError::failure(
        CODE_CALLER_UNREADABLE,
        format!("{what} was refused: {why}; nothing ran"),
    )
    .with_hint("the caller must still run, as this user")
}

/// The executable `pid` runs, read in-process
/// ([`crate::seam::procs::identity`]).
fn program(pid: u32) -> Option<PathBuf> {
    match crate::seam::procs::identity(pid) {
        crate::seam::procs::Lookup::Found(i) => i.executable,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seam::procs::folder;

    #[test]
    fn unsupported_caller_liveness_reports_the_platform_refusal() {
        let error = require_running(
            "a call for another process",
            "the caller has exited",
            Err(std::io::ErrorKind::Unsupported.into()),
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_CALLER_UNREADABLE);
        assert!(error.message.contains("unsupported"), "{error}");
        assert!(error.hint.is_none());
    }

    #[test]
    fn a_process_folder_is_read_in_place() {
        let dir = std::env::temp_dir().join(format!("mdkg-folder-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&dir)
            .spawn()
            .unwrap();
        let spawned = mdkg_git::children::spawned_here();
        let read = folder(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(mdkg_git::children::spawned_here(), spawned);
        assert_eq!(
            read.map(|p| std::fs::canonicalize(p).unwrap()),
            Some(std::fs::canonicalize(&dir).unwrap())
        );
        std::fs::remove_dir_all(&dir).ok();
        // No such process: nothing.
        assert_eq!(folder(u32::MAX >> 1), None);
    }

    #[test]
    fn a_process_program_is_read_in_place() {
        let me = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let read = program(std::process::id()).unwrap();
        assert_eq!(std::fs::canonicalize(read).unwrap(), me);
        // No such process: nothing.
        assert_eq!(program(u32::MAX >> 1), None);
    }

    #[test]
    fn trusted_callers_come_from_the_user_file_as_absolute_paths() {
        let dir = std::env::temp_dir().join(format!("mdkg-caller-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let file = dir.join("config.json");
        assert_eq!(trusted_callers(None), Ok(Trusted::default()));
        assert_eq!(trusted_callers(Some(&file)), Ok(Trusted::default()));
        std::fs::write(&file, r#"{"coordination": {"leases": {}}}"#).unwrap();
        assert_eq!(trusted_callers(Some(&file)), Ok(Trusted::default()));
        use std::os::unix::fs::PermissionsExt as _;
        let exe = dir.join("svc");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let open = dir.join("open");
        std::fs::write(&open, "").unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        // Missing, writable by others, or a file listed as a folder: left
        // out, each with why.
        let listed = serde_json::json!({"coordination": {"trusted_callers": [
            exe, dir.join("missing"), open, format!("{}/", exe.display()),
        ]}});
        std::fs::write(&file, listed.to_string()).unwrap();
        let t = trusted_callers(Some(&file)).unwrap();
        assert_eq!(t.programs, vec![exe.clone()]);
        assert!(t.folders.is_empty());
        assert_eq!(t.ignored.len(), 3, "{t:?}");
        assert!(t.trusts(&exe));
        assert!(!t.trusts(&open));
        for bad in [r#""svc""#, r#"["svc"]"#, "[1]"] {
            std::fs::write(
                &file,
                format!(r#"{{"coordination": {{"trusted_callers": {bad}}}}}"#),
            )
            .unwrap();
            assert!(trusted_callers(Some(&file)).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A folder entry (with or without a trailing `/`) trusts any program
    /// fit to run directly in it, never in a subfolder, and only when the
    /// folder is this user's, isn't group- or world-writable and isn't
    /// listed through a link.
    #[test]
    fn a_folder_entry_trusts_programs_directly_in_a_private_folder_of_yours() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        };
        let dir = std::env::temp_dir().join(format!("mdkg-callerdir-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let file = dir.join("config.json");
        let list = |entries: &[String]| {
            std::fs::write(
                &file,
                serde_json::json!({"coordination": {"trusted_callers": entries}}).to_string(),
            )
            .unwrap();
            trusted_callers(Some(&file)).unwrap()
        };
        let stage = dir.join("stage");
        let sub = stage.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        mode(&stage, 0o755);
        let built = stage.join("svc-0123abcd");
        let nested = sub.join("svc");
        let open = stage.join("open");
        for (f, m) in [(&built, 0o755), (&nested, 0o755), (&open, 0o777)] {
            std::fs::write(f, "").unwrap();
            mode(f, m);
        }
        for listed in [format!("{}/", stage.display()), stage.display().to_string()] {
            let t = list(std::slice::from_ref(&listed));
            assert_eq!(t.folders, vec![stage.clone()], "{listed}");
            assert!(t.ignored.is_empty(), "{t:?}");
            // R1: directly in it, not in a subfolder; R3's fitness still
            // applies to the program.
            assert!(t.trusts(&built));
            assert!(!t.trusts(&nested));
            assert!(!t.trusts(&open));
            assert!(!t.trusts(&stage));
        }
        // R2: a link to the folder, a folder others can write, and one
        // that isn't this user's (root's) are ignored, each with why.
        let link = dir.join("link");
        std::os::unix::fs::symlink(&stage, &link).unwrap();
        for listed in [format!("{}/", link.display()), link.display().to_string()] {
            let t = list(&[listed]);
            assert!(t.is_empty(), "{t:?}");
            assert!(t.ignored[0].1.contains("link"), "{t:?}");
            assert!(!t.trusts(&built));
        }
        // Nor through a `.` or `..` part, which looks the link up first
        // (`link/.` is the folder, not a link), even of the folder itself.
        for listed in [
            format!("{}/.", link.display()),
            format!("{}/./", link.display()),
            format!("{}/sub/..", link.display()),
            format!("{}/.", stage.display()),
        ] {
            let t = list(std::slice::from_ref(&listed));
            assert!(t.is_empty(), "{listed}: {t:?}");
            assert!(t.ignored[0].1.contains("plain path"), "{t:?}");
            assert!(!t.trusts(&built));
        }
        mode(&stage, 0o775);
        let t = list(&[stage.display().to_string()]);
        assert!(
            t.is_empty() && t.ignored[0].1.contains("group or others"),
            "{t:?}"
        );
        mode(&stage, 0o757);
        let t = list(&[stage.display().to_string()]);
        assert!(
            t.is_empty() && t.ignored[0].1.contains("group or others"),
            "{t:?}"
        );
        mode(&stage, 0o755);
        let t = list(&["/usr/bin/".into()]);
        assert!(
            t.is_empty() && t.ignored[0].1.contains("isn't yours"),
            "{t:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
