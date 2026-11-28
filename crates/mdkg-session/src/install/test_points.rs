//! The installer's test support: code a test runs at one point of an
//! install, once, on its own thread ([`on`], [`fire`]), a pause between a
//! command's manifest read and its write ([`pause`]), the scratch
//! projects the tests install into ([`root`], [`skill`]), and the parts of
//! the undo record a test reads or writes by hand. Built only for tests:
//! this crate's, and (through the internal `__test-points` feature) mdkg-run's
//! installer tests, which drive these paths through `mdkg install`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::Planned;
use crate::error::RunError;

type Points = HashMap<&'static str, Box<dyn FnOnce()>>;

thread_local! {
    /// Each runs once, the next time install on this thread reaches its
    /// point: a swap made there comes as a running agent's would.
    static POINTS: RefCell<Points> = RefCell::new(Points::new());
}

/// Runs the code set for `point` on this thread, if any, once.
pub fn fire(point: &'static str) {
    if let Some(f) = POINTS.with(|h| h.borrow_mut().remove(point)) {
        f();
    }
}

/// Sets `f` to run the next time this thread reaches `point`.
pub fn on(point: &'static str, f: impl FnOnce() + 'static) {
    POINTS.with(|h| h.borrow_mut().insert(point, Box::new(f)));
}

/// A test's pause between a command's manifest read and its write, for
/// one project root.
pub mod pause {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, Sender};

    pub type Hook = (PathBuf, Sender<()>, Receiver<()>);
    pub static AT: Mutex<Option<Hook>> = Mutex::new(None);

    /// Tells the test it got here, then waits for it, once.
    pub fn here(root: &Path) {
        let hook = {
            let mut at = AT.lock().unwrap_or_else(|e| e.into_inner());
            match at.as_ref() {
                Some((r, _, _)) if r == root => at.take(),
                _ => None,
            }
        };
        if let Some((_, reached, resume)) = hook {
            let _ = reached.send(());
            let _ = resume.recv();
        }
    }
}

/// A fresh scratch project root in the temp folder.
pub fn root(name: &str) -> PathBuf {
    let r = std::env::temp_dir().join(format!("mdkg-install-{name}-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(&r).expect("root");
    r
}

/// Writes skill `s` into `r`'s `.mdkg/skills`, replacing it: a SKILL.md
/// and `files`.
pub fn skill(r: &Path, files: &[(&str, &str)]) {
    let d = r.join(".mdkg/skills/s");
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).expect("d");
    fs::write(d.join("SKILL.md"), "x").expect("w");
    for (f, text) in files {
        let path = d.join(f);
        fs::create_dir_all(path.parent().expect("parent")).expect("d");
        fs::write(path, text).expect("w");
    }
}

/// A file's Unix permission bits; `None` off Unix, or when it isn't there.
pub fn mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// A read install couldn't make.
pub const CODE_READ: &str = super::CODE_READ;
/// A write install couldn't make.
pub const CODE_WRITE: &str = super::CODE_WRITE;
/// How deep a skill's folders may go.
pub const MAX_SKILL_DEPTH: usize = super::mirrors::MAX_SKILL_DEPTH;
/// The checkout's id file, in its git folder.
pub const CHECKOUT_ID: &str = super::record::CHECKOUT_ID;
/// The record of install's lines in the clone's `info/exclude`.
pub const EXCLUDE_RECORD: &str = super::ignore::EXCLUDE_RECORD;
/// The record of install's lines in `.gitignore`.
pub const IGNORE_RECORD: &str = super::ignore::IGNORE_RECORD;
/// The suffix of a set-aside's successor record.
pub const NEXT: &str = super::record::NEXT;

/// The checkout's id, as the undo record names it.
pub fn checkout_stamp(root: &Path) -> String {
    super::record::checkout_stamp(root)
}

/// The SHA-256 the undo record names an object by.
pub fn sha256(bytes: &[u8]) -> String {
    super::sha256(bytes)
}

/// The lines the exclude record in `dir` owns: none without a record.
pub fn exclude_record_lines(root: &Path, dir: &Path) -> Result<Vec<String>, RunError> {
    Ok(super::ignore::load_exclude_record(root, dir)?
        .unwrap_or_default()
        .lines)
}

/// An install's record of a plan, saved before it writes ([`record_before`]).
#[derive(Debug)]
pub struct Recorded(super::record::Manifest);

/// Install's first step: the record of `plan`, saved before it writes.
pub fn record_before(root: &Path, dir: &Path, plan: &[Planned]) -> Result<Recorded, RunError> {
    super::record::record_before(root, dir, plan).map(Recorded)
}

/// Install's second step: `plan` written, with no record.
pub fn apply_all(root: &Path, plan: &[Planned]) -> Result<(), RunError> {
    super::apply::apply_all(root, plan)
}

/// Install's last step: the record confirmed where `plan` was written.
pub fn record_after(
    root: &Path,
    dir: &Path,
    recorded: Recorded,
    plan: &[Planned],
) -> Result<(), RunError> {
    super::record::record_after(root, dir, recorded.0, plan)
}
