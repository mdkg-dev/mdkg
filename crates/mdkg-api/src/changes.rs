//! `graph.changed_paths`: the paths a commit range changes, read
//! in-process through [`mdkg_git::history::read`], with no git process.
//!
//! - `base` and `head` are each a full object id or a full ref name
//!   (`refs/...`), as the history reads take them; anything else (an
//!   abbreviation, `HEAD`, a short branch name, a revision expression) is
//!   a usage error, never resolved some other way. Each must name a
//!   commit, or a tag that peels to one (`history.unknown_commit`).
//! - The paths are `git diff --name-only --no-renames
//!   --ignore-submodules=none <base> <head>`'s: every path whose entry
//!   differs between the two trees, submodule changes included, sorted
//!   and each once. With `three_dot`, the diff starts from the merge base
//!   of the two (`git diff <base>...<head>`); none, or more than one,
//!   refuses (`history.no_merge_base`).
//! - The repository is the graph's, found in-process from the call's top
//!   folder as the kernel found it when it opened the graph
//!   ([`mdkg_format::settings::git::discover`]): a `core.worktree` setting
//!   or any other layout starts no git to locate it.
//! - A repository whose history git reads differently from the in-process
//!   reads (grafts, a shallow clone, replace refs, a reftable), or a
//!   changed path that isn't UTF-8, refuses (`history.unreadable`). No git
//!   is started to answer instead.

use std::collections::BTreeSet;
use std::path::Path;

use mdkg_format::Code;
use mdkg_git::history::{self, Output};
use mdkg_graph::GraphError;
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Call;
use crate::store::git_error;

/// `graph changed-paths`' request: the CLI's arguments, by their long
/// names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangedPathsRequest {
    /// The range's start: a full commit id or a full ref name.
    pub base: String,
    /// The range's end: a full commit id or a full ref name.
    pub head: String,
    /// Compare `head` with the merge base of the two, not with `base`.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub three_dot: bool,
}

/// `graph changed-paths`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangedPathsData {
    /// The commit `base` names, as a full id.
    pub base: String,
    /// The commit `head` names, as a full id.
    pub head: String,
    /// With `three_dot`, the merge base the diff starts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    /// The changed paths, sorted, each once.
    pub paths: Vec<String>,
}

/// `graph.changed_paths`: the paths changed from `base` (or, with
/// `three_dot`, from its merge base with `head`) to `head`.
pub(crate) fn changed_paths(call: &Call, req: &ChangedPathsRequest) -> Report<ChangedPathsData> {
    let ran = (|| {
        let base = full_name("base", &req.base)?;
        let head = full_name("head", &req.head)?;
        let common = common_of(call.top())?;
        range(&common, &base, &head, req.three_dot)
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// The git common folder of the repository holding `top`, found with no
/// git process, as the kernel finds the graph's store; refused when no
/// repository holds it or its `.git` can't be read.
fn common_of(top: &Path) -> Result<std::path::PathBuf, GraphError> {
    match mdkg_format::settings::git::discover(top) {
        Ok(Some(repo)) => Ok(repo.common),
        Ok(None) => Err(unreadable("no git repository holds the graph")),
        Err(why) => Err(unreadable(&format!(
            "the graph's repository can't be found ({why})"
        ))),
    }
}

/// The paths changed in the range, read from the repository whose common
/// folder is `common`.
fn range(
    common: &Path,
    base: &str,
    head: &str,
    three_dot: bool,
) -> Result<ChangedPathsData, GraphError> {
    // Replacement objects change what git reads; the in-process reads
    // never follow them. Listing them also refuses grafts, a shallow
    // clone and a reftable, which `history::read` answers for no command.
    let replaced = read(
        common,
        &["for-each-ref", "--format=%(refname)", "refs/replace/"],
    )?;
    if !replaced.stdout.is_empty() {
        return Err(unreadable("the repository has replace refs"));
    }
    let base_id = commit(common, base)?;
    let head_id = commit(common, head)?;
    let merge_base = if three_dot {
        Some(merge_base(common, &base_id, &head_id)?)
    } else {
        None
    };
    let from = merge_base.as_deref().unwrap_or(&base_id);
    let diff = read(
        common,
        &[
            "diff",
            "--ignore-submodules=none",
            "--name-only",
            "--no-renames",
            "-z",
            from,
            &head_id,
        ],
    )?;
    if !diff.success() {
        return Err(unreadable("the two commits' trees can't be compared"));
    }
    let paths = diff
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| {
            String::from_utf8(p.to_vec()).map_err(|_| unreadable("a changed path isn't UTF-8"))
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(ChangedPathsData {
        base: base_id,
        head: head_id,
        merge_base,
        paths: paths.into_iter().collect(),
    })
}

/// `name` when it's a full object id (40 or 64 hex digits, as lowercase)
/// or a full ref name; a usage error naming `arg` otherwise. The value
/// isn't quoted: a caller may have typed anything.
fn full_name<'a>(arg: &str, name: &'a str) -> Result<std::borrow::Cow<'a, str>, GraphError> {
    let hex = matches!(name.len(), 40 | 64) && name.bytes().all(|b| b.is_ascii_hexdigit());
    if hex {
        return Ok(std::borrow::Cow::Owned(name.to_ascii_lowercase()));
    }
    if is_full_ref(name) {
        return Ok(std::borrow::Cow::Borrowed(name));
    }
    Err(GraphError::usage(
        Code::UsageInvalidArguments,
        format!("{arg} takes a full commit id (40 or 64 hex digits) or a full ref name (refs/...)"),
    ))
}

/// A full ref name git would take as one: under `refs/`, and one `git
/// check-ref-format` accepts ([`mdkg_git::check_ref_format`]), so it
/// holds no revision syntax.
fn is_full_ref(name: &str) -> bool {
    name.starts_with("refs/") && mdkg_git::check_ref_format(name)
}

/// The commit `name` (already a full id or full ref) names, as a full id,
/// the ref taken literally whatever characters git's rules let it hold.
fn commit(common: &Path, name: &str) -> Result<String, GraphError> {
    match history::commit_of_full(common, name).map_err(git_error)? {
        Some(Some(id)) => Ok(id),
        Some(None) => Err(unknown(name)),
        // A hex name of the other hash's length: not an id here.
        None if name.bytes().all(|b| b.is_ascii_hexdigit()) => Err(unknown(name)),
        None => Err(unreadable("the repository keeps its refs in a reftable")),
    }
}

/// The one merge base of `a` and `b`.
fn merge_base(common: &Path, a: &str, b: &str) -> Result<String, GraphError> {
    let out =
        history::read(common, &["merge-base", "--end-of-options", a, b]).map_err(git_error)?;
    match out {
        Some(out) if out.success() => {
            let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if id.is_empty() {
                return Err(no_merge_base("none"));
            }
            Ok(id)
        }
        Some(_) => Err(no_merge_base("none")),
        // `history::read` leaves several bases to git, which picks one.
        None => Err(no_merge_base("more than one")),
    }
}

/// `args` answered in-process, or the refusal that it can't be.
fn read(common: &Path, args: &[&str]) -> Result<Output, GraphError> {
    history::read(common, args)
        .map_err(git_error)?
        .ok_or_else(|| {
            unreadable(
                "git reads this repository's history differently (grafts, a shallow clone or a reftable)",
            )
        })
}

fn unknown(name: &str) -> GraphError {
    let what = if name.starts_with("refs/") {
        "the ref"
    } else {
        "the id"
    };
    GraphError::not_found(
        Code::HistoryUnknownCommit,
        format!("{what} names no commit in this repository"),
    )
}

fn no_merge_base(how_many: &str) -> GraphError {
    GraphError::not_found(
        Code::HistoryNoMergeBase,
        format!("the two commits have {how_many} merge base, so a three-dot range has no start"),
    )
}

fn unreadable(why: &str) -> GraphError {
    GraphError::failure(
        Code::HistoryUnreadable,
        format!("{why}: the changed paths aren't read in-process, and no git is started"),
    )
    .with_hint("read the range with git itself")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo(std::path::PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Repo {
        fn new(format: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-changed-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(&dir).expect("dir");
            let repo = Repo(std::fs::canonicalize(dir).expect("canonical"));
            repo.git(&[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        fn commit(&self, files: &[(&str, &str)], message: &str) -> String {
            for (path, text) in files {
                let path = self.0.join(path);
                std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
                std::fs::write(path, text).expect("file");
            }
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", message]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn common(&self) -> std::path::PathBuf {
            self.0.join(".git")
        }

        /// The range read in-process, and how many git processes it
        /// started.
        fn changed(
            &self,
            base: &str,
            head: &str,
            three_dot: bool,
        ) -> (Result<ChangedPathsData, GraphError>, u64) {
            let before = mdkg_git::git_runs();
            let got = (|| {
                let base = full_name("base", base)?;
                let head = full_name("head", head)?;
                range(&self.common(), &base, &head, three_dot)
            })();
            (got, mdkg_git::git_runs() - before)
        }

        /// What git itself lists for the same range, sorted.
        fn git_lists(&self, range: &str) -> Vec<String> {
            let mut paths: Vec<String> = self
                .git(&["diff", "--name-only", "--no-renames", range])
                .lines()
                .map(str::to_owned)
                .collect();
            paths.sort();
            paths
        }
    }

    fn code(r: Result<ChangedPathsData, GraphError>) -> Code {
        r.expect_err("refused").code()
    }

    /// Two commits on main, a side branch from the first with its own
    /// commits, and main moved on: the two-dot and three-dot ranges list
    /// what git lists, by full id and by full ref, with no git process.
    #[test]
    fn a_range_lists_what_git_lists_with_no_git_process() {
        for format in ["sha1", "sha256"] {
            let r = Repo::new(format);
            let one = r.commit(&[("a.txt", "a\n"), ("d/b.txt", "b\n")], "one");
            r.git(&["switch", "-q", "-c", "side"]);
            let side = r.commit(&[("d/c.txt", "c\n"), ("z.txt", "z\n")], "side");
            r.git(&["switch", "-q", "main"]);
            let main = r.commit(&[("a.txt", "a2\n"), ("m.txt", "m\n")], "main");

            let (two, spawned) = r.changed(&main, &side, false);
            let two = two.expect("two-dot");
            assert_eq!(spawned, 0, "{format}");
            assert_eq!(two.base, main);
            assert_eq!(two.head, side);
            assert_eq!(two.merge_base, None);
            assert_eq!(two.paths, r.git_lists(&format!("{main}..{side}")));
            assert_eq!(two.paths, ["a.txt", "d/c.txt", "m.txt", "z.txt"]);

            let (three, spawned) = r.changed("refs/heads/main", "refs/heads/side", true);
            let three = three.expect("three-dot");
            assert_eq!(spawned, 0, "{format}");
            assert_eq!(three.base, main);
            assert_eq!(three.head, side);
            assert_eq!(three.merge_base.as_deref(), Some(one.as_str()));
            assert_eq!(three.paths, r.git_lists(&format!("{main}...{side}")));
            assert_eq!(three.paths, ["d/c.txt", "z.txt"]);

            // An id in capitals is the same id; a range with no change
            // lists nothing.
            let (same, _) = r.changed(&main.to_ascii_uppercase(), &main, false);
            assert_eq!(same.expect("same").paths, Vec::<String>::new());
        }
    }

    /// Full refs git's ref-name rules allow are read literally, `@` and
    /// braces included, in-process: the range lists what git lists.
    #[test]
    fn refs_with_at_signs_and_braces_are_read() {
        let r = Repo::new("sha1");
        let one = r.commit(&[("a.txt", "a\n")], "one");
        r.git(&["switch", "-q", "-c", "feature@name"]);
        let at = r.commit(&[("b.txt", "b\n")], "at");
        r.git(&["switch", "-q", "-c", "feature{one}"]);
        let brace = r.commit(&[("c.txt", "c\n")], "brace");
        for (name, id, paths) in [
            ("refs/heads/feature@name", &at, vec!["b.txt"]),
            ("refs/heads/feature{one}", &brace, vec!["b.txt", "c.txt"]),
        ] {
            let (got, spawned) = r.changed("refs/heads/main", name, true);
            let got = got.unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(spawned, 0, "{name}");
            assert_eq!(&got.head, id, "{name}");
            assert_eq!(got.merge_base.as_deref(), Some(one.as_str()), "{name}");
            assert_eq!(got.paths, paths, "{name}");
            assert_eq!(got.paths, r.git_lists(&format!("{one}...{id}")), "{name}");
            let (back, _) = r.changed(name, "refs/heads/main", false);
            assert_eq!(back.expect("reversed").base, *id, "{name}");
        }
        // `@{` is revision syntax, never a ref name.
        let (got, _) = r.changed("refs/heads/feature@{1}", &one, false);
        assert_eq!(code(got), Code::UsageInvalidArguments);
    }

    /// The repository is found with no git process, a `core.worktree`
    /// setting (which sends the worktree check to git) included, and from
    /// a linked worktree, whose common folder is the main one's.
    #[test]
    fn the_repository_is_found_with_no_git_process() {
        let r = Repo::new("sha1");
        let one = r.commit(&[("a.txt", "a\n")], "one");
        let two = r.commit(&[("b.txt", "b\n")], "two");
        let top = r.0.to_string_lossy().into_owned();
        r.git(&["config", "core.worktree", &top]);
        let linked = r.0.join("linked");
        r.git(&[
            "worktree",
            "add",
            "-q",
            "--detach",
            &linked.to_string_lossy(),
            &one,
        ]);
        let common = std::fs::canonicalize(r.common()).expect("common");
        for dir in [r.0.clone(), linked] {
            let before = mdkg_git::git_runs();
            let found = common_of(&dir).expect("found");
            assert_eq!(found, common, "{}", dir.display());
            let got = range(&found, &one, &two, false).expect("range");
            assert_eq!(got.paths, ["b.txt"]);
            assert_eq!(mdkg_git::git_runs() - before, 0, "{}", dir.display());
        }
        let outside = std::env::temp_dir();
        assert_eq!(
            common_of(&outside).err().map(|e| e.code()),
            Some(Code::HistoryUnreadable)
        );
    }

    /// Anything but a full id or a full ref is a usage error, never
    /// resolved: an abbreviation, HEAD, a short name, revision syntax.
    #[test]
    fn only_full_ids_and_full_refs_are_taken() {
        let r = Repo::new("sha1");
        let one = r.commit(&[("a.txt", "a\n")], "one");
        for bad in [
            &one[..12],
            "HEAD",
            "main",
            "heads/main",
            "refs/",
            "refs/heads/main~1",
            "refs/heads/main^",
            "refs/heads/main@{1}",
            "refs/heads/../main",
            "refs/heads/main.lock",
            "refs/heads/ma in",
            "",
            "-x",
            &format!("{one}..{one}"),
        ] {
            let (got, spawned) = r.changed(bad, &one, false);
            assert_eq!(code(got), Code::UsageInvalidArguments, "{bad}");
            assert_eq!(spawned, 0);
            let (got, _) = r.changed(&one, bad, true);
            assert_eq!(code(got), Code::UsageInvalidArguments, "{bad}");
        }
    }

    /// A full name that names no commit is not found: a missing id, an id
    /// of the other hash's length, a missing ref, a ref to a tree.
    #[test]
    fn a_full_name_naming_no_commit_is_not_found() {
        let r = Repo::new("sha1");
        let one = r.commit(&[("a.txt", "a\n")], "one");
        let tree = r.git(&["rev-parse", "HEAD^{tree}"]);
        r.git(&["update-ref", "refs/trees/t", &tree]);
        r.git(&["tag", "-a", "-m", "v1", "v1"]);
        for missing in [
            "0".repeat(40),
            "a".repeat(64),
            "refs/heads/nothing".to_string(),
            "refs/trees/t".to_string(),
            tree.clone(),
        ] {
            let (got, spawned) = r.changed(&missing, &one, false);
            assert_eq!(code(got), Code::HistoryUnknownCommit, "{missing}");
            assert_eq!(spawned, 0);
        }
        // An annotated tag peels to its commit.
        let (tag, _) = r.changed("refs/tags/v1", &one, false);
        assert_eq!(tag.expect("tag").base, one);
    }

    /// Unrelated histories have no merge base: a three-dot range refuses,
    /// a two-dot one answers.
    #[test]
    fn a_three_dot_range_needs_one_merge_base() {
        let r = Repo::new("sha1");
        let one = r.commit(&[("a.txt", "a\n")], "one");
        r.git(&["switch", "-q", "--orphan", "other"]);
        let other = r.commit(&[("b.txt", "b\n")], "other");
        let (got, spawned) = r.changed(&one, &other, true);
        assert_eq!(code(got), Code::HistoryNoMergeBase);
        assert_eq!(spawned, 0);
        let (two, _) = r.changed(&one, &other, false);
        assert_eq!(two.expect("two-dot").paths, ["a.txt", "b.txt"]);

        // A criss-cross merge leaves two merge bases: refused, never one
        // picked.
        r.git(&["switch", "-q", "main"]);
        r.git(&["switch", "-q", "-c", "x"]);
        let x1 = r.commit(&[("x.txt", "x\n")], "x1");
        r.git(&["switch", "-q", "main"]);
        let m1 = r.commit(&[("m.txt", "m\n")], "m1");
        r.git(&["merge", "-q", "--no-edit", &x1]);
        let m2 = r.git(&["rev-parse", "HEAD"]);
        r.git(&["switch", "-q", "x"]);
        r.git(&["merge", "-q", "--no-edit", &m1]);
        let x2 = r.commit(&[("y.txt", "y\n")], "x2");
        let bases = r.git(&["merge-base", "--all", &m2, &x2]);
        assert_eq!(bases.lines().count(), 2, "{bases}");
        let (got, spawned) = r.changed(&m2, &x2, true);
        assert_eq!(code(got), Code::HistoryNoMergeBase);
        assert_eq!(spawned, 0);
    }

    /// Replace refs, grafts and a shallow clone change what git reads:
    /// the range refuses, and starts no git to answer instead.
    #[test]
    fn replace_refs_grafts_and_shallow_clones_refuse() {
        let r = Repo::new("sha1");
        let one = r.commit(&[("a.txt", "a\n")], "one");
        let two = r.commit(&[("b.txt", "b\n")], "two");
        assert!(r.changed(&one, &two, false).0.is_ok());

        r.git(&["update-ref", "refs/replace/x", &two]);
        let (got, spawned) = r.changed(&one, &two, false);
        assert_eq!(code(got), Code::HistoryUnreadable);
        assert_eq!(spawned, 0);
        r.git(&["update-ref", "-d", "refs/replace/x"]);

        for file in ["info/grafts", "shallow"] {
            let path = r.common().join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("info");
            std::fs::write(&path, format!("{two}\n")).expect("file");
            let (got, spawned) = r.changed(&one, &two, true);
            assert_eq!(code(got), Code::HistoryUnreadable, "{file}");
            assert_eq!(spawned, 0, "{file}");
            std::fs::remove_file(path).expect("removed");
        }
        assert!(r.changed(&one, &two, false).0.is_ok());
    }
}
