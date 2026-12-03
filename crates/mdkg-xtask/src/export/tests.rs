use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;

const POLICY_TEXT: &str = "# Literal public export paths.\n\n[keep]\nREADME.md\ndocs\nconformance\nscripts/kept.sh\nabsent\n[drop]\ndocs/design/\ndocs/private.md\n[drop_cases]\nsecret-case\n";

fn policy() -> Policy {
    Policy::parse(POLICY_TEXT.as_bytes()).expect("the fixture policy parses")
}

fn set(paths: &[&str]) -> BTreeSet<Vec<u8>> {
    paths.iter().map(|p| p.as_bytes().to_vec()).collect()
}

#[test]
fn the_policy_parses_as_the_exporters_reader_does() {
    assert_eq!(
        policy(),
        Policy {
            keep: [
                "README.md",
                "docs",
                "conformance",
                "scripts/kept.sh",
                "absent"
            ]
            .map(String::from)
            .to_vec(),
            drop: ["docs/design/", "docs/private.md"]
                .map(String::from)
                .to_vec(),
            drop_cases: vec!["secret-case".into()],
        }
    );
    // leak-scan.py's parse_policy refuses each of these.
    for bad in [
        format!("{POLICY_TEXT}[drop]\n"),
        POLICY_TEXT.replace("README.md", "caf\u{e9}"),
        POLICY_TEXT.replace("README.md", "README.md\r"),
        POLICY_TEXT.replace("README.md", "docs/*.md"),
        POLICY_TEXT.replace("README.md", "docs/../x"),
        POLICY_TEXT.replace("README.md", "./README.md"),
        POLICY_TEXT.replace("README.md", "/README.md"),
        POLICY_TEXT.replace("README.md", "-README.md"),
        POLICY_TEXT.replace("README.md", "docs/"),
        POLICY_TEXT.replace("secret-case", "secret-case/"),
        POLICY_TEXT.replace("docs/design/", "docs//design/"),
        "README.md\n[keep]\nx\n[drop]\n[drop_cases]\n".into(),
        "[keep]\n[drop]\n[drop_cases]\n".into(),
        "[keep]\nx\n[drop]\n".into(),
    ] {
        assert!(Policy::parse(bad.as_bytes()).is_err(), "accepted {bad:?}");
    }
    assert!(Policy::parse(b"[keep]\n\xff\n[drop]\n[drop_cases]\n").is_err());
}

#[test]
fn the_export_ships_kept_paths_less_drops_and_dropped_cases() {
    let listed = set(&[
        "README.md",
        "docs/kept.md",
        "docs/designer.md",
        "docs/design/note.md",
        "docs/design/deeper/later.md",
        "docs/private.md",
        "docs/private.md.bak",
        "conformance/cases/secret-case/in.md",
        "conformance/expected/secret-case/out.json",
        "conformance/cases/secret-case-2/in.md",
        "conformance/passing.txt",
        "scripts/kept.sh",
    ]);
    assert_eq!(
        policy().ships(listed).unwrap(),
        set(&[
            "README.md",
            "docs/kept.md",
            "docs/designer.md",
            "docs/private.md.bak",
            "conformance/cases/secret-case-2/in.md",
            "conformance/passing.txt",
            "scripts/kept.sh",
        ])
    );
}

/// F1 (review 1): a file or a link standing where a dropped folder or
/// case would be is dropped too, as the old export's removal did, since
/// the listing and the archive now both come from these rules.
#[test]
fn a_file_at_a_dropped_folders_path_is_dropped() {
    let listed = set(&[
        "docs/design",
        "conformance/cases/secret-case",
        "conformance/expected/secret-case",
        "docs/kept.md",
    ]);
    assert_eq!(policy().ships(listed).unwrap(), set(&["docs/kept.md"]));
}

#[test]
fn a_drop_without_its_slash_naming_a_folder_and_an_empty_export_are_refused() {
    let folder = set(&["docs/private.md/inner.md", "README.md"]);
    let refused = policy().ships(folder).unwrap_err();
    assert!(refused.contains("docs/private.md/"), "{refused}");
    let empty = policy().ships(BTreeSet::new()).unwrap_err();
    assert!(empty.contains("refusing an empty export"), "{empty}");
}

const BASELINE: &str = "# Keep rows sorted by path.\n# The initial inventory.\n\n[[script]]\npath = \"a/private.sh\"\nowner = \"task-01a2268d-50b8-7076-b14d-b01e58eb3563\"\nexpires = 2099-02-28\n\n[[script]]\npath = \"b/kept.py\"\nowner = \"task-01a2268d-50b8-7076-b14d-b01e58eb3563\"\nexpires = 2099-02-28\n\n[[script]]\npath = \"c/private.py\"\nreason = \"fixture\"\n\n[[script]]\npath = \"d/kept.sh\"\nowner = \"task-01a2268d-50b8-7076-b14d-b01e58eb3563\"\nexpires = 2099-02-28\n";

const PROJECTED: &str = "# Keep rows sorted by path.\n# The initial inventory.\n\n[[script]]\npath = \"b/kept.py\"\nowner = \"task-01a2268d-50b8-7076-b14d-b01e58eb3563\"\nexpires = 2099-02-28\n\n[[script]]\npath = \"d/kept.sh\"\nowner = \"task-01a2268d-50b8-7076-b14d-b01e58eb3563\"\nexpires = 2099-02-28\n";

#[test]
fn the_projection_keeps_only_rows_naming_shipped_paths() {
    let shipped = set(&["b/kept.py", "d/kept.sh", "e/other.md"]);
    assert_eq!(
        project_rows(BASELINE, &shipped).unwrap(),
        (PROJECTED.to_owned(), 2)
    );
    let all = set(&["a/private.sh", "b/kept.py", "c/private.py", "d/kept.sh"]);
    assert_eq!(
        project_rows(BASELINE, &all).unwrap(),
        (BASELINE.to_owned(), 0)
    );
    assert!(project_rows("[[script]]\nowner = \"x\"\n", &shipped).is_err());
    assert!(project_rows("[script]\npath = \"x\"\n", &shipped).is_err());
}

#[test]
fn a_dropped_cases_lines_leave_passing_txt() {
    let cases = vec!["secret".to_owned()];
    assert_eq!(
        drop_cases("secret/a\nsecret-2/b\nother/secret/c\nsecret/d", &cases),
        ("secret-2/b\nother/secret/c\n".to_owned(), 2)
    );
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("xtask-export-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn export_folder(name: &str) -> Scratch {
    let out = Scratch::new(name);
    out.write(
        "guard.toml",
        "baselines = \"guard\"\nchecks = [\"script-files\"]\n",
    );
    out
}

fn rows(shipped: &BTreeSet<Vec<u8>>) -> impl FnOnce(&str) -> EditResult + '_ {
    |text| project_rows(text, shipped).map(|(text, n)| (n > 0).then_some((text, n)))
}

type EditResult = Result<Option<(String, usize)>, String>;

#[test]
fn an_exported_baseline_is_rewritten_in_place_and_passes_guard() {
    let out = export_folder("rewrite");
    out.write("guard/script-files.toml", BASELINE);
    out.write("b/kept.py", "");
    out.write("d/kept.sh", "");
    git(&out.0, &["init", "--quiet", "--template="]);
    git(&out.0, &["add", "."]);

    let check = || guard::check_repository(&out.0, &guard::GuardRequest::default());
    let before = check();
    assert_eq!(
        before.data.unwrap().violations,
        2,
        "{:?}",
        before.diagnostics
    );
    let rel = baseline_path(&out.0).unwrap().unwrap();
    assert_eq!(rel, "guard/script-files.toml");
    let root = open_folder(&out.0).unwrap();
    let all = set(&["a/private.sh", "b/kept.py", "c/private.py", "d/kept.sh"]);
    assert_eq!(rewrite(&root, &rel, rows(&all)).unwrap(), 0);
    assert_eq!(fs::read_to_string(out.0.join(&rel)).unwrap(), BASELINE);
    let shipped = set(&["b/kept.py", "d/kept.sh"]);
    assert_eq!(rewrite(&root, &rel, rows(&shipped)).unwrap(), 2);
    assert_eq!(fs::read_to_string(out.0.join(&rel)).unwrap(), PROJECTED);
    let after = check();
    assert!(after.failure.is_none(), "{:?}", after.diagnostics);
    assert_eq!(after.data.unwrap().violations, 0);
}

#[test]
fn a_missing_guard_config_or_baseline_is_nothing_to_project() {
    let out = Scratch::new("missing");
    assert_eq!(baseline_path(&out.0).unwrap(), None);
    let out = export_folder("no-baseline");
    let rel = baseline_path(&out.0).unwrap().unwrap();
    let root = open_folder(&out.0).unwrap();
    assert_eq!(rewrite(&root, &rel, rows(&BTreeSet::new())).unwrap(), 0);
}

#[test]
fn links_in_the_export_are_never_followed() {
    let outside = Scratch::new("outside");
    outside.write("script-files.toml", BASELINE);
    let target = outside.0.join("script-files.toml");
    let rel = "guard/script-files.toml";
    let nothing = BTreeSet::new();

    let linked_folder = export_folder("linked-folder");
    std::os::unix::fs::symlink(&outside.0, linked_folder.0.join("guard")).unwrap();
    let root = open_folder(&linked_folder.0).unwrap();
    assert!(rewrite(&root, rel, rows(&nothing)).is_err());

    let linked_file = export_folder("linked-file");
    fs::create_dir(linked_file.0.join("guard")).unwrap();
    std::os::unix::fs::symlink(&target, linked_file.0.join(rel)).unwrap();
    let root = open_folder(&linked_file.0).unwrap();
    assert!(rewrite(&root, rel, rows(&nothing)).is_err());

    let hard_link = export_folder("hard-link");
    fs::create_dir(hard_link.0.join("guard")).unwrap();
    fs::hard_link(&target, hard_link.0.join(rel)).unwrap();
    let root = open_folder(&hard_link.0).unwrap();
    assert!(rewrite(&root, rel, rows(&nothing)).is_err());

    let linked_config = Scratch::new("linked-config");
    std::os::unix::fs::symlink(&target, linked_config.0.join("guard.toml")).unwrap();
    assert!(baseline_path(&linked_config.0).is_err());

    assert_eq!(fs::read_to_string(&target).unwrap(), BASELINE);
}

/// F6 (review 1): an OUT that is itself a link is refused, so a direct
/// call can't rewrite the baseline in the folder it points at.
#[test]
fn an_export_folder_that_is_a_link_is_refused() {
    let real = export_folder("real-out");
    real.write("guard/script-files.toml", BASELINE);
    let holder = Scratch::new("link-out");
    let out = holder.0.join("out");
    std::os::unix::fs::symlink(&real.0, &out).unwrap();
    assert!(open_folder(&out).is_err());
    let refused = project(Path::new("/nonexistent"), "0", &out);
    assert!(refused.is_err());
    assert_eq!(
        fs::read_to_string(real.0.join("guard/script-files.toml")).unwrap(),
        BASELINE
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| name == "PATH"))
        .env("HOME", dir.parent().unwrap())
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
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The committed policy and tree decide, never the working tree's, and a
/// depth-one clone (F3, review 1: the strict history reader refused it)
/// reads the same export.
#[test]
fn the_committed_policy_decides_and_a_shallow_clone_reads_it() {
    let scratch = Scratch::new("repo");
    let repo = scratch.0.join("repo");
    fs::create_dir(&repo).unwrap();
    git(
        &repo,
        &["init", "--quiet", "--initial-branch", "main", "--template="],
    );
    let write = |rel: &str, text: &str| {
        let path = repo.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(POLICY, POLICY_TEXT);
    for rel in [
        "README.md",
        "docs/kept.md",
        "docs/design/note.md",
        "scripts/kept.sh",
        "scripts/private.sh",
        "conformance/passing.txt",
    ] {
        write(rel, "text\n");
    }
    std::os::unix::fs::symlink("kept.md", repo.join("docs/design.md")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "fixture"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    write(POLICY, "[keep]\nscripts\n[drop]\n[drop_cases]\n");
    write("docs/new.md", "text\n");

    let want = set(&[
        "README.md",
        "docs/kept.md",
        "docs/design.md",
        "scripts/kept.sh",
        "conformance/passing.txt",
    ]);
    mdkg_git::fresh_reads();
    let export = shipped(&repo, &head).unwrap();
    assert_eq!(export.shipped, want);
    assert_eq!(export.policy, policy());

    let shallow = scratch.0.join("shallow");
    let url = format!("file://{}", repo.display());
    git(
        &scratch.0,
        &[
            "clone",
            "--quiet",
            "--depth",
            "1",
            &url,
            shallow.to_str().unwrap(),
        ],
    );
    assert_eq!(
        git(&shallow, &["rev-parse", "--is-shallow-repository"]),
        "true"
    );
    mdkg_git::fresh_reads();
    assert_eq!(shipped(&shallow, &head).unwrap().shipped, want);
}
