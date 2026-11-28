//! Materializes the recorded Git repositories in a scratch folder outside
//! the checkout. Probes only read the shared corpus. Each write takes a
//! private copy, including the main checkout of a linked worktree.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Bump when a builder changes, so no stale corpus is reused.
const VERSION: u32 = 3;

/// What a repository is, for the probes' fallback declarations.
#[derive(Debug, Clone, Copy, Default)]
pub struct Traits {
    pub sha256: bool,
    pub reftable: bool,
    pub bare: bool,
    /// git doesn't open it at all (a HEAD with invalid content).
    pub unopenable: bool,
}

#[derive(Debug, Clone, Copy)]
enum Layout {
    /// `<root>/<name>`, its `.git` inside.
    Normal,
    /// `<root>/<name>` is the git folder.
    Bare,
    /// `<root>/<name>` is a linked worktree of `<root>/<name>-main`.
    Linked,
}

struct Spec {
    name: &'static str,
    traits: Traits,
    layout: Layout,
}

/// One corpus repository.
#[derive(Debug, Clone)]
pub struct Repo {
    pub name: &'static str,
    pub traits: Traits,
    /// The worktree's top folder; `None` for a bare repository.
    pub top: Option<PathBuf>,
    pub git_dir: PathBuf,
    pub common: PathBuf,
}

impl Repo {
    /// The folder a worktree primitive is pointed at: the top, or a bare
    /// repository's git folder.
    pub fn dir(&self) -> &Path {
        self.top.as_deref().unwrap_or(&self.git_dir)
    }

    /// Whether both git and mdkg-git open it as a worktree: neither bare
    /// nor one git refuses. Every probe of one declares its path.
    pub fn ordinary(&self) -> bool {
        !self.traits.bare && !self.traits.unopenable
    }

    /// The object id length in hex digits.
    pub fn hex_len(&self) -> usize {
        if self.traits.sha256 { 64 } else { 40 }
    }

    /// A full object id no repository holds.
    pub fn missing_oid(&self) -> String {
        "1".repeat(self.hex_len())
    }

    /// A private copy of this repository, removed when dropped, for a
    /// probe that writes.
    pub fn copy(&self, tag: &str) -> Copied {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = &get().root;
        let dir =
            root.join("scratch")
                .join(format!("{}-{}-{tag}-{n}", std::process::id(), self.name));
        fs::create_dir_all(&dir).expect("a scratch folder");
        // A linked worktree comes with its main checkout, and the records
        // naming each other's folders are rewritten for the copy.
        let linked = self.top.is_some() && self.git_dir != self.common;
        let mut names = vec![self.name.to_owned()];
        if linked {
            names.push(format!("{}-main", self.name));
        }
        for name in &names {
            copy_tree(&root.join(name), &dir.join(name));
        }
        let rebase = |p: &Path| dir.join(p.strip_prefix(root).expect("inside the corpus"));
        let repo = Repo {
            name: self.name,
            traits: self.traits,
            top: self.top.as_deref().map(rebase),
            git_dir: rebase(&self.git_dir),
            common: rebase(&self.common),
        };
        if let (true, Some(top)) = (linked, &repo.top) {
            fs::write(
                top.join(".git"),
                format!("gitdir: {}\n", repo.git_dir.display()),
            )
            .expect("the worktree's link");
            fs::write(
                repo.git_dir.join("gitdir"),
                format!("{}\n", top.join(".git").display()),
            )
            .expect("the worktree's record");
        }
        Copied { dir, repo }
    }
}

/// A [`Repo::copy`].
pub struct Copied {
    pub dir: PathBuf,
    pub repo: Repo,
}

impl Drop for Copied {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).ok();
    }
}

/// The built corpus.
pub struct Corpus {
    pub root: PathBuf,
    pub repos: Vec<Repo>,
}

/// Where this binary's corpus lives (no build).
pub fn root() -> PathBuf {
    use std::hash::{Hash as _, Hasher as _};
    let exe = std::env::current_exe().expect("this test binary");
    let meta = fs::metadata(&exe).expect("this test binary's metadata");
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (VERSION, exe.as_os_str(), meta.len(), meta.modified().ok()).hash(&mut h);
    std::env::temp_dir().join(format!("mdkg-gitparity-{:016x}", h.finish()))
}

/// The corpus, built by the first test process of this binary.
pub fn get() -> &'static Corpus {
    static CORPUS: OnceLock<Corpus> = OnceLock::new();
    CORPUS.get_or_init(|| {
        assert!(
            super::scrub::Home::current().is_some(),
            "the corpus is built only in a scrubbed child"
        );
        let root = root();
        fs::create_dir_all(&root).expect("the corpus folder");
        let root = fs::canonicalize(&root).expect("the corpus folder");
        let lock = fs::File::create(root.join(".lock")).expect("the corpus lock");
        #[expect(
            clippy::disallowed_methods,
            reason = "serializes construction of the Git parity corpus"
        )]
        lock.lock().expect("the corpus lock");
        let ready = root.join("READY");
        if !ready.exists() {
            build_all(&root);
            fs::write(&ready, b"").expect("the corpus marker");
        }
        // Each use is stamped: a sweep removes only corpora unused for a day.
        fs::write(root.join("USED"), b"").expect("the corpus's use stamp");
        sweep_stale(&root);
        let repos = SPECS.iter().map(|spec| repo_at(&root, spec)).collect();
        Corpus { root, repos }
    })
}

fn repo_at(root: &Path, spec: &Spec) -> Repo {
    let at = root.join(spec.name);
    let (top, git_dir, common) = match spec.layout {
        Layout::Normal => (Some(at.clone()), at.join(".git"), at.join(".git")),
        Layout::Bare => (None, at.clone(), at),
        Layout::Linked => {
            let common = root.join(format!("{}-main", spec.name)).join(".git");
            (Some(at), common.join("worktrees").join(spec.name), common)
        }
    };
    Repo {
        name: spec.name,
        traits: spec.traits,
        top,
        git_dir,
        common,
    }
}

pub(super) fn build_all(root: &Path) {
    for entry in fs::read_dir(root).expect("the corpus folder").flatten() {
        if entry.file_name() != ".lock" {
            let p = entry.path();
            fs::remove_dir_all(&p).or_else(|_| fs::remove_file(&p)).ok();
        }
    }
    homes(root);
    let archive = include_bytes!("fixtures/repositories.tar.gz");
    tar::Archive::new(flate2::read::GzDecoder::new(&archive[..]))
        .unpack(root)
        .expect("the recorded repository corpus");
    // Git writes these links, local clone URLs and clone reflogs with
    // absolute paths. The archive holds a placeholder for the corpus root.
    let root_text = root.to_str().expect("UTF-8 corpus root");
    for rel in [
        "linked/.git",
        "linked-main/.git/worktrees/linked/gitdir",
        "bare/config",
        "shallow/.git/config",
        "shallow/.git/logs/HEAD",
        "shallow/.git/logs/refs/heads/main",
        "shallow/.git/logs/refs/remotes/origin/HEAD",
        "excludes-include/.git/extra.cfg",
    ] {
        let path = root.join(rel);
        let text = fs::read_to_string(&path).expect("a recorded path reference");
        assert!(
            text.contains("<corpus>"),
            "{rel}: missing corpus placeholder"
        );
        fs::write(path, text.replace("<corpus>", root_text)).expect("the relocated reference");
    }
    std::os::unix::fs::symlink(
        root.join("symlink-ancestor-outside"),
        root.join("symlink-ancestor/nested"),
    )
    .expect("the corpus's link to an outside directory");
    for spec in SPECS {
        assert!(
            repo_at(root, spec).common.is_dir(),
            "missing repository {}",
            spec.name
        );
    }
}

pub(super) fn recorded_repo(root: &Path, name: &str) -> Repo {
    let spec = SPECS
        .iter()
        .find(|spec| spec.name == name)
        .expect("recorded repository");
    repo_at(root, spec)
}

/// Removes other binaries' corpora no test used for a day, each under its
/// own lock (taken without waiting, so one in use is left alone).
fn sweep_stale(root: &Path) {
    let Some(parent) = root.parent() else { return };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let ours = entry
            .file_name()
            .to_string_lossy()
            .starts_with("mdkg-gitparity-");
        if !ours || p == root {
            continue;
        }
        let unused = fs::metadata(p.join("USED"))
            .or_else(|_| fs::metadata(p.join("READY")))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() > 24 * 3600);
        let Ok(lock) = fs::File::open(p.join(".lock")) else {
            continue;
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "evicts only unused Git parity corpora"
        )]
        if unused && lock.try_lock().is_ok() {
            fs::remove_dir_all(&p).ok();
        }
    }
}

/// Each [`super::scrub::Home`]'s config files.
fn homes(root: &Path) {
    use super::scrub::Home;
    let ident = "[user]\n\tname = Parity\n\temail = parity@example.invalid\n";
    for home in Home::ALL {
        let dir = home.dir(root);
        fs::create_dir_all(dir.join("xdg")).expect("a home");
        let excludes = dir.join("excludes");
        fs::write(&excludes, "*.gex\n").expect("the excludes file");
        let scoped = format!(
            "[core]\n\tlogAllRefUpdates = always\n\texcludesFile = {}\n",
            excludes.display()
        );
        // The command variant's settings are in its environment.
        let (global, xdg, system) = match home {
            Home::Plain | Home::Command | Home::Dated => (ident.to_owned(), None, None),
            Home::Global => (format!("{ident}{scoped}"), None, None),
            Home::Xdg => (ident.to_owned(), Some(scoped), None),
            Home::System => (ident.to_owned(), None, Some(scoped)),
        };
        fs::write(dir.join(".gitconfig"), global).expect("the global config");
        if let Some(xdg) = xdg {
            fs::create_dir_all(dir.join("xdg/git")).expect("an XDG config folder");
            fs::write(dir.join("xdg/git/config"), xdg).expect("the XDG config");
        }
        if let Some(system) = system {
            fs::write(dir.join("system.gitconfig"), system).expect("the system config");
        }
    }
}

/// Every recorded repository's name.
pub fn spec_names() -> Vec<&'static str> {
    SPECS.iter().map(|s| s.name).collect()
}

const SPECS: &[Spec] = &[
    Spec {
        name: "plain",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "sha256",
        traits: Traits {
            sha256: true,
            ..Traits::NONE
        },
        layout: Layout::Normal,
    },
    Spec {
        name: "reftable",
        traits: Traits {
            reftable: true,
            ..Traits::NONE
        },
        layout: Layout::Normal,
    },
    Spec {
        name: "chained-head",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "unborn",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "nonutf8-head",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "invalid-head",
        traits: Traits {
            unopenable: true,
            ..Traits::NONE
        },
        layout: Layout::Normal,
    },
    Spec {
        name: "packed-df",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "torn-ref",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "bare",
        traits: Traits {
            bare: true,
            ..Traits::NONE
        },
        layout: Layout::Bare,
    },
    Spec {
        name: "reflog-always",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "reflog-off",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "reflog-worktree",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "big-config",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "nonutf8-config",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "gitlink",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "odd-paths",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "shallow",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "grafts",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "missing-object",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "linked",
        traits: Traits::NONE,
        layout: Layout::Linked,
    },
    Spec {
        name: "excludes-include",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "scoped-excludes",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "merges",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
    Spec {
        name: "symlink-ancestor",
        traits: Traits::NONE,
        layout: Layout::Normal,
    },
];

impl Traits {
    const NONE: Traits = Traits {
        sha256: false,
        reftable: false,
        bare: false,
        unopenable: false,
    };
}

/// Copies a folder tree, links as links.
pub(super) fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("a folder");
    for entry in fs::read_dir(src).expect("a folder").flatten() {
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        let kind = entry.file_type().expect("a file type");
        if kind.is_symlink() {
            let target = fs::read_link(&from).expect("a link");
            std::os::unix::fs::symlink(target, &to).expect("a link");
        } else if kind.is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to).expect("a file");
        }
    }
}
