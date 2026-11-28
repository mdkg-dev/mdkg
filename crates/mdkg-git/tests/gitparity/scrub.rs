//! Every parity test runs in a child of this test binary with a scrubbed
//! environment: `HOME` and `XDG_CONFIG_HOME` in the corpus, no system
//! config unless the variant names one, and no inherited `GIT_*` or `MDKG_*`
//! variable. The real user config is never read, by git or by mdkg-git,
//! and no environment variable is set in process (`unsafe_code` is
//! forbidden).
//!
//! The child marker is honoured only once the environment it arrives in
//! is exactly the scrubbed one ([`Home::current`]): an inherited marker in
//! an ordinary environment is refused before anything reads git config.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The variable that marks the child, holding the variant's name.
const CHILD: &str = "MDKG_GITPARITY_CHILD";
/// The line the child prints once the body has run, so a test filter that
/// matched nothing can't pass.
const RAN: &str = "MDKG-GITPARITY-RAN";
/// The ambient date of [`Home::Dated`].
pub const AMBIENT_DATE: &str = "@1600000000 +0000";
/// What the refusal of an unscrubbed child says.
const REFUSED: &str = "the environment isn't scrubbed";

/// Which config scopes hold the corpus's settings besides the repository's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Home {
    /// An identity in the global config, nothing else.
    Plain,
    /// `~/.gitconfig` also sets `core.logAllRefUpdates=always` and a
    /// `core.excludesFile`.
    Global,
    /// `$XDG_CONFIG_HOME/git/config` sets them instead.
    Xdg,
    /// The system config (`GIT_CONFIG_SYSTEM`) sets them instead.
    System,
    /// The command scope (`GIT_CONFIG_COUNT`) sets them instead.
    Command,
    /// Plain, with an ambient `GIT_AUTHOR_DATE` and `GIT_COMMITTER_DATE`
    /// (a date a write must not take where its doc says it doesn't).
    Dated,
}

impl Home {
    pub const ALL: [Home; 6] = [
        Home::Plain,
        Home::Global,
        Home::Xdg,
        Home::System,
        Home::Command,
        Home::Dated,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Home::Plain => "plain",
            Home::Global => "global",
            Home::Xdg => "xdg",
            Home::System => "system",
            Home::Command => "command",
            Home::Dated => "dated",
        }
    }

    fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.name() == name)
    }

    /// The variant this process runs as, in a scrubbed child; `None`
    /// outside one. A marker in an environment that isn't exactly its
    /// variant's scrubbed one panics, before any git config is read.
    pub fn current() -> Option<Self> {
        let name = std::env::var_os(CHILD)?;
        let Some(home) = name.to_str().and_then(Self::of) else {
            panic!("{CHILD}={name:?} names no variant: refused");
        };
        if let Err(why) = home.scrubbed() {
            panic!("{CHILD} is set but {REFUSED} ({why}): refused");
        }
        Some(home)
    }

    /// Whether this process's environment is exactly the one [`run`] sets
    /// for this variant.
    fn scrubbed(self) -> Result<(), String> {
        let want = self.env(&super::corpus::root());
        for (key, _) in std::env::vars_os() {
            let key = key.to_string_lossy().into_owned();
            let carried = matches!(key.as_str(), "PATH" | "TMPDIR" | "RUST_BACKTRACE" | CHILD);
            if !carried && !want.iter().any(|(k, _)| *k == key) {
                return Err(format!("{key} is set"));
            }
        }
        for (key, value) in &want {
            if std::env::var_os(key).as_deref() != Some(value.as_os_str()) {
                return Err(format!("{key} isn't {}", value.display()));
            }
        }
        Ok(())
    }

    /// The home folder of this variant, under the corpus root.
    pub fn dir(self, root: &Path) -> PathBuf {
        root.join(format!("home-{}", self.name()))
    }

    /// The config variables this variant's child holds.
    fn env(self, root: &Path) -> Vec<(&'static str, PathBuf)> {
        let dir = self.dir(root);
        let mut env = vec![
            ("TZ", "Etc/GMT+7".into()),
            ("HOME", dir.clone()),
            ("XDG_CONFIG_HOME", dir.join("xdg")),
            ("LC_ALL", PathBuf::from("C")),
        ];
        match self {
            Home::System => env.push(("GIT_CONFIG_SYSTEM", dir.join("system.gitconfig"))),
            _ => env.push(("GIT_CONFIG_NOSYSTEM", PathBuf::from("1"))),
        }
        if self == Home::Dated {
            env.extend([
                ("GIT_AUTHOR_DATE", PathBuf::from(AMBIENT_DATE)),
                ("GIT_COMMITTER_DATE", PathBuf::from(AMBIENT_DATE)),
            ]);
        }
        if self == Home::Command {
            env.extend([
                ("GIT_CONFIG_COUNT", PathBuf::from("2")),
                ("GIT_CONFIG_KEY_0", PathBuf::from("core.logAllRefUpdates")),
                ("GIT_CONFIG_VALUE_0", PathBuf::from("always")),
                ("GIT_CONFIG_KEY_1", PathBuf::from("core.excludesFile")),
                ("GIT_CONFIG_VALUE_1", dir.join("excludes")),
            ]);
        }
        env
    }
}

/// Runs `body` in a scrubbed child as `home`: `test` is this test's name,
/// as the harness filters it.
pub fn run(test: &str, home: Home, body: impl FnOnce()) {
    if let Some(running) = Home::current() {
        assert_eq!(running, home, "{test}: child started as another variant");
        body();
        println!("{RAN} {test}");
        return;
    }
    let root = super::corpus::root();
    std::fs::create_dir_all(home.dir(&root).join("xdg")).expect("the scrubbed home");
    let mut cmd = Command::new(std::env::current_exe().expect("this test binary"));
    cmd.args([
        &format!("gitparity::{test}"),
        "--exact",
        "--include-ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .env_clear()
    .env("PATH", std::env::var_os("PATH").unwrap_or_default())
    .env("TMPDIR", std::env::temp_dir())
    .env(CHILD, home.name());
    for (key, value) in home.env(&root) {
        cmd.env(key, value);
    }
    if let Some(v) = std::env::var_os("RUST_BACKTRACE") {
        cmd.env("RUST_BACKTRACE", v);
    }
    let out = cmd.output().expect("the scrubbed child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The known gaps, exclusions and the probe count, for the run's log.
    eprint!("{stderr}");
    assert!(
        out.status.success(),
        "{test} ({}) failed:\n{stdout}",
        home.name()
    );
    assert!(
        stdout.contains(&format!("{RAN} {test}")),
        "{test}: the child ran no test of that name:\n{stdout}"
    );
}

/// A marker inherited into an ordinary environment (here one whose `HOME`
/// holds a canary config) is refused before any test body runs, so no
/// probe reads that config: neither this test's child nor a parity test's.
pub fn inherited_marker_is_refused(test: &str) {
    if std::env::var_os(CHILD).is_some() {
        // Refuses (panics) here; reaching the line below is the failure.
        let _ = Home::current();
        println!("{RAN} {test}");
        return;
    }
    let canary = std::env::temp_dir().join(format!("mdkg-gitparity-canary-{}", std::process::id()));
    std::fs::create_dir_all(&canary).expect("a canary home");
    std::fs::write(
        canary.join(".gitconfig"),
        "[core]\n\tlogAllRefUpdates = always\n",
    )
    .expect("a canary config");
    for target in [test, "update_ref"] {
        let out = Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                &format!("gitparity::{target}"),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("HOME", &canary)
            .env(CHILD, "plain")
            .output()
            .expect("the child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "{target}: an inherited marker ran:\n{stdout}"
        );
        assert!(!stdout.contains(RAN), "{target}: the body ran:\n{stdout}");
        assert!(
            stderr.contains(REFUSED) || stdout.contains(REFUSED),
            "{target}: refused for another reason:\n{stdout}\n{stderr}"
        );
    }
    std::fs::remove_dir_all(&canary).ok();
}
