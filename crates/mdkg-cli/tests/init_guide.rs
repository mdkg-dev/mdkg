//! Execute the published setup recipe, not a second copy of its commands.

#[path = "common/temp.rs"]
mod temp;

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one test's scripts may run, all together, before the test calls
/// the running one hung and kills its group. A hang guard, not a speed check:
/// the agent setup test's two recipes take 25-35 s together in a full check,
/// but under a heavier load one recipe ran past the old 60 s per-script limit
/// and failed the check. The budget is the whole test's, not each script's,
/// so it ends under nextest's 6-minute kill for this binary
/// (.config/nextest.toml): a real hang ends here, where the script's group
/// is killed, rather than in nextest's kill, which can't reach that group.
const HANG_LIMIT: Duration = Duration::from_secs(300);

thread_local! {
    /// The test's [`HANG_LIMIT`] deadline, set by its first script. Each
    /// test runs on a thread of its own (in a process of its own under
    /// nextest), so its scripts share one budget.
    static DEADLINE: Instant = Instant::now() + HANG_LIMIT;
}

fn deadline() -> Instant {
    DEADLINE.with(|deadline| *deadline)
}

struct Scratch(temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(pid) = rustix::process::Pid::from_raw(self.0.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.0.wait();
    }
}

/// A scratch folder with `repo`, `home` and a `bin` holding the candidate
/// CLI as `mdkg`, and the fixture PATH that puts it first.
fn fixture(name: &str) -> (Scratch, std::ffi::OsString) {
    let dir = temp::dir(&format!("mdkg-{name}"));
    let scratch = Scratch(dir.canonical());
    let bin = scratch.0.join("bin");
    for path in [&scratch.0.join("repo"), &scratch.0.join("home"), &bin] {
        fs::create_dir(path).expect("fixture directory");
    }
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_mdkg"), bin.join("mdkg"))
        .expect("candidate CLI on fixture PATH");
    // Preserve the runner's Git selection, including Homebrew on macOS.
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").expect("runner PATH"),
    )))
    .expect("fixture PATH");
    (scratch, path)
}

/// Runs `script` with `sh -c` in `at`, isolated from the user's config,
/// within what's left of the test's [`HANG_LIMIT`]; its exit status and
/// combined output.
fn sh(
    scratch: &Scratch,
    path: &std::ffi::OsStr,
    at: &std::path::Path,
    script: &str,
) -> (bool, String) {
    let home = scratch.0.join("home");
    let stdout = scratch.0.join("stdout");
    let stderr = scratch.0.join("stderr");
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../mdkg-run/tests/fixtures/fake-claude.sh");
    let mut child = Child(
        Command::new("/bin/sh")
            .args(["-c", script])
            .current_dir(at)
            .env_clear()
            .env("PATH", path)
            .env("TMPDIR", &scratch.0)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("MDKG_RUN_CLAUDE", fixture)
            .env("MDKG_RUN_SECURITY", "/usr/bin/false")
            .stdin(Stdio::null())
            .stdout(fs::File::create(&stdout).expect("stdout"))
            .stderr(fs::File::create(&stderr).expect("stderr"))
            .process_group(0)
            .spawn()
            .expect("run script"),
    );
    let deadline = deadline();
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("poll script") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the test's scripts exceeded {HANG_LIMIT:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = format!(
        "{}\n{}",
        fs::read_to_string(stdout).expect("stdout"),
        fs::read_to_string(stderr).expect("stderr")
    );
    (status.success(), output)
}

/// The guide's setup example: the `sh` block of its Start agents section.
fn setup_example(guide: &str) -> String {
    guide
        .split_once("## Start agents\n")
        .expect("start section")
        .1
        .split_once("```sh\n")
        .expect("setup example")
        .1
        .split_once("\n```")
        .expect("end of example")
        .0
        .to_owned()
}

/// Ref mode's guide is its own: it never sends a ref-mode user to a graph
/// checkout, a `.mdkg` to commit, or a merge into main; and its example,
/// run verbatim, publishes the definition to the graph ref and launches
/// from the code checkout. Install's note names the guide where it is.
#[test]
fn ref_mode_readme_describes_ref_mode() {
    let (scratch, path) = fixture("ref-guide");
    let repo = scratch.0.join("repo");
    test_git::init(&repo, "main");
    let init = "set -eu\ngit commit -q --allow-empty -m code\n\
                mdkg init --setup local --work local\n\
                git show refs/heads/mdkg-sync:.mdkg/README.md > guide\n";
    let (ok, output) = sh(&scratch, &path, &repo, init);
    assert!(ok, "{output}");
    assert!(
        output.contains("committed .mdkg/README.md to refs/heads/mdkg-sync"),
        "{output}"
    );
    assert!(!output.contains("wrote .mdkg"), "{output}");
    assert!(
        output.contains("git show refs/heads/mdkg-sync:.mdkg/README.md"),
        "{output}"
    );
    assert!(
        !repo.join(".mdkg").exists(),
        "ref-mode init writes no checkout file"
    );
    let guide = fs::read_to_string(repo.join("guide")).expect("guide on the ref");
    for checkout_only in [
        "--root .worktrees/graph",
        "git add .mdkg",
        "squash or rebase\nmerge",
        "Use a merge commit",
        "Edit canonical skills",
        "mdkg skills sync\n",
        "Skills[mdkg skills sync]",
    ] {
        assert!(
            !guide.contains(checkout_only),
            "ref-mode guide has {checkout_only:?}"
        );
    }
    // Agents get a lead: read the skill, never init an existing clone.
    let lead = guide.split_once("\n\n## ").expect("the guide's opening").0;
    assert!(lead.contains("mdkg skills show mdkg-workflow"), "{lead}");
    assert!(
        lead.contains("Never run\n`mdkg init` in an existing clone"),
        "{lead}"
    );
    // A graph-only init adds the skill later, on the graph ref.
    assert!(guide.contains("publishes it on the graph ref"), "{guide}");
    // The integration recipe, as written, mirrors the skills from the
    // graph ref (`skills sync` would remove them here).
    let integrations = guide
        .split_once(
            "For all harness integrations together (every row above but `hooks:git`):\n\n```sh\n",
        )
        .expect("integration recipe")
        .1
        .split_once("\n```")
        .expect("end of recipe")
        .0;
    let (ok, output) = sh(
        &scratch,
        &path,
        &repo,
        &format!("set -eu\n{integrations}\n"),
    );
    assert!(ok, "{output}");
    // The AGENTS.md it installs names the guide where ref mode keeps it.
    let agents = fs::read_to_string(repo.join("AGENTS.md")).expect("AGENTS.md");
    assert!(
        agents.contains("git show <graph ref>:.mdkg/README.md"),
        "{agents}"
    );
    assert!(
        agents.contains("`mdkg install` refreshes the mirrors"),
        "{agents}"
    );
    // Skills sync refuses here, before writing anything; add finds the
    // graph ref's skill already this build's.
    let (ok, output) = sh(
        &scratch,
        &path,
        &repo,
        "set -eu\nif mdkg skills sync; then exit 1; fi\nmdkg skills sync --json || true\n\
         mdkg skills add mdkg-workflow --json\n",
    );
    assert!(ok, "{output}");
    assert!(output.contains("skill.ref_mode"), "{output}");
    assert!(output.contains("\"action\": \"kept\""), "{output}");
    assert_eq!(
        output
            .matches("`mdkg install` refreshes the skill mirrors")
            .count(),
        2,
        "{output}"
    );
    for mirror in [".agents/skills", ".claude/skills"] {
        assert!(
            repo.join(mirror).join("mdkg-workflow/SKILL.md").is_file(),
            "{mirror}: {output}"
        );
    }
    // Validate checks the checkout's mirrors against the graph ref's skills.
    let (ok, output) = sh(&scratch, &path, &repo, "mdkg skills validate --json");
    assert!(ok, "{output}");
    assert!(!output.contains("skill.mirror"), "{output}");
    // A changed mirror is drift that install repairs from the graph ref, and
    // a mirror folder linked to the other one is a mirror.
    let (ok, output) = sh(
        &scratch,
        &path,
        &repo,
        "set -eu\nf=.claude/skills/mdkg-workflow/SKILL.md\nchmod u+w \"$f\"\necho changed >> \"$f\"\n\
         mdkg skills validate --json || true\nmdkg install\n\
         cmp \"$f\" .agents/skills/mdkg-workflow/SKILL.md\n\
         rm -r .claude/skills\nln -s ../.agents/skills .claude/skills\n\
         echo CLEAN >&2\nmdkg skills validate --json >&2\n\
         cp -R .agents/skills elsewhere\nrm .claude/skills\nln -s ../elsewhere .claude/skills\n\
         echo FOREIGN >&2\nmdkg skills validate --json >&2 || true\n\
         rm .claude/skills\nrm -rf elsewhere\nmdkg install >/dev/null\n",
    );
    assert!(ok, "{output}");
    let (damaged, rest) = output.split_once("CLEAN").expect("both runs");
    let (clean, foreign) = rest.split_once("FOREIGN").expect("foreign run");
    assert!(damaged.contains("skill.mirror_drift"), "{output}");
    assert!(damaged.contains("run `mdkg install`"), "{output}");
    assert!(damaged.contains("commit or set those aside"), "{output}");
    assert!(!damaged.contains("edit the .mdkg/skills"), "{output}");
    assert!(!clean.contains("skill.mirror"), "{output}");
    assert!(foreign.contains("isn't another mirror"), "{output}");
    // After a --graph-only init, skills add publishes the skill on the
    // graph ref, never in the checkout.
    let bare_skills = scratch.0.join("bare-skills");
    test_git::init(&bare_skills, "main");
    let (ok, output) = sh(
        &scratch,
        &path,
        &bare_skills,
        "set -eu\ngit commit -q --allow-empty -m code\ngit config mdkg.graph.ref refs/heads/mdkg-sync\n\
         mdkg init --work local --graph-only\n\
         git show refs/heads/mdkg-sync:.mdkg/README.md > graph-only-guide\n\
         if git cat-file -e refs/heads/mdkg-sync:.mdkg/skills/mdkg-workflow/SKILL.md; then exit 1; fi\n\
         mdkg skills add mdkg-workflow --json\n\
         git cat-file -e refs/heads/mdkg-sync:.mdkg/skills/mdkg-workflow/SKILL.md\n\
         test ! -e .mdkg\n\
         mdkg install --enable skills:.agents/skills >/dev/null\n\
         test -f .agents/skills/mdkg-workflow/SKILL.md\n",
    );
    assert!(ok, "{output}");
    assert!(output.contains("\"action\": \"created\""), "{output}");
    // Its guide adds the workflow skill before it shows it, and names
    // both shipped skills with both adds.
    let graph_only = fs::read_to_string(bare_skills.join("graph-only-guide")).expect("guide");
    let lead = graph_only.split_once("\n\n").expect("title").1;
    assert!(
        lead.starts_with("Agents: this graph started without the skills init ships. Add the\n"),
        "{graph_only}"
    );
    assert!(
        graph_only.find("`mdkg skills add mdkg-workflow`") < graph_only.find("skills show"),
        "{graph_only}"
    );
    assert!(
        graph_only
            .contains("mdkg skills add mdkg-workflow\nmdkg skills add mdkg-capability-advisor\n"),
        "{graph_only}"
    );
    let commands = setup_example(&guide);
    assert!(
        commands
            .lines()
            .last()
            .unwrap()
            .ends_with("agents up worker")
    );
    let script = format!(
        "set -eu\nmdkg --as guide-check msg send --to worker --kind note --text 'Guide check'\n\
         {commands} --once\n\
         git show refs/heads/mdkg-sync:.mdkg/agents/worker.json > committed-definition\n\
         git status --porcelain --untracked-files=no > code-changes\n\
         git log --format=%s main > code-log\n"
    );
    let (ok, output) = sh(&scratch, &path, &repo, &script);
    assert!(ok, "{output}");
    // Install names the guide by a command that works here.
    let note = "`git show refs/heads/mdkg-sync:.mdkg/README.md`";
    assert!(output.contains(note), "{output}");
    assert!(!output.contains("See .mdkg/README.md"), "{output}");
    assert!(
        fs::read_to_string(repo.join("committed-definition"))
            .expect("definition on the graph ref")
            .contains("claude")
    );
    assert_eq!(
        fs::read_to_string(repo.join("code-log")).expect("code log"),
        "code\n",
        "the guide's steps commit nothing to the code branch"
    );
    assert!(
        repo.join(".worktrees/worker/claude.args").is_file(),
        "recipe must reach the fake harness: {output}"
    );
}

#[test]
fn ref_mode_readme_launches_once_on_unborn_main() {
    let (scratch, path) = fixture("ref-guide-unborn");
    let repo = scratch.0.join("repo");
    test_git::init(&repo, "main");
    let init = "set -eu\nmdkg init --setup local --work local\n\
                if git rev-parse --verify --quiet HEAD; then exit 1; fi\n\
                git show refs/heads/mdkg-sync:.mdkg/README.md > guide\n";
    let (ok, output) = sh(&scratch, &path, &repo, init);
    assert!(ok, "{output}");
    let guide = fs::read_to_string(repo.join("guide")).expect("guide on the ref");
    let commands = setup_example(&guide);
    let setup = commands
        .strip_suffix("\nmdkg agents up worker")
        .expect("setup ends with the watcher");
    let once = guide
        .split("```sh\n")
        .find(|block| block.starts_with("mdkg msg send "))
        .expect("handoff")
        .split_once("\n```")
        .expect("end of example")
        .0;
    assert!(once.ends_with("mdkg agents up worker --once --as launcher"));
    let script = format!("set -eu\n{setup}\n{once}\ntest \"$(git rev-list --count main)\" = 1\n");
    let (ok, output) = sh(&scratch, &path, &repo, &script);
    assert!(ok, "{output}");
    assert!(
        repo.join(".worktrees/worker/claude.args").is_file(),
        "the worker must reach the fake harness\n{output}"
    );
}

/// A clone of a ref-mode repository that fetched the graph ref: commands
/// that find no config point to adoption, init refuses to start a second
/// graph (unless asked to), and the named install adopts it.
#[test]
fn clone_with_fetched_graph_ref_points_to_adoption() {
    let (scratch, path) = fixture("ref-clone");
    let top = scratch.0.clone();
    test_git::init_with(&top.join("remote.git"), "main", &["--bare"]);
    test_git::init(&top.join("repo"), "main");
    let setup = "set -eu\ncd repo\ngit commit -q --allow-empty -m code\ngit remote add origin ../remote.git\n\
                 git config mdkg.graph.ref refs/heads/mdkg-graph\nmdkg init --work local\n\
                 git push -q origin main mdkg-graph\ncd ..\ngit clone -q remote.git clone\n";
    let (ok, output) = sh(&scratch, &path, &top, setup);
    assert!(ok, "{output}");
    let clone = top.join("clone");
    test_git::set_identity(&clone);
    let adopt = "run `mdkg install --setup personal`";
    for command in ["mdkg list", "mdkg status", "mdkg doctor"] {
        let (ok, output) = sh(&scratch, &path, &clone, command);
        assert!(!ok, "{command}: {output}");
        assert!(output.contains(adopt), "{command}: {output}");
        assert!(
            output.contains("refs/remotes/origin/mdkg-graph"),
            "{command}: {output}"
        );
    }
    // Neither mode's init forks the graph.
    for script in [
        "mdkg init --work local",
        "mdkg init --work local --json",
        "git config mdkg.graph.ref refs/heads/mdkg-graph && mdkg init --work local; \
         s=$?; git config --unset mdkg.graph.ref; exit $s",
    ] {
        let (ok, output) = sh(&scratch, &path, &clone, script);
        assert!(!ok, "{script}: {output}");
        assert!(output.contains("init.graph_fetched"), "{script}: {output}");
        assert!(
            output.contains("install --setup personal"),
            "{script}: {output}"
        );
        assert!(
            !clone.join(".mdkg").exists(),
            "{script}: init wrote a graph"
        );
        let (_, local) = sh(
            &scratch,
            &path,
            &clone,
            "git rev-parse -q --verify refs/heads/mdkg-graph",
        );
        assert!(
            local.trim().is_empty(),
            "{script}: init made a graph ref: {local}"
        );
    }
    // Any other fetched graph fails closed too, with install's help in
    // place of a command whose setup might not fit it.
    let generic = "adopt it with `mdkg install --setup <personal|professional>`";
    let (ok, output) = sh(
        &scratch,
        &path,
        &clone,
        "set -eu\ngit update-ref refs/remotes/no/such/mdkg-graph refs/remotes/origin/mdkg-graph\n\
         git update-ref -d refs/remotes/origin/mdkg-graph\nmdkg list || true\n\
         if mdkg init --work local; then exit 1; fi\ntest ! -e .mdkg\n\
         git update-ref -d refs/remotes/no/such/mdkg-graph",
    );
    assert!(ok, "{output}");
    assert!(
        output.contains("refs/remotes/no/such/mdkg-graph"),
        "{output}"
    );
    assert!(output.contains(generic), "{output}");
    assert!(output.contains("init.graph_fetched"), "{output}");
    assert!(!output.contains("or run `mdkg init`"), "{output}");
    assert!(!output.contains("--setup personal`"), "{output}");
    // Another remote's graph gets the same hint.
    let (ok, output) = sh(
        &scratch,
        &path,
        &top,
        "set -eu\ngit clone -q --bare remote.git graph.git\ncd clone\n\
         git remote add mine ../graph.git\ngit fetch -q mine\nmdkg list || true",
    );
    assert!(ok, "{output}");
    assert!(output.contains("refs/remotes/mine/mdkg-graph"), "{output}");
    assert!(output.contains(generic), "{output}");
    assert!(!output.contains("--graph-remote"), "{output}");
    // A graph remote whose host made `mdkg-graph` its default branch: a
    // graph-only default is a graph ref, never code to merge.
    let (ok, output) = sh(
        &scratch,
        &path,
        &clone,
        "set -eu\ngit symbolic-ref refs/remotes/mine/HEAD refs/remotes/mine/mdkg-graph\n\
         mdkg list || true\nif mdkg init --work local; then exit 1; fi\ntest ! -e .mdkg\n\
         git symbolic-ref -d refs/remotes/mine/HEAD",
    );
    assert!(ok, "{output}");
    assert!(output.contains("refs/remotes/mine/mdkg-graph"), "{output}");
    assert!(
        output.contains("switch to or merge your team's default branch"),
        "{output}"
    );
    assert!(!output.contains("git merge"), "{output}");
    // A personal graph ref that keeps the whole repository: the hint
    // gives both routes, and with no default branch holding the graph it
    // names no branch to merge.
    let (ok, output) = sh(
        &scratch,
        &path,
        &clone,
        "set -eu\ngit fetch -q origin\ng=$(git rev-parse refs/remotes/origin/mdkg-graph)\n\
         export GIT_INDEX_FILE=.git/full-index\ngit read-tree refs/remotes/origin/main\n\
         git read-tree --prefix=.mdkg/ \"$g:.mdkg\"\nt=$(git write-tree)\nunset GIT_INDEX_FILE\n\
         rm .git/full-index\n\
         git update-ref refs/remotes/origin/mdkg-graph \"$(git commit-tree -p refs/remotes/origin/main -m full \"$t\")\"\n\
         test ! -e .mdkg\nmdkg list || true\n\
         git update-ref refs/remotes/origin/mdkg-graph \"$g\"\n",
    );
    assert!(ok, "{output}");
    assert!(output.contains(adopt), "{output}");
    assert!(
        output.contains("merge your team's default branch"),
        "{output}"
    );
    assert!(!output.contains("git merge"), "{output}");
    let (ok, output) = sh(
        &scratch,
        &path,
        &clone,
        "set -eu\ngit remote remove mine\ngit fetch -q origin\n\
         mdkg install --setup personal\nmdkg list\nmdkg status\nmdkg doctor\n\
         if mdkg doctor --strict; then exit 1; fi\n",
    );
    assert!(ok, "the named install adopts the graph: {output}");
    // Its graph remote isn't approved yet: a warning (so `--strict` fails)
    // with the approve hint, until a person approves it (0.7.2 graph sync).
    assert!(
        output.contains("not approved: nothing is pulled from or pushed to it"),
        "{output}"
    );
    assert!(output.contains("graph remote approve"), "{output}");
    // A graph published under a custom name, which the clone's config
    // names, is found as well.
    let (ok, output) = sh(
        &scratch,
        &path,
        &top,
        "set -eu\ngit -C remote.git branch team-graph mdkg-graph\ngit -C remote.git branch -D mdkg-graph\n\
         git clone -q -b main remote.git team\ncd team\n\
         git config mdkg.graph.ref refs/heads/team-graph\ngit config mdkg.graph.remote origin\n\
         git config mdkg.graph.remoteRef refs/heads/team-graph\n\
         if mdkg init --work local; then exit 1; fi\n\
         ! git rev-parse -q --verify refs/heads/team-graph\n\
         git -C ../remote.git branch mdkg-graph team-graph",
    );
    assert!(ok, "{output}");
    assert!(output.contains("init.graph_fetched"), "{output}");
    assert!(
        output.contains("refs/remotes/origin/team-graph"),
        "{output}"
    );
    // A fetched config git can't fully read fails closed: a blob a
    // partial clone hasn't fetched, a tree that isn't local, a ref name
    // that isn't UTF-8, and a git that can't run at all.
    let probe = top.join("probe");
    test_git::init(&probe, "main");
    let (ok, output) = sh(
        &scratch,
        &path,
        &probe,
        "set -eu\ngit commit -q --allow-empty -m code\n\
         refuse() { if mdkg init --work local \"$@\"; then exit 1; fi; test ! -e .mdkg; }\n\
         graph() { c=$(git commit-tree -m g \"$1\"); git update-ref refs/remotes/o/g \"$c\"; }\n\
         b=$(printf '100644 blob %040d\\tconfig.json\\n' 1 | git mktree --missing)\n\
         graph \"$(printf '040000 tree %s\\t.mdkg\\n' \"$b\" | git mktree)\"\necho CASE blob >&2\nrefuse\n\
         git update-ref refs/remotes/o/feature/HEAD refs/remotes/o/g\ngit update-ref -d refs/remotes/o/g\n\
         if out=$(mdkg init --work local 2>&1); then exit 1; fi\n\
         case $out in *'refs/remotes/o/feature/HEAD holds a graph'*) ;; *) echo \"$out\" >&2; exit 1;; esac\n\
         git update-ref refs/remotes/o/g refs/remotes/o/feature/HEAD\ngit update-ref -d refs/remotes/o/feature/HEAD\nmkdir -p sub\n(cd sub && refuse && git config mdkg.graph.ref refs/heads/mdkg-graph && refuse; \
         s=$?; git config --unset mdkg.graph.ref; exit $s)\ntest ! -e sub/.mdkg\n\
         ! git rev-parse -q --verify refs/heads/mdkg-graph\n\
         graph \"$(printf '040000 tree %s\\tsub\\n' \"$(printf '040000 tree %s\\t.mdkg\\n' \"$b\" | git mktree)\" | git mktree)\"\n\
         (cd sub && refuse)\nif mdkg init --work local --root sub; then exit 1; fi\ntest ! -e sub/.mdkg\n\
         graph \"$(printf '040000 tree %s\\t:api\\n' \"$(printf '040000 tree %s\\t.mdkg\\n' \"$b\" | git mktree)\" | git mktree)\"\n\
         named() { if out=$(\"$@\" 2>&1); then exit 1; fi; case $out in \
         *'refs/remotes/o/g holds a graph'*'install --setup'*) ;; *) echo \"$out\" >&2; exit 1;; esac; }\n\
         mkdir :api\n(cd :api && named mdkg init --work local)\nnamed mdkg init --work local --root :api\n\
         test ! -e :api/.mdkg\n\
         graph \"$(printf '040000 tree %040d\\t.mdkg\\n' 2 | git mktree --missing)\"\necho CASE tree >&2\nrefuse\n\
         git update-ref -d refs/remotes/o/g\n\
         printf '%s refs/remotes/o/a\\377\\n' \"$(git rev-parse HEAD)\" >> .git/packed-refs\n\
         echo CASE name >&2\nrefuse\nrm .git/packed-refs\n\
         mkdir fake\nprintf '#!/bin/sh\\nexit 1\\n' > fake/git\nchmod +x fake/git\n\
         echo CASE git >&2\nPATH=\"$PWD/fake:$PATH\" refuse --in-checkout\nrm -r fake\n\
         graph \"$(printf '040000 tree %s\\t.mdkg\\n' \"$(printf '040000 tree %s\\tconfig.json\\n' \"$(git mktree </dev/null)\" | git mktree)\" | git mktree)\"\n\
         echo CASE none >&2\nmdkg init --work local >&2\ntest -f .mdkg/config.json\n",
    );
    assert!(ok, "{output}");
    let cases: Vec<&str> = output.split("CASE ").skip(1).collect();
    assert_eq!(cases.len(), 5, "{output}");
    // (A git that can't run stops init before the guard; either way it
    // refused and wrote nothing.)
    for case in &cases[..3] {
        assert!(case.contains("init.graph_fetched"), "{case}");
    }
    assert!(
        cases[0].contains("refs/remotes/o/g holds a graph"),
        "{output}"
    );
    // Git couldn't say: the refusal gives both routes, naming no branch.
    for case in &cases[1..3] {
        assert!(case.contains("git couldn't list"), "{case}");
        assert!(
            case.contains("(checkout mode), switch to or merge your team's default branch"),
            "{case}"
        );
        assert!(
            case.contains("install --setup <personal|professional>"),
            "{case}"
        );
        assert!(!case.contains("git merge"), "{case}");
    }
    // `--new-graph` is the explicit way to start another one.
    let (ok, output) = sh(
        &scratch,
        &path,
        &top,
        "set -eu\ngit clone -q remote.git other\ncd other\nmdkg init --work local --new-graph\n\
         test -f .mdkg/config.json\n",
    );
    assert!(ok, "{output}");
}

/// A checkout-mode team repository: the graph merged into main, and a
/// teammate's branch predates it. The hint gives both routes, naming the
/// default branch (never another branch holding the graph) to merge, and
/// init still refuses.
#[test]
fn branch_predating_a_checkout_mode_graph_points_to_merge() {
    let (scratch, path) = fixture("checkout-clone");
    let top = scratch.0.clone();
    test_git::init_with(&top.join("remote.git"), "main", &["--bare"]);
    test_git::init(&top.join("repo"), "main");
    let setup = "set -eu\ncd repo\n\
                 echo code > a.txt\ngit add a.txt\ngit commit -q -m code\ngit branch feature\n\
                 git remote add origin ../remote.git\nmdkg init --work local\ngit add .mdkg\n\
                 git commit -q -m graph\ngit branch bugfix\ngit push -q origin main feature bugfix\ncd ..\n\
                 git clone -q -b feature remote.git mate\n";
    let (ok, output) = sh(&scratch, &path, &top, setup);
    assert!(ok, "{output}");
    let mate = top.join("mate");
    test_git::set_identity(&mate);
    // `origin/bugfix` holds the graph too and sorts first; the hint names
    // the default branch.
    let merge = "merge refs/remotes/origin/main (`git merge refs/remotes/origin/main`), or \
                 switch to main once it's up to date with refs/remotes/origin/main";
    for command in ["mdkg status", "mdkg init --work local"] {
        let (ok, output) = sh(&scratch, &path, &mate, command);
        assert!(!ok, "{command}: {output}");
        assert!(output.contains(merge), "{command}: {output}");
        assert!(output.contains("install --setup"), "{command}: {output}");
        assert!(
            !output.contains("git merge refs/remotes/origin/bugfix"),
            "{command}: {output}"
        );
        assert!(
            !mate.join(".mdkg").exists(),
            "{command}: init wrote a graph"
        );
    }
    let (ok, output) = sh(&scratch, &path, &mate, "mdkg init --work local --json");
    assert!(!ok, "{output}");
    assert!(output.contains("init.graph_fetched"), "{output}");
    // With `origin/mdkg-graph` fetched as well, the hint gives both routes'
    // commands: the default branch to merge, and personal setup's install.
    for command in ["mdkg status", "mdkg init --work local"] {
        let script = format!(
            "set -eu\ngit update-ref refs/remotes/origin/mdkg-graph refs/remotes/origin/bugfix\n\
             if {command}; then s=1; else s=0; fi\n\
             git update-ref -d refs/remotes/origin/mdkg-graph\nexit $s"
        );
        let (ok, output) = sh(&scratch, &path, &mate, &script);
        assert!(ok, "{command}: {output}");
        assert!(output.contains(merge), "{command}: {output}");
        assert!(
            output.contains("run `mdkg install --setup personal`"),
            "{command}: {output}"
        );
        assert!(
            !mate.join(".mdkg").exists(),
            "{command}: init wrote a graph"
        );
    }
    // Another remote's default branch is a graph-only ref whose graph
    // declares a workspace (`w/.mdkg`), and it sorts first: it isn't code
    // to merge, and the code default after it is still named.
    let script = r#"set -eu
cfg=$(git show refs/remotes/origin/main:.mdkg/config.json | awk 'NR==1{print; print "  \"workspaces\": {\"root\": {\"path\": \".\", \"enabled\": true, \"mdkg_dir\": \".mdkg\"}, \"w\": {\"path\": \"w\", \"enabled\": true, \"mdkg_dir\": \".mdkg\"}},"; next} 1')
blob=$(printf '%s\n' "$cfg" | git hash-object -w --stdin)
md=$( (git ls-tree refs/remotes/origin/main:.mdkg | grep -v '	config.json$'; printf '100644 blob %s\tconfig.json\n' "$blob") | git mktree)
x=$(echo x | git hash-object -w --stdin)
w=$(printf '040000 tree %s\t.mdkg\n' "$(printf '100644 blob %s\tx.md\n' "$x" | git mktree)" | git mktree)
t=$(printf '040000 tree %s\t.mdkg\n040000 tree %s\tw\n' "$md" "$w" | git mktree)
git update-ref refs/remotes/mine/mdkg-graph "$(git commit-tree -m g "$t")"
git symbolic-ref refs/remotes/mine/HEAD refs/remotes/mine/mdkg-graph
mdkg status || true
if mdkg init --work local; then exit 1; fi
test ! -e .mdkg
git symbolic-ref -d refs/remotes/mine/HEAD
git update-ref -d refs/remotes/mine/mdkg-graph
"#;
    let (ok, output) = sh(&scratch, &path, &mate, script);
    assert!(ok, "{output}");
    assert_eq!(output.matches(merge).count(), 2, "{output}");
    assert!(!output.contains("git merge refs/remotes/mine"), "{output}");
    // The same graph-only default in a blobless clone that hasn't fetched
    // its config: listed but unreadable, it still isn't code to merge.
    let script = r#"set -eu
md=$(printf '100644 blob %040d\tconfig.json\n' 1 | git mktree --missing)
x=$(echo x | git hash-object -w --stdin)
w=$(printf '040000 tree %s\t.mdkg\n' "$(printf '100644 blob %s\tx.md\n' "$x" | git mktree)" | git mktree)
t=$(printf '040000 tree %s\t.mdkg\n040000 tree %s\tw\n' "$md" "$w" | git mktree)
git update-ref refs/remotes/mine/mdkg-graph "$(git commit-tree -m g "$t")"
git symbolic-ref refs/remotes/mine/HEAD refs/remotes/mine/mdkg-graph
mdkg status || true
if mdkg init --work local; then exit 1; fi
test ! -e .mdkg
git symbolic-ref -d refs/remotes/mine/HEAD
git update-ref -d refs/remotes/mine/mdkg-graph
"#;
    let (ok, output) = sh(&scratch, &path, &mate, script);
    assert!(ok, "{output}");
    assert_eq!(output.matches(merge).count(), 2, "{output}");
    assert!(!output.contains("git merge refs/remotes/mine"), "{output}");
    // Following the hint adopts the team's graph in checkout mode.
    let (ok, output) = sh(
        &scratch,
        &path,
        &mate,
        "set -eu\ngit config user.name Test\ngit config user.email test@example.invalid\n\
         git merge -q --no-edit refs/remotes/origin/main\nmdkg list\n\
         test -z \"$(git config mdkg.graph.ref || true)\"\n",
    );
    assert!(ok, "{output}");
}

#[test]
fn documented_agent_setup_commits_the_definition_and_runs_from_the_graph_checkout() {
    let guide = include_str!("../../mdkg-api/src/init_readme.md");
    let commands = guide
        .split_once("## Start agents\n")
        .expect("start section")
        .1
        .split_once("```sh\n")
        .expect("setup example")
        .1
        .split_once("\n```")
        .expect("end of example")
        .0;
    // Bound the documented watcher to its documented one-pass alternative.
    // Every other command runs verbatim, including Git and install ordering.
    assert!(
        commands
            .lines()
            .last()
            .unwrap()
            .ends_with("agents up worker")
    );
    let commands = format!("{commands} --once");

    for work in ["local", "shared"] {
        let dir = temp::dir("mdkg-init-guide");
        let scratch = Scratch(dir.canonical());
        let repo = scratch.0.join("repo");
        let home = scratch.0.join("home");
        let bin = scratch.0.join("bin");
        for path in [&repo, &home, &bin] {
            fs::create_dir(path).expect("fixture directory");
        }
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_mdkg"), bin.join("mdkg"))
            .expect("candidate CLI on fixture PATH");
        // Preserve the runner's Git selection, including Homebrew on macOS.
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").expect("runner PATH"),
        )))
        .expect("fixture PATH");
        let stdout = scratch.0.join("stdout");
        let stderr = scratch.0.join("stderr");
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../mdkg-run/tests/fixtures/fake-claude.sh");
        // Supply eligible mail so the bounded watcher must launch its worker.
        test_git::init(&repo, "main");
        let script = format!(
            "set -eu\nmdkg init --work {work}\n\
             mdkg --as guide-check msg send --to worker --kind note --text 'Guide check'\n\
             {commands}\n\
             git -C .worktrees/graph show HEAD:.mdkg/agents/worker.json > committed-definition\n\
             git -C .worktrees/graph diff-tree --no-commit-id --name-only -r HEAD > definition-paths\n"
        );
        let mut child = Child(
            Command::new("/bin/sh")
                .args(["-c", &script])
                .current_dir(&repo)
                .env_clear()
                .env("PATH", path)
                .env("TMPDIR", &scratch.0)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .env("MDKG_RUN_CLAUDE", fixture)
                .env("MDKG_RUN_SECURITY", "/usr/bin/false")
                .stdin(Stdio::null())
                .stdout(fs::File::create(&stdout).expect("stdout"))
                .stderr(fs::File::create(&stderr).expect("stderr"))
                .process_group(0)
                .spawn()
                .expect("run recipe"),
        );
        let deadline = deadline();
        let status = loop {
            if let Some(status) = child.0.try_wait().expect("poll recipe") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "the test's recipes exceeded {HANG_LIMIT:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let output = format!(
            "{}\n{}",
            fs::read_to_string(stdout).expect("stdout"),
            fs::read_to_string(stderr).expect("stderr")
        );
        assert!(status.success(), "{work}: {output}");
        assert_eq!(
            fs::read(repo.join("committed-definition")).expect("committed definition"),
            fs::read(repo.join(".worktrees/graph/.mdkg/agents/worker.json"))
                .expect("authored definition"),
            "{work}: agents add must commit the exact definition"
        );
        assert_eq!(
            fs::read_to_string(repo.join("definition-paths")).expect("commit paths"),
            ".mdkg/agents/worker.json\n",
            "{work}: the definition commit must contain only the definition"
        );
        assert!(
            repo.join(".worktrees/worker/claude.args").is_file(),
            "{work}: recipe must reach the fake harness: {output}"
        );
    }
}

/// init writes the project files a repository commits with the umask's
/// mode, as git and an editor do, not 0600: 0644 under 022, and
/// 0600 under 077, so the mode isn't forced either way.
#[test]
fn init_writes_committed_files_with_the_umask_s_mode() {
    use std::os::unix::fs::PermissionsExt;
    for (umask, want) in [("022", 0o644), ("077", 0o600)] {
        let scratch = Scratch(temp::dir("mdkg-cli-init-modes"));
        let repo = scratch.0.join("repo");
        fs::create_dir_all(&repo).expect("repo");
        test_git::init(&repo, "main");
        // The umask in a shell of its own, so this process's umask, which
        // every test thread shares, stays as it is.
        let out = Command::new("/bin/sh")
            .args([
                "-c",
                &format!("umask {umask}; exec \"$0\" init"),
                env!("CARGO_BIN_EXE_mdkg"),
            ])
            .current_dir(&repo)
            .env("HOME", &scratch.0)
            .env("XDG_CONFIG_HOME", &scratch.0)
            .env("XDG_DATA_HOME", &scratch.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("MDKG_ACTOR")
            .output()
            .expect("init");
        assert!(out.status.success(), "{out:?}");
        for file in [
            ".mdkg/config.json",
            ".mdkg/README.md",
            ".mdkg/skills/mdkg-workflow/SKILL.md",
        ] {
            let mode = fs::metadata(repo.join(file))
                .expect(file)
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, want, "{file} under umask {umask}");
        }
    }
}

/// Init and install register the node-file merge driver, once however
/// often they run; with it, two branches' sections appended to one node
/// file merge, ours first, while two front-matter changes still conflict.
/// A checkout without it merges node files as git always has.
#[test]
fn node_files_merge_both_appended_sections_once_the_driver_is_registered() {
    let (scratch, path) = fixture("merge-driver");
    let repo = scratch.0.join("repo");
    test_git::init(&repo, "main");
    let script = r#"set -eu
mdkg init --work local >/dev/null
test "$(git config --get merge.mdkg-node.driver)" = "mdkg merge-driver node %O %A %B %L %P"
test "$(grep -cx '/work/\*.md merge=mdkg-node' .mdkg/.gitattributes)" = 1
mdkg validate >/dev/null 2>&1
mkdir -p .mdkg/work && f=.mdkg/work/fix-login.md
printf -- '---\nid: task-1\nstatus: todo\n---\n# Overview\n\nFix the login.\n' > "$f"
cp "$f" base.txt
git add -A && git commit -qm base && git tag base
branch() { git checkout -qb "$1" base; cp base.txt "$f"; printf '%s' "$2" >> "$f"; git commit -qam "$1"; }
edit() { git checkout -qb "$1" base; sed "s/status: todo/status: $1/" base.txt > "$f"; git commit -qam "$1"; }
branch a '
# Progress (a)
'
branch b '
# Progress (b)
'
git merge -q --no-edit a
{ cat base.txt; printf '\n# Progress (b)\n\n# Progress (a)\n'; } | cmp - "$f"
edit done
edit backlog
if git merge -q --no-edit done; then echo "front matter merged"; exit 1; fi
grep -q '^<<<<<<< ours$' "$f"
grep -qx 'status: backlog' "$f"
grep -qx 'status: done' "$f"
git merge --abort
echo CASE unregistered
git config --unset merge.mdkg-node.driver
branch c '
# Progress (c)
'
if git merge -q --no-edit a; then echo "merged without the driver"; exit 1; fi
git merge --abort
echo CASE init on the existing graph
mdkg init >/dev/null
test "$(git config --get merge.mdkg-node.driver)" = "mdkg merge-driver node %O %A %B %L %P"
test "$(grep -cx '/work/\*.md merge=mdkg-node' .mdkg/.gitattributes)" = 1
git config --unset merge.mdkg-node.driver
echo CASE install
mdkg install >/dev/null
mdkg install >/dev/null
test "$(git config --get merge.mdkg-node.driver)" = "mdkg merge-driver node %O %A %B %L %P"
test "$(grep -cx '/work/\*.md merge=mdkg-node' .mdkg/.gitattributes)" = 1
git merge -q --no-edit a
{ cat base.txt; printf '\n# Progress (c)\n\n# Progress (a)\n'; } | cmp - "$f"
"#;
    let (ok, output) = sh(&scratch, &path, &repo, script);
    assert!(ok, "{output}");
}

/// The README's quick start, read from README.md and run as written: its
/// setup block once and its task block twice, at the repository's top and
/// in a subfolder. Every step exits 0 (`set -e`), the task is done with
/// the body `--body-file -` gave it, and the rerun finds that same task by
/// its request id rather than making a second.
#[test]
fn readme_quick_start_runs_verbatim_and_again() {
    let readme = include_str!("../../../README.md");
    let section = readme
        .split_once("## Quick start\n")
        .expect("quick start section")
        .1;
    let section = section.split_once("\n## ").map_or(section, |(s, _)| s);
    let blocks: Vec<&str> = section
        .split("```sh\n")
        .skip(1)
        .map(|block| block.split_once("\n```").expect("end of shell block").0)
        .collect();
    let [setup, task] = blocks[..] else {
        panic!("the quick start is a setup block and a task block: {blocks:?}");
    };
    for (subdir, bucket) in [("", "root"), ("nested folder", "at-nested folder")] {
        let (scratch, path) = fixture("readme-quick-start");
        let repo = scratch.0.join("repo");
        let graph = repo.join(subdir);
        fs::create_dir_all(&graph).expect("graph folder");
        test_git::init(&repo, "main");
        let (ok, output) = sh(
            &scratch,
            &path,
            &repo,
            "set -eux\ngit commit -q --allow-empty -m Initial\n",
        );
        assert!(ok, "{output}");
        let (ok, output) = sh(
            &scratch,
            &path,
            &graph,
            &format!("set -eux\n{setup}\n{task}\n"),
        );
        assert!(ok, "{bucket}: {output}");
        let work = repo.join(".git/mdkg/work").join(bucket);
        let done = |work: &std::path::Path| {
            let names: Vec<String> = fs::read_dir(work)
                .unwrap_or_else(|e| panic!("{}: {e}", work.display()))
                .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                .filter(|name| name.starts_with("task-"))
                .collect();
            assert_eq!(names, ["task-check-the-git-version.md"], "{bucket}");
            let text = fs::read_to_string(work.join(&names[0])).expect("the task");
            let (front, body) = text
                .strip_prefix("---\n")
                .and_then(|t| t.split_once("\n---\n"))
                .expect("front matter");
            assert!(front.lines().any(|l| l == "status: done"), "{text}");
            assert_eq!(body, "# Overview\n\nRun git --version.\n", "{text}");
        };
        done(&work);

        let (ok, output) = sh(&scratch, &path, &graph, &format!("set -eux\n{task}\n"));
        assert!(ok, "{bucket} rerun: {output}");
        assert!(output.contains("already made"), "{bucket} rerun: {output}");
        done(&work);
    }
}

/// `mdkg init`'s printed next step `mdkg new task "..."` succeeds verbatim
/// (backlog default, in both checkout and ref mode), and passing `--status todo`
/// with an unfilled task template prints an actionable hint alongside `req.bad_line`.
#[test]
fn init_next_step_new_task_succeeds_and_unfilled_todo_hints() {
    let (scratch, path) = fixture("init-next-step");
    for (name, ref_mode) in [("checkout", false), ("ref", true)] {
        let repo = scratch.0.join(format!("next-step-{name}"));
        test_git::init(&repo, "main");
        let setup = if ref_mode {
            "set -eu\ngit commit -q --allow-empty -m initial\n\
             git config mdkg.graph.ref refs/heads/mdkg-sync\n"
        } else {
            "set -eu\ngit commit -q --allow-empty -m initial\n"
        };
        let (ok, init_out) = sh(
            &scratch,
            &path,
            &repo,
            &format!("{setup}mdkg init --work local\n"),
        );
        assert!(ok, "{name} init: {init_out}");
        assert!(
            init_out.contains("  mdkg new task \"...\"\n"),
            "{name} init next step should omit --status todo:\n{init_out}"
        );
        assert!(
            !init_out.contains("new task \"...\" --status todo"),
            "{name} init next step must not print failing --status todo:\n{init_out}"
        );
        // Verbatim printed next step succeeds immediately after `mdkg init`
        // (even before committing `.mdkg` in checkout mode).
        let (ok, created) = sh(
            &scratch,
            &path,
            &repo,
            "set -eu\nmdkg new task \"Write the first test\" --json\n",
        );
        assert!(ok, "{name} verbatim new task: {created}");
        let envelope: serde_json::Value = serde_json::from_str(&created).expect("json");
        assert_eq!(envelope["ok"], true, "{created}");
        assert_eq!(envelope["data"]["node"]["status"], "backlog", "{created}");
        if !ref_mode {
            let (ok, commit_out) = sh(
                &scratch,
                &path,
                &repo,
                "set -eu\ngit add .mdkg && git commit -q -m 'Start graph'\n",
            );
            assert!(ok, "{name} commit: {commit_out}");
        }

        // Active `--status todo` with unfilled template refuses with `req.bad_line`
        // and an actionable hint.
        let (ok, refused) = sh(
            &scratch,
            &path,
            &repo,
            "mdkg new task \"Unfilled todo\" --status todo --json\n",
        );
        assert!(!ok, "{name} unfilled todo must fail: {refused}");
        let envelope: serde_json::Value = serde_json::from_str(&refused).expect("json");
        let diag = &envelope["diagnostics"][0];
        assert_eq!(diag["code"], "req.bad_line", "{refused}");
        let hint = diag["hint"].as_str().unwrap_or_default();
        assert!(
            hint.contains("backlog") && hint.contains("--body-file") && hint.contains("shall"),
            "{name} missing actionable hint: {refused}"
        );
    }
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
