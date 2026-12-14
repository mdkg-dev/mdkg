use super::*;
use mdkg_api::leases::bind::sweep_materialized;
use mdkg_graph::cache::{Cache, MATERIALIZED_PREFIX, discard_materialized, materialized_folder};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink};

fn marked(temp: &Path) -> PathBuf {
    let id = mdkg_format::Uuid7::now();
    let root = temp.join(format!("{MATERIALIZED_PREFIX}v1-{id}"));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .expect("private graph");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join(format!(".mdkg-owner-{id}")))
        .expect("marker");
    fs::write(root.join("sentinel"), b"owned").expect("sentinel");
    root
}

#[test]
fn previews_and_reports_preserve_foreign_and_abandoned_copies() {
    let s = scratch("sweep-preview");
    let xdg = s.0.join("xdg");
    let repo = fresh_ref_repo(&s, &xdg);
    let temp = s.0.join("tmp");
    fs::create_dir(&temp).unwrap();
    let env = [("TMPDIR", temp.to_str().unwrap())];
    // Model a PID invisible to the child without requiring namespace privileges.
    let legacy = temp.join(format!(
        "{MATERIALIZED_PREFIX}{}-{}",
        i32::MAX,
        mdkg_format::Uuid7::now()
    ));
    fs::create_dir(&legacy).unwrap();
    let live = materialized_folder(&temp);
    let tip = git(&repo, &xdg, &["rev-parse", "refs/heads/mdkg-sync"]);
    // Doctor drops the returned cache before reading the graph.
    drop(
        Cache::open_read_only(&repo)
            .unwrap()
            .materialize(&tip, &[".mdkg".into()], &live)
            .unwrap(),
    );
    let gone = marked(&temp);
    let before = manifest(&temp);
    for args in [
        &["install", "--dry-run"][..],
        &["format"],
        &["doctor"],
        &["list"],
        &["--read-only", "list"],
        &["version"],
    ] {
        let (code, out) = run_json(&repo, &xdg, args, &env);
        assert_eq!(code, 0, "{args:?}: {out}");
        assert_eq!(manifest(&temp), before, "{args:?}");
    }
    assert_eq!(run_raw(&repo, &xdg, &["format", "--invalid"], &env).0, 1);
    assert_eq!(manifest(&temp), before);
    let (code, out) = run_json(&repo, &xdg, &["format", "--write"], &env);
    assert_eq!(code, 0, "{out}");
    assert!(!gone.exists());
    assert!(legacy.is_dir() && live.join(".mdkg/config.json").is_file());
    discard_materialized(&live).unwrap();
    assert!(!live.exists());
}

#[test]
fn graph_binding_sweep_preserves_live_graphs_and_links() {
    let s = scratch("report-sweep");
    let temp = s.0.join("tmp");
    fs::create_dir(&temp).unwrap();
    let live = marked(&temp);
    let abandoned = marked(&temp);
    let keep = s.0.join("keep");
    fs::create_dir(&keep).unwrap();
    fs::write(keep.join("sentinel"), b"keep").unwrap();
    let link = materialized_folder(&temp);
    symlink(&keep, &link).unwrap();
    symlink(&keep, abandoned.join("nested")).unwrap();
    let alias = s.0.join("alias");
    symlink(&temp, &alias).unwrap();

    let lock = fs::File::open(&live).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "an independent reader holds this temporary directory"
    )]
    lock.try_lock().unwrap();
    let legacy = [
        "".to_owned(),
        format!("{}-", i32::MAX),
        format!("{}-", std::process::id()),
    ]
    .map(|pid| {
        temp.join(format!(
            "{MATERIALIZED_PREFIX}{pid}{}",
            mdkg_format::Uuid7::now()
        ))
    });
    for entry in &legacy {
        fs::create_dir(entry).unwrap();
        fs::File::open(entry)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    }
    sweep_materialized(&alias);
    assert!(!abandoned.exists());
    assert!(live.join("sentinel").exists());
    assert!(link.is_symlink() && keep.join("sentinel").exists());
    // Other tests may fork while this lock is held. Release explicitly
    // so a child between fork and exec cannot delay the second sweep.
    lock.unlock().unwrap();
    sweep_materialized(&temp);
    assert!(!live.exists());
    assert!(legacy.iter().all(|p| p.is_dir()));
}

// Run the library binding in a child so its temp_dir is private to this test.
#[test]
fn files_lock_keeps_the_copy_until_drop() {
    let here = std::env::current_dir().unwrap();
    let temp = here.join("files-lock-tmp");
    if std::env::temp_dir() != temp {
        let s = scratch("files-lock");
        let xdg = s.0.join("xdg");
        let repo = fresh_ref_repo(&s, &xdg);
        let _store = mdkg_coord_sqlite::Store::open_for_repo(&repo, 120_000).unwrap();
        let out = isolated(&mut Command::new(std::env::current_exe().unwrap()), &xdg)
            .current_dir(&s.0)
            .env("TMPDIR", s.0.join("files-lock-tmp"))
            .args(["--exact", "sweep::files_lock_keeps_the_copy_until_drop"])
            .output()
            .unwrap();
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{out:?}"
        );
        return;
    }
    fs::create_dir(&temp).unwrap();
    let graph = mdkg_api::Kernel::new(Default::default())
        .open(
            &here.join("repo"),
            mdkg_api::OpenOptions::default().read_only(true),
        )
        .unwrap();
    let guard = graph
        .bind_call_files_non_writing(
            &Default::default(),
            mdkg_api::Transport::Library,
            &mut Vec::new(),
        )
        .unwrap()
        .unwrap();
    let before = manifest(&temp);
    assert!(before.keys().any(|key| key.ends_with(".mdkg/config.json")));
    sweep_materialized(&temp);
    assert_eq!(manifest(&temp), before);
    drop(guard);
    assert!(manifest(&temp).is_empty());
}
