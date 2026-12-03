//! [`files`] on fixture repositories made with git (no inherited
//! environment but PATH, as the strict verification's fixtures), against
//! the list `git ls-files --cached --others --exclude-standard` gave once.

use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::process::Command;

use super::files;

struct Repo(PathBuf);

impl Repo {
    fn new(name: &str) -> Repo {
        let base = std::env::temp_dir().join(format!("git-working-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("repo")).unwrap();
        let repo = Repo(base.canonicalize().unwrap().join("repo"));
        crate::test_git::init_with(&repo.0, "main", &["--template="]);
        repo
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| name == "PATH"))
            .env("HOME", self.0.parent().unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .current_dir(&self.0)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}");
        out.stdout
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The strict read, which must start no git, as sorted bytes.
    fn files(&self) -> Result<Vec<Vec<u8>>, String> {
        let runs = crate::git_runs();
        let found = files(&self.0).map_err(|e| e.to_string());
        assert_eq!(crate::git_runs(), runs, "the strict read started git");
        found.map(|v| {
            v.iter()
                .map(|p| p.as_os_str().as_bytes().to_vec())
                .collect()
        })
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

/// Tracked, staged-then-deleted, untracked (in new folders too, odd
/// names included) and link paths are listed as git lists them; ignored
/// files and folders aren't.
#[test]
fn files_are_listed_as_ls_files_lists_them() {
    let repo = Repo::new("list");
    repo.write(".gitignore", "ignored.txt\n/skip/\n*.log\n");
    repo.write("tracked.txt", "x");
    repo.write("gone.txt", "x");
    repo.write("sub/.gitignore", "local-only\n");
    repo.git(&[
        "add",
        ".gitignore",
        "tracked.txt",
        "gone.txt",
        "sub/.gitignore",
    ]);
    std::fs::remove_file(repo.0.join("gone.txt")).unwrap();
    repo.write("ignored.txt", "x");
    repo.write("skip/inside.txt", "x");
    repo.write("deep/er/new.txt", "x");
    repo.write("deep/trace.log", "x");
    repo.write("sub/local-only", "x");
    repo.write("sub/kept", "x");
    repo.write("new file\n.txt", "x");
    repo.write(".git/info/exclude", "excluded-here\n");
    repo.write("excluded-here", "x");
    std::os::unix::fs::symlink("missing-target", repo.0.join("dangling")).unwrap();
    std::os::unix::fs::symlink("deep", repo.0.join("folder-link")).unwrap();
    let ours = repo.files().expect("a plain layout");
    // The list `git ls-files --cached --others --exclude-standard` gave
    // for this layout, captured once (git 2.50.1).
    let want: [&[u8]; 9] = [
        b".gitignore",
        b"dangling",
        b"deep/er/new.txt",
        b"folder-link",
        b"gone.txt",
        b"new file\n.txt",
        b"sub/.gitignore",
        b"sub/kept",
        b"tracked.txt",
    ];
    assert_eq!(ours, want.map(<[u8]>::to_vec));
}

/// What could hide a file, or that git lists as one entry, is refused by
/// name: a nested repository, a configured excludes file, a root that
/// isn't the top.
#[test]
fn what_only_git_could_answer_is_refused() {
    let repo = Repo::new("refused");
    repo.write("a.txt", "x");
    // An empty `.git` folder isn't a repository's: its folder is ordinary.
    std::fs::create_dir_all(repo.0.join("nested/.git")).unwrap();
    assert_eq!(repo.files().unwrap(), [b"a.txt".to_vec()]);
    std::fs::remove_dir_all(repo.0.join("nested")).unwrap();
    crate::test_git::init_with(&repo.0.join("nested"), "main", &["--template="]);
    let err = repo.files().expect_err("a nested repository");
    assert!(err.contains("nested repository"), "{err}");
    std::fs::remove_dir_all(repo.0.join("nested")).unwrap();
    repo.write("sub/b.txt", "x");
    let err = files(&repo.0.join("sub"))
        .expect_err("not the top")
        .to_string();
    assert!(err.contains("not a worktree's top"), "{err}");
    repo.git(&["config", "core.excludesFile", "/dev/null"]);
    // The thread keeps the repository it opened: read the config again.
    crate::fresh_reads();
    let err = repo.files().expect_err("an excludes file");
    assert!(err.contains("core.excludesFile"), "{err}");
}
