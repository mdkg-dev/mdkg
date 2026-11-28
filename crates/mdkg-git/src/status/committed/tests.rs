//! The strict verification's cases, on fixture repositories made with
//! git. The fixture's git gets no inherited environment but PATH: a
//! check's GIT_DIR, GIT_WORK_TREE or GIT_INDEX_FILE would otherwise point
//! its writes (a `reset --hard`) at another repository.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::verify;

/// The fixture git's environment, from the inherited one: PATH only.
fn fixture_env(inherited: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    inherited.filter(|(name, _)| name == "PATH").collect()
}

struct Repo {
    root: PathBuf,
    outside: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Repo {
        let base =
            std::env::temp_dir().join(format!("git-committed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("repo")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        let base = base.canonicalize().unwrap();
        let repo = Repo {
            root: base.join("repo"),
            outside: base.join("outside"),
        };
        repo.git(&[
            "-c",
            "init.templateDir=",
            "-c",
            "init.defaultBranch=main",
            "init",
            "--quiet",
        ]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let home = self.root.parent().unwrap();
        let out = Command::new("git")
            .env_clear()
            .envs(fixture_env(std::env::vars_os()))
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgSign=false",
            ])
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .current_dir(&self.root)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn mode(&self, name: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(self.root.join(name), std::fs::Permissions::from_mode(mode))
            .unwrap();
    }

    fn commit(&self) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", "fixture"]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// The verification, which must start no git.
    fn verify(&self, expected: Option<&str>) -> Result<String, String> {
        let runs = crate::git_runs();
        let result = verify(&self.root, expected).map_err(|e| e.to_string());
        assert_eq!(crate::git_runs(), runs, "the strict read started git");
        result
    }

    fn refused(&self, why: &str) {
        let err = self.verify(None).expect_err(why);
        assert!(err.contains(why), "{err} (want {why})");
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
    }
}

fn base_repo(name: &str) -> (Repo, String) {
    let repo = Repo::new(name);
    repo.write(".gitignore", b"/target/\nnested\n");
    repo.write("src/lib.rs", b"pub fn f() {}\n");
    // Inert bytes with the executable bit: the mode is what is checked.
    repo.write("tool.bin", b"inert data\n");
    repo.mode("tool.bin", 0o755);
    std::os::unix::fs::symlink("src/lib.rs", repo.root.join("link")).unwrap();
    let head = repo.commit();
    (repo, head)
}

#[test]
fn the_fixture_git_inherits_no_repository_selection() {
    let inherited = [
        ("GIT_DIR", "/elsewhere/.git"),
        ("GIT_WORK_TREE", "/elsewhere"),
        ("GIT_INDEX_FILE", "/elsewhere/.git/index"),
        ("GIT_CONFIG_PARAMETERS", "'core.hooksPath'='x'"),
        ("HOME", "/home/me"),
        ("PATH", "/usr/bin:/bin"),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    let kept = fixture_env(inherited.into_iter());
    assert_eq!(
        kept,
        [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))]
    );
}

#[test]
fn a_clean_checkout_passes_and_names_its_head() {
    let (repo, head) = base_repo("pass");
    // Ignored files and folders don't count.
    repo.write("target/debug/x", b"built");
    repo.write("nested/scratch", b"ignored");
    assert_eq!(repo.verify(None), Ok(head.clone()));
    assert_eq!(repo.verify(Some(&head)), Ok(head.clone()));
    let err = repo.verify(Some(&"0".repeat(40))).unwrap_err();
    assert!(err.contains("HEAD changed"), "{err}");
    // Another folder than the worktree's top is refused.
    let err = verify(&repo.root.join("src"), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("identity differs"), "{err}");
}

#[test]
fn untracked_staged_and_changed_files_are_refused() {
    let (repo, _) = base_repo("dirty");
    repo.write("new.rs", b"x");
    repo.refused("untracked files");
    std::fs::remove_file(repo.root.join("new.rs")).unwrap();

    repo.write("src/lib.rs", b"pub fn g() {}\n");
    repo.refused("tracked bytes to match HEAD");
    repo.git(&["add", "src/lib.rs"]);
    repo.refused("clean committed index");
    repo.git(&["reset", "--quiet", "--hard"]);
    repo.verify(None).unwrap();

    repo.mode("tool.bin", 0o644);
    repo.refused("type/mode");
    repo.git(&["reset", "--quiet", "--hard"]);

    std::fs::remove_file(repo.root.join("link")).unwrap();
    std::os::unix::fs::symlink("tool.bin", repo.root.join("link")).unwrap();
    repo.refused("tracked bytes to match HEAD");
    repo.git(&["reset", "--quiet", "--hard"]);
    repo.verify(None).unwrap();

    // A `.git` that isn't a repository's leaves its folder an ordinary
    // one, as git reads it: nothing in it, nothing untracked.
    std::fs::create_dir_all(repo.root.join("vendor/inner/.git")).unwrap();
    repo.verify(None).unwrap();
    // A nested repository in a folder git doesn't ignore is open work.
    std::fs::remove_dir_all(repo.root.join("vendor")).unwrap();
    repo.git(&["-c", "init.templateDir=", "init", "--quiet", "vendor/inner"]);
    repo.refused("nested repository");
}

#[test]
fn index_flags_are_refused() {
    let (repo, _) = base_repo("flags");
    repo.git(&["update-index", "--assume-unchanged", "src/lib.rs"]);
    repo.refused("assume-unchanged/skip-worktree");
    repo.git(&["update-index", "--no-assume-unchanged", "src/lib.rs"]);
    repo.git(&["update-index", "--skip-worktree", "src/lib.rs"]);
    repo.refused("assume-unchanged/skip-worktree");
    repo.git(&["update-index", "--no-skip-worktree", "src/lib.rs"]);
    repo.verify(None).unwrap();
}

/// `eol=crlf` must not normalize away changed working bytes, and a tracked
/// file under a folder swapped for a link to an identical copy is refused,
/// not followed.
#[test]
fn attributes_and_linked_parents_hide_nothing() {
    let repo = Repo::new("eol");
    repo.write(".gitattributes", b"* text eol=crlf\n");
    repo.write("sample.txt", b"one\ntwo\n");
    repo.write(".gitignore", b"nested\n");
    repo.write("nested/sample.txt", b"nested\n");
    repo.git(&["add", ".gitattributes", ".gitignore", "sample.txt"]);
    repo.git(&["add", "-f", "nested/sample.txt"]);
    repo.git(&["commit", "--quiet", "-m", "LF fixture"]);
    assert_eq!(
        repo.git(&["cat-file", "blob", "HEAD:sample.txt"]),
        "one\ntwo"
    );
    repo.verify(None).unwrap();

    repo.write("sample.txt", b"one\r\ntwo\r\n");
    repo.refused("tracked bytes to match HEAD");
    repo.write("sample.txt", b"one\ntwo\n");

    let target: &Path = &repo.outside;
    std::fs::write(target.join("sample.txt"), b"nested\n").unwrap();
    std::fs::remove_dir_all(repo.root.join("nested")).unwrap();
    std::os::unix::fs::symlink(target, repo.root.join("nested")).unwrap();
    repo.refused("cannot read a tracked input");
}

/// A layout only git reads is refused, never handed to git.
#[test]
fn a_layout_only_git_reads_is_refused() {
    let (repo, _) = base_repo("reftable");
    std::fs::create_dir(repo.root.join(".git/reftable")).unwrap();
    repo.refused("needs git");
}

/// HEAD's tree comes from STRICTGITREAD's reader, which refuses a shallow
/// repository rather than listing a tree it can't vouch for.
#[test]
fn a_shallow_repository_is_refused() {
    let (repo, head) = base_repo("shallow");
    std::fs::write(repo.root.join(".git/shallow"), format!("{head}\n")).unwrap();
    let err = repo.verify(None).unwrap_err();
    assert!(err.contains("shallow"), "{err}");
}
