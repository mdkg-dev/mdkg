use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_graph::ErrorKind;
use serde_json::{Value, json};

use super::*;

const GRAPH: &str = "0192f3a0-0000-7000-8000-00000000a001";

/// A git repository holding a format 0.7 graph's config, removed when
/// dropped.
pub(super) struct Repo(PathBuf);

impl Repo {
    pub(super) fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mdkg-reach-{tag}-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        let mut git = std::process::Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                git.env_remove(key);
            }
        }
        let init = git
            .args(["init", "-q"])
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(init.success());
        std::fs::write(
            dir.join(".mdkg/config.json"),
            json!({"schema_version": 3, "format_version": "0.7", "graph_id": GRAPH}).to_string(),
        )
        .unwrap();
        Self(std::fs::canonicalize(&dir).unwrap())
    }

    pub(super) fn root(&self) -> &Path {
        &self.0
    }

    fn local(&self) -> PathBuf {
        self.0.join(".git/mdkg/config.local.json")
    }

    fn write_local(&self, value: &Value) {
        std::fs::create_dir_all(self.0.join(".git/mdkg")).unwrap();
        std::fs::write(self.local(), value.to_string()).unwrap();
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn op(name: &str) -> &'static OpSpec {
    crate::registry::find(name).unwrap_or_else(|| panic!("{name}"))
}

/// A route whose transport is `sh -c <script>`: the far side's `--root
/// <root> serve --stdio` become the script's `$0` and arguments.
fn shell(script: &str) -> Route {
    Route {
        graph_id: GRAPH.into(),
        machine: Some("standin".into()),
        reach: Reach {
            host: "hub".into(),
            root: "/nowhere".into(),
            transport: vec!["/bin/sh".into(), "-c".into(), script.into()],
            peer: None,
            timeout_s: None,
        },
    }
}

/// An agent's CLI call, read-write.
fn as_lane() -> Calling<'static> {
    Calling {
        actor: Some("lane-a"),
        actor_origin: None,
        read_only: false,
        interface: Interface::Cli,
        traceparent: None,
    }
}

fn code(report: &Report) -> Code {
    report.diagnostics[0].code
}

#[test]
fn a_reach_entry_for_the_checkout_s_graph_routes_it_and_nothing_else_does() {
    let repo = Repo::new("route");
    assert_eq!(route(repo.root()).unwrap(), None, "no machine-local config");
    repo.write_local(&json!({"coordination": {"store": {"managed": false}}}));
    assert_eq!(route(repo.root()).unwrap(), None, "no reach");
    repo.write_local(&json!({"reach": {"0192f3a0-0000-7000-8000-00000000ffff": {
        "host": "hub", "root": "/g", "transport": ["/bin/true"]}}}));
    // A reach for another graph never lets this checkout run here.
    let e = route(repo.root()).expect_err("another graph's reach");
    assert_eq!(e.diagnostic.code, Code::RemoteUnsupported);
    repo.write_local(&json!({"machine": {"id": "mac"}, "reach": {GRAPH: {
        "host": "hub", "root": "/g", "transport": ["ssh", "hub", "/bin/mdkg-beta"]}}}));
    let routed = route(repo.root()).unwrap().expect("routed");
    assert_eq!(routed.machine.as_deref(), Some("mac"));
    assert_eq!(
        routed.argv(),
        [
            "ssh",
            "hub",
            "/bin/mdkg-beta",
            "'--root'",
            "'/g'",
            "'serve'",
            "'--stdio'"
        ]
    );
    // A reach entry that's there but can't be used is an error, never a
    // fall back to the local store.
    for bad in [
        json!({"reach": []}),
        json!({"reach": {GRAPH: {"host": "hub", "root": "/g", "transport": []}}}),
        json!({"reach": {GRAPH: {"host": "hub"}}}),
        json!({"machine": {"id": 7}, "reach": {GRAPH: {"host": "h", "root": "/g", "transport": ["x"]}}}),
    ] {
        repo.write_local(&bad);
        let e = route(repo.root()).expect_err("refused");
        assert_eq!(e.diagnostic.code, Code::ConfigInvalid, "{bad}");
    }
}

fn no_fault(_: &str) -> Result<(), GraphError> {
    Ok(())
}

/// The route the join-write tests write.
fn joined_route() -> Route {
    Route {
        graph_id: GRAPH.into(),
        machine: Some("standin".into()),
        reach: Reach {
            host: "hub".into(),
            root: "/g".into(),
            transport: vec!["/bin/mdkg-beta".into()],
            peer: None,
            timeout_s: None,
        },
    }
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

/// The names in the config's folder.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_normal_join_writes_the_same_json_as_before() {
    let repo = Repo::new("join-golden");
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    write_join(&repo.local(), &joined_route(), &no_fault).unwrap();
    let golden = format!(
        "{{\n  \"coordination\": {{\n    \"store\": {{\n      \"managed\": true\n    }}\n  }},\n  \
         \"machine\": {{\n    \"id\": \"standin\"\n  }},\n  \"reach\": {{\n    \"{GRAPH}\": {{\n      \
         \"host\": \"hub\",\n      \"root\": \"/g\",\n      \"transport\": [\n        \
         \"/bin/mdkg-beta\"\n      ]\n    }}\n  }}\n}}\n"
    );
    assert_eq!(
        String::from_utf8(std::fs::read(repo.local()).unwrap()).unwrap(),
        golden
    );
    assert_eq!(
        names(repo.local().parent().unwrap()),
        ["config.local.json"],
        "no temporary file or lock is left"
    );
}

/// M1a R1: the temporary file is new and random, so a link or a stale file
/// at the old fixed name (`config.local.json.<pid>.tmp`, which a crashed
/// join or a reused pid leaves) is never followed, truncated or read.
#[cfg(unix)]
#[test]
fn a_join_never_follows_or_clobbers_a_file_at_the_old_temporary_name() {
    let repo = Repo::new("join-tmp-link");
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    let old_tmp = repo
        .local()
        .with_extension(format!("json.{}.tmp", std::process::id()));
    let target = repo.root().join("precious");
    std::fs::write(&target, "precious bytes").unwrap();
    std::os::unix::fs::symlink(&target, &old_tmp).unwrap();
    write_join(&repo.local(), &joined_route(), &no_fault).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"precious bytes");
    assert!(std::fs::symlink_metadata(&old_tmp).unwrap().is_symlink());
    let written: Value = serde_json::from_slice(&std::fs::read(repo.local()).unwrap()).unwrap();
    assert_eq!(written["machine"]["id"], "standin");
    assert!(std::fs::symlink_metadata(repo.local()).unwrap().is_file());

    // A stale regular file there is left as it is, never read as config.
    std::fs::remove_file(&old_tmp).unwrap();
    std::fs::write(&old_tmp, "{\"stale\": true}").unwrap();
    write_join(&repo.local(), &joined_route(), &no_fault).unwrap();
    assert_eq!(std::fs::read(&old_tmp).unwrap(), b"{\"stale\": true}");
    let written: Value = serde_json::from_slice(&std::fs::read(repo.local()).unwrap()).unwrap();
    assert_eq!(written.get("stale"), None);
    let mut want = vec![
        "config.local.json".to_owned(),
        old_tmp.file_name().unwrap().to_string_lossy().into_owned(),
    ];
    want.sort();
    assert_eq!(names(repo.local().parent().unwrap()), want, "no other file");
}

/// A link at the lock's name is a held lock: refused, its target untouched.
#[cfg(unix)]
#[test]
fn a_link_at_the_lock_name_is_refused() {
    let repo = Repo::new("join-lock-link");
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    let before = std::fs::read(repo.local()).unwrap();
    let target = repo.root().join("precious");
    std::fs::write(&target, "precious bytes").unwrap();
    let lock = repo.local().with_extension("json.lock");
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    let e = write_join(&repo.local(), &joined_route(), &no_fault).expect_err("refused");
    assert_eq!(e.diagnostic.code, Code::IoWriteFailed);
    assert_eq!(std::fs::read(&target).unwrap(), b"precious bytes");
    assert_eq!(std::fs::read(repo.local()).unwrap(), before);
}

/// A join keeps only owner read and write bits on replacement and makes a
/// new config 0600. Run in a child with umask 022 regardless of the runner.
#[cfg(unix)]
#[test]
fn a_join_keeps_config_permissions_private() {
    const CHILD: &str = "reach::tests::join_mode_under_umask_022_child";
    let repo = Repo::new("join-mode");
    let token = mdkg_format::Uuid7::now().to_string();
    std::fs::write(repo.root().join(".git").join(MODE_MARK.file), &token).unwrap();
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", r#"umask 022 && exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", CHILD, "--ignored", "--test-threads=1"])
        .arg(format!("{}{token}", MODE_MARK.arg))
        .arg("--nocapture")
        .current_dir(repo.root())
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed") && !stdout.contains(MODE_MARK.refused),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(mode_of(&repo.local()), 0o600, "the child's last join");
}

#[cfg(unix)]
#[test]
#[ignore = "run by a_join_keeps_config_permissions_private under umask 022"]
fn join_mode_under_umask_022_child() {
    use std::os::unix::fs::PermissionsExt as _;
    // Its parent runs it in a fixture it made and marked, as it does the
    // crash child; run any other way, it writes nothing and passes.
    let root = match marked_root(&MODE_MARK) {
        Ok(root) => root,
        Err(why) => {
            println!("{}: {why}", MODE_MARK.refused);
            return;
        }
    };
    let local = root.join(".git/mdkg/config.local.json");
    // The umask is 022 here: a plain file is made 0644.
    let probe = root.join("probe");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .unwrap();
    assert_eq!(mode_of(&probe), 0o644, "this process's umask is 022");
    write_join(&local, &joined_route(), &no_fault).unwrap();
    assert_eq!(mode_of(&local), 0o600, "a new config");
    for mode in [0o600, 0o400, 0o640, 0o644] {
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(mode)).unwrap();
        write_join(&local, &joined_route(), &no_fault).unwrap();
        assert_eq!(mode_of(&local), mode & 0o600, "replacing {mode:o}");
    }
}

/// F4: the umask child, too, writes only in a fixture its parent marked
/// for it: not unmarked, not with a token its marker doesn't hold, and not
/// under the crash child's mark.
#[cfg(unix)]
#[test]
fn the_umask_child_refuses_a_checkout_its_parent_did_not_mark() {
    const CHILD: &str = "reach::tests::join_mode_under_umask_022_child";
    let repo = Repo::new("mode-unmarked");
    let before = names(repo.root());
    for (case, mark, token, held) in [
        ("no token, no marker", &MODE_MARK, None, None),
        ("a token, no marker", &MODE_MARK, Some("t-1"), None),
        (
            "a marker holding another token",
            &MODE_MARK,
            Some("t-1"),
            Some("t-2"),
        ),
        (
            "the crash child's mark",
            &CRASH_MARK,
            Some("t-1"),
            Some("t-1"),
        ),
    ] {
        let marker = repo.root().join(".git").join(mark.file);
        if let Some(held) = held {
            std::fs::write(&marker, held).unwrap();
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", CHILD, "--ignored", "--test-threads=1"])
            .arg("--nocapture")
            .current_dir(repo.root());
        if let Some(token) = token {
            child.arg(format!("{}{token}", mark.arg));
        }
        let out = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(MODE_MARK.refused),
            "{case}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(names(repo.root()), before, "{case}: no probe");
        assert!(
            !repo.local().parent().unwrap().exists(),
            "{case}: no config"
        );
        std::fs::remove_file(&marker).ok();
    }
}

/// The names of the files a join stages beside the config.
#[cfg(unix)]
fn staged_in(folder: &Path) -> Vec<String> {
    names(folder)
        .into_iter()
        .filter(|n| n.starts_with(".config.local.json.tmp-"))
        .collect()
}

/// A transport standing in for the hub: it answers the one `status` a
/// join sends with an ok envelope naming no peer, so the join goes on to
/// write. The envelope is in `<dir>/status.json`, the script's `$0`,
/// made new (O_CREAT|O_EXCL|O_NOFOLLOW): anything already at that name,
/// a link above all, is refused and left as it was.
#[cfg(all(unix, debug_assertions))]
fn status_hub(dir: &Path) -> Result<Vec<String>, String> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Write as _;
    let envelope = crate::envelope::answer(op("coordination.status"), Report::ok(json!({})));
    let file = dir.join("status.json");
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(&file, flags, Mode::from_raw_mode(0o600))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    std::fs::File::from(fd)
        .write_all(envelope.to_string().as_bytes())
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let script = format!(
        r#"IFS= read -r line; id=${{line#*\"id\":\"}}; id=${{id%%\"*}}; printf '{{"v":{PROTOCOL},"id":"%s","exit":0,"envelope":%s}}\n' "$id" "$(cat "$0")""#
    );
    Ok(vec![
        "/bin/sh".into(),
        "-c".into(),
        script,
        file.to_str().unwrap().to_owned(),
    ])
}

/// `machine.join` for the checkout at `root`, through `hub`, with the
/// call's fault inputs.
#[cfg(all(unix, debug_assertions))]
fn join_through(root: &Path, hub: Vec<String>, inputs: crate::CallInputs) -> Report<JoinData> {
    let call = crate::Kernel::new(crate::Options::default())
        .at(root, crate::OpenOptions::default())
        .unwrap()
        .call_via_with(
            crate::Caller::this_process(),
            Some("peer-host".into()),
            crate::Transport::Library,
            None,
            inputs,
        )
        .unwrap();
    let req = JoinRequest {
        graph_id: GRAPH.into(),
        machine: "standin".into(),
        host: "hub".into(),
        host_root: "/g".into(),
        peer: None,
        transport: hub,
    };
    join_op(&call, &req)
}

/// M1a R4, through `machine.join`'s own fault hook (debug builds only, as
/// every `CallInputs` fault): a crash at `join_staged` finds the new
/// config staged whole beside the old one, with its mode, and the old
/// config untouched; the same fault as an error leaves the old config's
/// bytes and mode, and removes the staged file and the lock.
#[cfg(all(unix, debug_assertions))]
#[test]
fn a_fault_at_join_staged_keeps_the_old_config_and_removes_the_temporary_file() {
    use std::os::unix::fs::PermissionsExt as _;
    const CHILD: &str = "reach::tests::join_staged_crash_child";
    let repo = Repo::new("join-staged");
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    std::fs::set_permissions(repo.local(), std::fs::Permissions::from_mode(0o400)).unwrap();
    let before = std::fs::read(repo.local()).unwrap();
    let folder = repo.local().parent().unwrap().to_path_buf();
    let lock = repo.local().with_extension("json.lock");

    let token = mdkg_format::Uuid7::now().to_string();
    std::fs::write(repo.root().join(".git").join(CRASH_MARK.file), &token).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CHILD, "--ignored", "--test-threads=1"])
        .arg(format!("{}{token}", CRASH_MARK.arg))
        .current_dir(repo.root())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(86),
        "the crash at join_staged: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(repo.local()).unwrap(), before);
    assert_eq!(mode_of(&repo.local()), 0o400);
    let staged = staged_in(&folder);
    assert_eq!(staged.len(), 1, "one staged file: {:?}", names(&folder));
    let staged = folder.join(&staged[0]);
    assert_eq!(mode_of(&staged), 0o400, "the replaced config's mode");
    let written: Value = serde_json::from_slice(&std::fs::read(&staged).unwrap()).unwrap();
    assert_eq!(written["coordination"]["store"]["managed"], true);
    assert_eq!(written["machine"]["id"], "standin");
    assert_eq!(written["reach"][GRAPH]["host"], "hub");
    assert!(lock.exists(), "a crash leaves the lock");

    // What the crash left cleared, the same fault as an error.
    let status = repo.root().join("status.json");
    std::fs::remove_file(&staged).unwrap();
    std::fs::remove_file(&lock).unwrap();
    std::fs::remove_file(&status).unwrap();
    let report = join_through(
        repo.root(),
        status_hub(repo.root()).unwrap(),
        crate::CallInputs {
            fail_after: Some("join_staged".into()),
            ..Default::default()
        },
    );
    assert!(report.failure.is_some(), "{report:?}");
    assert_eq!(report.diagnostics[0].code, Code::IoWriteFailed);
    assert!(
        report.diagnostics[0].message.contains("join_staged"),
        "{report:?}"
    );
    assert_eq!(std::fs::read(repo.local()).unwrap(), before);
    assert_eq!(mode_of(&repo.local()), 0o400);
    assert_eq!(
        names(&folder),
        ["config.local.json"],
        "the staged file and the lock are gone"
    );

    // With no fault, the same join writes.
    std::fs::remove_file(&status).unwrap();
    let report = join_through(
        repo.root(),
        status_hub(repo.root()).unwrap(),
        crate::CallInputs::default(),
    );
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(mode_of(&repo.local()), 0o400);
    let written: Value = serde_json::from_slice(&std::fs::read(repo.local()).unwrap()).unwrap();
    assert_eq!(written["machine"]["id"], "standin");
    assert_eq!(names(&folder), ["config.local.json"]);
}

#[cfg(all(unix, debug_assertions))]
#[test]
#[ignore = "run by a_fault_at_join_staged_keeps_the_old_config_and_removes_the_temporary_file, and ends its process"]
fn join_staged_crash_child() {
    // Its parent runs it in the checkout to join, which the parent made
    // and marked, and passes the marker's token as an argument. Run any
    // other way, as in an ignored-test sweep, it writes nothing and
    // passes; so too if anything is already at the hub's status.json.
    let (root, hub) = match marked_root(&CRASH_MARK).and_then(|root| {
        let hub = status_hub(&root)?;
        Ok((root, hub))
    }) {
        Ok(fixture) => fixture,
        Err(why) => {
            println!("{}: {why}", CRASH_MARK.refused);
            return;
        }
    };
    let report = join_through(
        &root,
        hub,
        crate::CallInputs {
            crash_after: Some("join_staged".into()),
            ..Default::default()
        },
    );
    panic!("join_staged was never reached: {report:?}");
}

/// How a parent marks the fixture it runs a writing child in: `file` in
/// the fixture's `.git` folder holds a token the parent passes the child
/// as an argument `<arg><token>` (one more test-name filter, which under
/// `--exact` names no test). A child that finds no such mark prints
/// `refused` and writes nothing.
#[cfg(unix)]
struct Mark {
    file: &'static str,
    arg: &'static str,
    refused: &'static str,
}

/// The crash child's mark.
#[cfg(unix)]
const CRASH_MARK: Mark = Mark {
    file: "mdkg-join-staged-crash-token",
    arg: "mdkg-join-staged-crash-token=",
    refused: "join_staged_crash_child refused",
};

/// The umask child's mark.
#[cfg(unix)]
const MODE_MARK: Mark = Mark {
    file: "mdkg-join-mode-token",
    arg: "mdkg-join-mode-token=",
    refused: "join_mode_under_umask_022_child refused",
};

/// The fixture a child may write in: its current folder, if that passes
/// [`marked_fixture`] with the token its arguments carry for `mark`.
#[cfg(unix)]
fn marked_root(mark: &Mark) -> Result<PathBuf, String> {
    // The kernel reads no environment, so neither does this.
    let token = std::env::args().find_map(|a| a.strip_prefix(mark.arg).map(str::to_owned));
    let cwd = std::env::current_dir().map_err(|e| format!("the current folder: {e}"))?;
    let root = marked_fixture(&cwd, &std::env::temp_dir(), mark, token.as_deref())?;
    confined(&root)?;
    Ok(root)
}

/// F4: what Git discovery finds from the fixture `root` stays inside it.
/// A `.git` with incomplete metadata is walked past, so discovery can find
/// a checkout enclosing the fixture; the git dir, common dir and work tree
/// it resolves, and the common dir a join writes under, must all be, once
/// canonical, `root` or inside it.
#[cfg(unix)]
fn confined(root: &Path) -> Result<(), String> {
    let checkout = mdkg_git::check_worktree(root)
        .map_err(|e| format!("no checkout of its own at {}: {e}", root.display()))?;
    let written = crate::serve::common_dir(root)
        .map_err(|e| format!("no common dir at {}: {e}", root.display()))?;
    for (what, path) in [
        ("git dir", &checkout.git_dir),
        ("common dir", &checkout.common),
        ("work tree", &checkout.top),
        ("join's common dir", &written),
    ] {
        let real = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !real.starts_with(root) {
            return Err(format!(
                "its {what} {} is outside the fixture {}",
                real.display(),
                root.display()
            ));
        }
    }
    Ok(())
}

/// The checkout a child may write in from `cwd`: only a fixture
/// `Repo::new` made, a folder `mdkg-reach-*` right inside the temp folder
/// (both canonical), with a `.git` folder of its own, whose
/// `.git/<mark.file>` is a regular file holding exactly the token its
/// parent passed. A `.git` folder alone doesn't stop Git finding a
/// checkout above it: [`confined`] checks that too.
#[cfg(unix)]
fn marked_fixture(
    cwd: &Path,
    temp: &Path,
    mark: &Mark,
    token: Option<&str>,
) -> Result<PathBuf, String> {
    let token = token
        .filter(|t| !t.is_empty())
        .ok_or_else(|| format!("no {}<token> argument", mark.arg))?;
    let root = std::fs::canonicalize(cwd).map_err(|e| format!("{}: {e}", cwd.display()))?;
    let temp = std::fs::canonicalize(temp).map_err(|e| format!("{}: {e}", temp.display()))?;
    let fixture = root.parent() == Some(temp.as_path())
        && root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("mdkg-reach-"));
    if !fixture {
        return Err(format!(
            "{} is no fixture inside {}",
            root.display(),
            temp.display()
        ));
    }
    let git = root.join(".git");
    if !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is no folder", git.display()));
    }
    let marker = git.join(mark.file);
    match std::fs::symlink_metadata(&marker) {
        Ok(m) if m.is_file() => {}
        _ => return Err(format!("{} is no file", marker.display())),
    }
    let held = std::fs::read(&marker).map_err(|e| format!("{}: {e}", marker.display()))?;
    if held != token.as_bytes() {
        return Err(format!("{} holds another token", marker.display()));
    }
    Ok(root)
}

/// F4: the crash child joins only in a fixture its parent marked. In an
/// unmarked checkout, with or without a token, or with a marker holding
/// another token, it writes nothing; and no folder but a fixture right
/// inside the temp folder passes, such as this crate's own checkout.
#[cfg(all(unix, debug_assertions))]
#[test]
fn the_crash_child_refuses_a_checkout_its_parent_did_not_mark() {
    const CHILD: &str = "reach::tests::join_staged_crash_child";
    let repo = Repo::new("crash-unmarked");
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    let before = std::fs::read(repo.local()).unwrap();
    let folder = repo.local().parent().unwrap().to_path_buf();
    let marker = repo.root().join(".git").join(CRASH_MARK.file);
    for (case, token, held) in [
        ("no token, no marker", None, None),
        ("a token, no marker", Some("t-1"), None),
        ("a marker holding another token", Some("t-1"), Some("t-2")),
    ] {
        if let Some(held) = held {
            std::fs::write(&marker, held).unwrap();
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", CHILD, "--ignored", "--test-threads=1"])
            .arg("--nocapture")
            .current_dir(repo.root());
        if let Some(token) = token {
            child.arg(format!("{}{token}", CRASH_MARK.arg));
        }
        let out = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(CRASH_MARK.refused),
            "{case}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read(repo.local()).unwrap(), before, "{case}");
        assert_eq!(names(&folder), ["config.local.json"], "{case}");
        assert!(!repo.root().join("status.json").exists(), "{case}");
    }

    let temp = std::env::temp_dir();
    let token = Some("t-1");
    std::fs::write(&marker, "t-1").unwrap();
    assert_eq!(
        marked_fixture(repo.root(), &temp, &CRASH_MARK, token).unwrap(),
        repo.root()
    );
    let inner = repo.root().join(".mdkg");
    let real = Path::new(env!("CARGO_MANIFEST_DIR"));
    for cwd in [temp.as_path(), inner.as_path(), real] {
        let e = marked_fixture(cwd, &temp, &CRASH_MARK, token).expect_err("no fixture");
        assert!(e.contains("is no fixture inside"), "{}: {e}", cwd.display());
    }
    // A marker reached through a link is no marker.
    std::fs::remove_file(&marker).unwrap();
    let elsewhere = repo.root().join("token");
    std::fs::write(&elsewhere, "t-1").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &marker).unwrap();
    let e = marked_fixture(repo.root(), &temp, &CRASH_MARK, token).expect_err("a linked marker");
    assert!(e.contains("is no file"), "{e}");
}

/// F4: a marked fixture whose `.git` is a bare folder (no `HEAD`, no
/// `objects`), right inside the temp folder the child sees, which is a
/// writable scratch checkout: Git walks past the fixture's `.git` to the
/// scratch checkout, so both children refuse, and the scratch checkout
/// gets no join lock and no staged or written config.
#[cfg(all(unix, debug_assertions))]
#[test]
fn the_children_refuse_a_fixture_whose_git_discovery_leaves_it() {
    let scratch = Repo::new("scratch");
    let scratch_before = names(scratch.root());
    let scratch_git = names(&scratch.root().join(".git"));
    for (child, mark) in [
        ("reach::tests::join_staged_crash_child", &CRASH_MARK),
        ("reach::tests::join_mode_under_umask_022_child", &MODE_MARK),
    ] {
        let fixture = scratch
            .root()
            .join(format!("mdkg-reach-bare-git-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(fixture.join(".git")).unwrap();
        let token = mdkg_format::Uuid7::now().to_string();
        std::fs::write(fixture.join(".git").join(mark.file), &token).unwrap();
        // The fixture passes the mark's checks with the scratch checkout
        // as the temp folder.
        assert_eq!(
            marked_fixture(&fixture, scratch.root(), mark, Some(&token)).unwrap(),
            fixture
        );
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", child, "--ignored", "--test-threads=1"])
            .arg(format!("{}{token}", mark.arg))
            .arg("--nocapture")
            .current_dir(&fixture)
            .env("TMPDIR", scratch.root())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success()
                && stdout.contains(mark.refused)
                && stdout.contains("outside the fixture"),
            "{child}: {:?}: {stdout}{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            names(&fixture),
            [".git"],
            "{child}: no status.json, no probe"
        );
        assert_eq!(names(&fixture.join(".git")), [mark.file], "{child}");
        assert!(
            !scratch.root().join(".git/mdkg").exists(),
            "{child}: no lock or config in the scratch checkout"
        );
        assert_eq!(names(&scratch.root().join(".git")), scratch_git, "{child}");
        std::fs::remove_dir_all(&fixture).unwrap();
        assert_eq!(names(scratch.root()), scratch_before, "{child}");
    }
}

/// F4: in a fixture its parent marked, the crash child still writes
/// nothing through a link at the hub's `status.json`: whether the link's
/// target outside the fixture exists or not, the child refuses, the
/// target keeps its bytes (or stays missing), and the config is as it was.
#[cfg(all(unix, debug_assertions))]
#[test]
fn the_crash_child_refuses_a_link_at_status_json() {
    const CHILD: &str = "reach::tests::join_staged_crash_child";
    let outside = Repo::new("crash-outside");
    let present = outside.root().join("precious");
    std::fs::write(&present, "precious bytes").unwrap();
    let missing = outside.root().join("missing");
    for (case, target) in [
        ("a present target", &present),
        ("a missing target", &missing),
    ] {
        let repo = Repo::new("crash-status-link");
        repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
        let before = std::fs::read(repo.local()).unwrap();
        let folder = repo.local().parent().unwrap().to_path_buf();
        let status = repo.root().join("status.json");
        std::os::unix::fs::symlink(target, &status).unwrap();
        let token = mdkg_format::Uuid7::now().to_string();
        std::fs::write(repo.root().join(".git").join(CRASH_MARK.file), &token).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--ignored", "--test-threads=1"])
            .arg(format!("{}{token}", CRASH_MARK.arg))
            .arg("--nocapture")
            .current_dir(repo.root())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success()
                && stdout.contains(CRASH_MARK.refused)
                && stdout.contains("status.json"),
            "{case}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read(&present).unwrap(),
            b"precious bytes",
            "{case}"
        );
        assert!(
            std::fs::symlink_metadata(&missing).is_err(),
            "{case}: nothing made"
        );
        assert!(
            std::fs::symlink_metadata(&status).unwrap().is_symlink(),
            "{case}"
        );
        assert_eq!(std::fs::read(repo.local()).unwrap(), before, "{case}");
        assert_eq!(names(&folder), ["config.local.json"], "{case}");
    }
    assert_eq!(names(outside.root()), [".git", ".mdkg", "precious"]);
}

/// M1a R4 in every build: an error at `join_staged` comes after the new
/// config is staged whole, and removes it.
#[cfg(unix)]
#[test]
fn an_error_at_join_staged_removes_the_file_it_staged() {
    use std::os::unix::fs::PermissionsExt as _;
    let repo = Repo::new("join-staged-error");
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    std::fs::set_permissions(repo.local(), std::fs::Permissions::from_mode(0o400)).unwrap();
    let before = std::fs::read(repo.local()).unwrap();
    let folder = repo.local().parent().unwrap().to_path_buf();
    let seen = std::cell::RefCell::new(Vec::new());
    let e = write_join(&repo.local(), &joined_route(), &|step| {
        for name in staged_in(&folder) {
            let staged = folder.join(name);
            seen.borrow_mut().push((
                step.to_owned(),
                mode_of(&staged),
                std::fs::read(&staged).unwrap(),
            ));
        }
        Err(GraphError::failure(
            Code::IoWriteFailed,
            format!("`{step}` (injected)"),
        ))
    })
    .expect_err("faulted");
    assert_eq!(e.diagnostic.code, Code::IoWriteFailed);
    assert!(e.diagnostic.message.contains("join_staged"), "{e:?}");
    let seen = seen.into_inner();
    assert_eq!(seen.len(), 1, "one staged file at the fault");
    let (step, mode, bytes) = &seen[0];
    assert_eq!((step.as_str(), *mode), ("join_staged", 0o400));
    let staged: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(staged["machine"]["id"], "standin");
    assert_eq!(staged["coordination"]["store"]["managed"], true);
    assert_eq!(std::fs::read(repo.local()).unwrap(), before);
    assert_eq!(mode_of(&repo.local()), 0o400);
    assert_eq!(
        names(&folder),
        ["config.local.json"],
        "the staged file and the lock are gone"
    );
}

/// A FIFO or a folder at the config's path is refused at once as
/// unreadable config (never opened in a way that waits for a writer), and
/// stays as it was, with no lock left.
#[cfg(unix)]
#[test]
fn a_fifo_or_a_folder_at_the_config_s_path_is_refused_at_once_and_kept() {
    use std::os::unix::fs::FileTypeExt as _;
    for kind in ["fifo", "folder"] {
        let repo = Repo::new(&format!("join-{kind}"));
        let path = repo.local();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        if kind == "fifo" {
            let made = std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap();
            assert!(made.success());
        } else {
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("inside"), "kept").unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let joining = path.clone();
        std::thread::spawn(move || {
            tx.send(write_join(&joining, &joined_route(), &no_fault))
                .ok();
        });
        let e = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("a join at a {kind} waited"))
            .expect_err(kind);
        assert_eq!(e.diagnostic.code, Code::ConfigUnreadable, "{kind}: {e:?}");
        let kept = std::fs::symlink_metadata(&path).unwrap().file_type();
        if kind == "fifo" {
            assert!(kept.is_fifo(), "the FIFO is kept");
        } else {
            assert!(kept.is_dir(), "the folder is kept");
            assert_eq!(std::fs::read(path.join("inside")).unwrap(), b"kept");
        }
        assert_eq!(
            names(path.parent().unwrap()),
            ["config.local.json"],
            "{kind}: no lock or staged file is left"
        );
    }
}

/// A link at `<common>/mdkg` is refused before anything is made, so
/// nothing is written where it points.
#[cfg(unix)]
#[test]
fn a_link_at_the_config_s_folder_is_refused_with_nothing_written() {
    let repo = Repo::new("join-folder-link");
    let elsewhere = repo.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let folder = repo.local().parent().unwrap().to_path_buf();
    std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
    let e = write_join(&repo.local(), &joined_route(), &no_fault).expect_err("a link");
    assert_eq!(e.diagnostic.code, Code::IoWriteFailed);
    assert!(names(&elsewhere).is_empty(), "nothing written through it");
    assert!(std::fs::symlink_metadata(&folder).unwrap().is_symlink());
}

#[test]
fn a_join_s_write_keeps_the_config_s_other_keys_and_refuses_a_held_lock() {
    let repo = Repo::new("join");
    let route = Route {
        graph_id: GRAPH.into(),
        machine: Some("standin".into()),
        reach: Reach {
            host: "hub".into(),
            root: "/g".into(),
            transport: vec!["/bin/mdkg-beta".into()],
            peer: None,
            timeout_s: None,
        },
    };
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    write_join(&repo.local(), &route, &no_fault).unwrap();
    let written: Value = serde_json::from_slice(&std::fs::read(repo.local()).unwrap()).unwrap();
    assert_eq!(written["coordination"]["store"]["managed"], true);
    assert_eq!(written["machine"]["id"], "standin");
    assert_eq!(
        written["reach"][GRAPH]["transport"],
        json!(["/bin/mdkg-beta"])
    );
    assert_eq!(
        super::route(repo.root()).unwrap().unwrap().reach,
        route.reach
    );
    assert!(
        !repo.local().with_extension("json.lock").exists(),
        "unlocked"
    );
    // Another join holding the file's lock: refused, and nothing lost.
    let before = std::fs::read(repo.local()).unwrap();
    std::fs::write(repo.local().with_extension("json.lock"), "").unwrap();
    let other = Route {
        graph_id: "0192f3a0-0000-7000-8000-00000000ffff".into(),
        ..route.clone()
    };
    let e = write_join(&repo.local(), &other, &no_fault).expect_err("held");
    assert_eq!(e.kind, ErrorKind::Conflict);
    assert_eq!(std::fs::read(repo.local()).unwrap(), before);
}

#[test]
fn only_any_class_one_shot_operations_by_agents_cross_a_transport() {
    assert!(admit(op("msg.send"), Some("lane-a")).is_ok());
    assert!(admit(op("queue.claim"), Some("lane-a")).is_ok());
    assert!(admit(op("node.list"), None).is_ok());
    for (name, actor) in [
        ("msg.send", Some("human:alice")),
        ("queue.claim", Some("human:alice")),
        ("goal.activate", Some("lane-a")),
        ("node.edit", Some("lane-a")),
        ("msg.watch", Some("lane-a")),
    ] {
        let e = admit(op(name), actor).expect_err(name);
        assert_eq!(e.diagnostic.code, Code::RemoteUnsupported, "{name}");
    }
    assert_eq!(
        op("goal.activate").class,
        Class::Operator,
        "the refusal above is an operator op's"
    );
    assert_eq!(op("node.edit").class, Class::Host);
}

#[test]
fn the_far_side_answers_each_line_with_its_id_and_version_and_runs_only_what_it_admits() {
    let find = |name: &str| crate::registry::find(name);
    let line = |v: u32, graph: &str, op: &str, actor: &str| {
        serde_json::to_vec(&Line {
            watch_owner: None,
            actor_origin: None,
            v,
            id: "r-1".into(),
            graph: graph.into(),
            op: op.into(),
            body: json!({}),
            actor: Some(actor.into()),
            machine: Some("standin".into()),
            read_only: true,
            interface: Interface::Mcp,
            traceparent: None,
        })
        .unwrap()
    };
    let ran = answer_line(
        &line(PROTOCOL, GRAPH, "node.list", "lane-a"),
        GRAPH,
        find,
        |op, req| {
            assert_eq!(op.name, "node.list");
            assert_eq!(req.actor.as_deref(), Some("lane-a"));
            assert!(req.read_only, "read-only, as the near call");
            assert_eq!(req.interface, Interface::Mcp);
            (json!({"ran": true}), 0)
        },
    );
    assert_eq!((ran.v, ran.id.as_str(), ran.exit), (PROTOCOL, "r-1", 0));
    assert_eq!(ran.envelope, json!({"ran": true}));
    let never = |_: &'static OpSpec, _: Line| -> (Value, u8) { panic!("nothing runs") };
    for (bytes, code) in [
        (
            line(PROTOCOL + 1, GRAPH, "node.list", "lane-a"),
            "remote.version",
        ),
        // A request for another graph runs nothing here.
        (
            line(
                PROTOCOL,
                "0192f3a0-0000-7000-8000-00000000ffff",
                "node.list",
                "lane-a",
            ),
            "api.graph_unknown",
        ),
        (
            line(PROTOCOL, GRAPH, "msg.import", "lane-a"),
            "remote.unsupported",
        ),
        (
            line(PROTOCOL, GRAPH, "msg.send", "human:alice"),
            "remote.unsupported",
        ),
        (
            line(PROTOCOL, GRAPH, "goal.activate", "lane-a"),
            "remote.unsupported",
        ),
        (
            line(PROTOCOL, GRAPH, "no.such", "lane-a"),
            "api.unsupported",
        ),
        (b"not a request".to_vec(), "usage.invalid_arguments"),
    ] {
        let refused = answer_line(&bytes, GRAPH, find, never);
        assert_eq!(refused.v, PROTOCOL);
        assert_ne!(refused.exit, 0);
        assert_eq!(refused.envelope["ok"], false);
        assert_eq!(refused.envelope["diagnostics"][0]["code"], code);
    }
}

#[test]
fn a_transport_that_exits_or_can_t_start_is_unreachable_with_exit_69() {
    for route in [
        shell("exit 255"),
        Route {
            reach: Reach {
                transport: vec!["/nonexistent/mdkg-beta".into()],
                ..shell("").reach
            },
            ..shell("")
        },
    ] {
        let report = match Link::open(&route) {
            Ok(mut link) => link.call(op("node.list"), json!({}), &as_lane()),
            Err(e) => failed(e),
        };
        assert_eq!(report.failure, Some(ErrorKind::Unavailable));
        assert_eq!(ErrorKind::Unavailable.exit_code(), 69);
        assert_eq!(code(&report), Code::RemoteUnreachable);
        assert!(report.data.is_none(), "a read's loss has no outcome");
    }
}

#[test]
fn a_write_whose_transport_dies_after_the_request_is_unknown_and_never_resent() {
    // The far side reads the request, counts it, and dies without an
    // answer.
    let dir = std::env::temp_dir().join(format!("mdkg-reach-lost-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let seen = dir.join("seen");
    let mut link = Link::open(&shell(&format!(
        "read line; echo \"$line\" >> '{}'; exit 1",
        seen.display()
    )))
    .unwrap();
    let report = link.call(
        op("msg.send"),
        json!({"to": "hub-root", "kind": "note", "text": "hi"}),
        &as_lane(),
    );
    assert_eq!(report.failure, Some(ErrorKind::Unavailable));
    assert_eq!(code(&report), Code::RemoteUnreachable);
    let data = report.data.expect("an outcome");
    assert_eq!(data["outcome"], "unknown");
    let id = data["request_id"].as_str().expect("its id").to_owned();
    let sent = std::fs::read_to_string(&seen).unwrap();
    assert_eq!(sent.lines().count(), 1, "sent once, never again");
    let sent: Line = serde_json::from_str(sent.trim()).unwrap();
    assert_eq!((sent.id, sent.op.as_str()), (id, "msg.send"));
    assert!(!link.alive(), "the link is spent");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_far_side_of_another_protocol_version_is_refused_naming_both() {
    let mut link = Link::open(&shell(
        r#"read line; printf '%s\n' '{"v":99,"id":"x","exit":0,"envelope":{}}'"#,
    ))
    .unwrap();
    let report = link.call(op("node.list"), json!({}), &as_lane());
    assert_eq!(code(&report), Code::RemoteVersion);
    let message = &report.diagnostics[0].message;
    assert!(
        message.contains("99") && message.contains(&PROTOCOL.to_string()),
        "{message}"
    );
    assert!(report.failure.is_some());
}

#[test]
fn a_call_s_deadline_is_its_wait_and_its_budget() {
    let wait = op("msg.wait");
    assert_eq!(
        deadline(wait, &json!({"timeout": 30}), CALL_BUDGET),
        CALL_BUDGET + Duration::from_secs(30)
    );
    assert_eq!(
        deadline(op("node.list"), &json!({}), CALL_BUDGET),
        CALL_BUDGET
    );
}

/// A far side that never reads its stdin can't hold a call past its deadline,
/// even with a request larger than the pipe holds; the request was never
/// taken whole, so it's no unknown outcome; and the transport's whole process
/// group is killed, a wrapper's child too.
#[test]
fn a_far_side_that_never_reads_is_cut_off_at_the_deadline_with_its_group() {
    let dir = std::env::temp_dir().join(format!("mdkg-reach-stuck-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid = dir.join("pid");
    let mut route = shell(&format!("echo $$ > '{}'; sleep 60 & wait", pid.display()));
    route.reach.timeout_s = Some(1);
    let mut link = Link::open(&route).unwrap();
    let started = std::time::Instant::now();
    let text = "x".repeat(4 << 20);
    let report = link.call(
        op("msg.send"),
        json!({"to": "hub-root", "kind": "note", "text": text}),
        &as_lane(),
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(code(&report), Code::RemoteUnreachable);
    assert_eq!(report.failure, Some(ErrorKind::Unavailable));
    assert!(
        report.data.is_none(),
        "never taken whole: {:?}",
        report.data
    );
    assert!(!link.alive());
    let group = std::fs::read_to_string(&pid).unwrap().trim().to_owned();
    let gone = (0..100).any(|_| {
        let alive = std::process::Command::new("/bin/kill")
            .args(["-0", "--", &format!("-{group}")])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if alive {
            std::thread::sleep(Duration::from_millis(50));
        }
        !alive
    });
    assert!(gone, "the transport's group {group} outlived the link");
    std::fs::remove_dir_all(&dir).ok();
}

/// A machine-local config that's there but can't be read as
/// config may name a reach: the route refuses, and the checkout counts as
/// routed, never as one that runs on its own store.
#[test]
fn an_unreadable_local_config_refuses_rather_than_running_here() {
    let repo = Repo::new("unreadable");
    std::fs::create_dir_all(repo.local().parent().unwrap()).unwrap();
    std::fs::write(repo.local(), "{ not JSON").unwrap();
    let e = route(repo.root()).expect_err("not JSON");
    assert_eq!(e.diagnostic.code, Code::ConfigUnreadable);
    // As the decision reader names the same file it refuses (decisions.rs).
    let named = format!("{} can't be read", repo.local().display());
    assert!(
        e.diagnostic.message.contains(&named),
        "{}",
        e.diagnostic.message
    );
    std::fs::remove_file(repo.local()).unwrap();
    let real = repo.root().join("elsewhere.json");
    std::fs::write(&real, "{}").unwrap();
    std::os::unix::fs::symlink(&real, repo.local()).unwrap();
    assert!(route(repo.root()).is_err(), "a link");
}

/// A far side that took a write's request whole and exited
/// without an answer always leaves `outcome: unknown`, however the
/// writer's note and the far side's exit race: many calls at once, each on
/// its own link.
#[test]
fn every_write_a_far_side_took_whole_is_unknown() {
    let calls: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                (0..12)
                    .map(|_| {
                        let mut link = Link::open(&shell("read line; exit 0")).unwrap();
                        link.call(
                            op("msg.send"),
                            json!({"to": "hub-root", "kind": "note", "text": "hi"}),
                            &as_lane(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for call in calls {
        for report in call.join().unwrap() {
            assert_eq!(code(&report), Code::RemoteUnreachable);
            let outcome = report.data.as_ref().map(|d| d["outcome"].clone());
            assert_eq!(outcome, Some(json!("unknown")), "{:?}", report.diagnostics);
        }
    }
}

#[test]
fn a_huge_wait_or_budget_saturates_the_deadline() {
    let huge = Duration::from_secs(u64::MAX);
    assert_eq!(
        deadline(op("msg.wait"), &json!({"timeout": 30}), huge),
        Duration::MAX
    );
}

#[test]
fn cancelling_a_live_peer_wait_or_check_mode_retires_the_link() {
    assert_eq!(
        deadline(op("msg.wait"), &json!({"done":"true"}), CALL_BUDGET),
        CALL_BUDGET
    );
    let mut link = Link::open(&shell("read line; sleep 120")).unwrap();
    let cancel = link.cancel_handle();
    let waiter = std::thread::spawn(move || {
        let result = link.call(op("msg.wait"), json!({"timeout":120}), &as_lane());
        (code(&result), link.alive())
    });
    cancel.cancel();
    assert_eq!(waiter.join().unwrap(), (Code::ApiDraining, false));
    let mut link = Link::open(&shell(
        "printf 'To authenticate, ' >&2; printf 'visit:' >&2; sleep 120",
    ))
    .unwrap();
    let result = link.call_within(
        op("msg.wait"),
        json!({"done":true}),
        &as_lane(),
        Duration::from_secs(5),
    );
    assert_eq!(code(&result), Code::RemoteAuthRequired);
    assert_eq!(result.failure, Some(ErrorKind::Unavailable));
    assert!(!link.alive());
}

#[test]
fn a_stopped_link_queues_no_write_to_the_transport() {
    for (events, expected) in [
        (vec![], Code::ApiDraining),
        (vec![Event::AuthRequired], Code::RemoteAuthRequired),
        (
            vec![Event::Ended("closed stdout".into()), Event::AuthRequired],
            Code::RemoteAuthRequired,
        ),
        (
            vec![Event::StderrClosed, Event::Ended("closed stdout".into())],
            Code::RemoteUnreachable,
        ),
    ] {
        let (requests, stdin) = mpsc::channel();
        let (events_tx, received) = mpsc::channel();
        let mut link = Link {
            route: shell(""),
            child: None,
            requests: Some(requests),
            events: received,
            events_tx,
            watch_owner: None,
            stderr_open: true,
            stderr: Default::default(),
            max_line: MAX_LINE,
        };
        link.events_tx
            .send(Event::Written("prior request".into(), true))
            .unwrap();
        link.events_tx.send(Event::Answer(Vec::new())).unwrap();
        if events.is_empty() {
            link.cancel_handle().cancel();
        }
        for event in events {
            link.events_tx.send(event).unwrap();
        }
        let result = link.call(
            op("msg.send"),
            json!({"to":"hub-root","kind":"note","text":"hi"}),
            &as_lane(),
        );
        assert_eq!(code(&result), expected);
        assert!(result.data.is_none(), "an unsent write has no outcome");
        assert!(!link.alive());
        assert!(matches!(
            stdin.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
}

#[test]
fn peer_wait_sends_the_bounded_timeout_and_only_named_watches_carry_an_owner() {
    let dir = std::env::temp_dir().join(format!("mdkg-wire-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let sent = dir.join("request");
    let owner = "0192f3a0-0000-7000-8000-00000000a001".to_owned();
    let mut route = shell(r#"IFS= read -r line && printf '%s\n' "$line" > "$0""#);
    route
        .reach
        .transport
        .push(sent.to_str().unwrap().to_owned());
    route.reach.peer = Some("mac".into());
    for (body, seconds, named) in [
        (json!({"watch":"mail","timeout":729}), 120, true),
        (json!({"watch":"mail","timeout":"729"}), 120, true),
        (json!({"watch":"mail","timeout":"11"}), 11, true),
        (json!({"watch":"mail","done":"true"}), 0, true),
        (json!({}), 120, false),
    ] {
        let mut link = Link::open(&route).unwrap();
        assert!(link.set_watch_owner(Some(owner.to_uppercase())).is_err());
        link.set_watch_owner(Some(owner.clone())).unwrap();
        let report = link.call(op("msg.wait"), body, &as_lane());
        assert_eq!(code(&report), Code::RemoteUnreachable);
        let line: Line = serde_json::from_slice(&std::fs::read(&sent).unwrap()).unwrap();
        assert_eq!(line.body["timeout"], seconds);
        assert_eq!(line.watch_owner.as_deref(), named.then_some(owner.as_str()));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_fenced_answer_retires_even_a_child_still_reading_requests() {
    let mut link = Link::open(&shell("cat >/dev/null")).unwrap();
    let ack_fenced = refusal(
        "a".into(),
        "msg.ack",
        GraphError::conflict(Code::MsgWatchFenced, "stale attempt"),
    );
    let ack_report = link.answered(
        op("msg.ack"),
        "a",
        &serde_json::to_vec(&ack_fenced).unwrap(),
    );
    assert_eq!(code(&ack_report), Code::MsgWatchFenced);
    assert!(link.alive(), "a fenced msg.ack must not tear down the link");
    let answer = refusal(
        "r".into(),
        "msg.wait",
        GraphError::conflict(Code::MsgWatchFenced, "fenced"),
    );
    let report = link.answered(op("msg.wait"), "r", &serde_json::to_vec(&answer).unwrap());
    assert_eq!(code(&report), Code::MsgWatchFenced);
    assert!(!link.alive());
}

#[test]
fn peer_admission_reads_only_the_enrolled_regular_blob_at_the_current_commit() {
    let repo = Repo::new("actor");
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .current_dir(repo.root())
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    let dir = repo.root().join(".mdkg/agents");
    std::fs::create_dir(&dir).unwrap();
    let actor_file = dir.join("lane-a.json");
    let definition = br#"{"schema":"mdkg.agent.v1"}"#;
    std::fs::write(&actor_file, definition).unwrap();
    std::fs::write(dir.join("invalid.json"), b"{").unwrap();
    git(&["add", ".mdkg"]);
    git(&["commit", "-qm", "enroll"]);
    let peer = peer::BoundPeer {
        status: peer::PeerStatus {
            name: "mac".into(),
            graph_id: GRAPH.into(),
            actor: "lane-a".into(),
            mailbox: "lane-a".into(),
            verbs: peer::PEER_V1_MAX_VERBS.map(str::to_owned).to_vec(),
        },
        min_free_bytes: u64::MAX,
    };
    let request = |op: &str, body: Value| {
        serde_json::from_value::<Line>(
            json!({"v":1,"id":"r","graph":GRAPH,"op":op,"body":body,"actor":"lane-a"}),
        )
        .unwrap()
    };
    std::fs::write(&actor_file, b"{").unwrap();
    let mut status = request("coordination.status", json!({}));
    assert_eq!(
        peer.admit(repo.root(), &mut status).unwrap().unwrap().code,
        Code::StoreDiskFull
    );
    assert!(status.read_only);
    assert_eq!(status.body["no_observe"], true);
    let mut pure = request("msg.inbox", json!({"no_mark":true}));
    assert!(peer.admit(repo.root(), &mut pure).unwrap().is_none());
    assert!(pure.read_only);
    let mut send = request("msg.send", json!({}));
    assert_eq!(
        peer.admit(repo.root(), &mut send).unwrap_err().code(),
        Code::StoreDiskFull
    );
    assert!(!repo.root().join(".git/mdkg/coord.sqlite").exists());
    git(&["commit", "-qam", "break enrolled definition"]);
    assert!(peer.admit(repo.root(), &mut status).is_err());
    std::fs::write(dir.join("target.json"), definition).unwrap();
    std::fs::remove_file(actor_file.clone()).unwrap();
    std::os::unix::fs::symlink("target.json", &actor_file).unwrap();
    git(&["add", ".mdkg"]);
    git(&["commit", "-qm", "linked definition"]);
    assert!(peer.admit(repo.root(), &mut status).is_err());
}

#[test]
fn ssh_transport_quotes_remote_args_literally_while_direct_transport_preserves_native_argv() {
    let dir = std::env::temp_dir().join(format!("mdkg-reach-ssh-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let canary = dir.join("pwned");
    let payloads = [
        "/srv/my repo/graph".to_owned(),
        format!("/srv/repo; touch {}", canary.display()),
        format!("/srv/$(touch {})", canary.display()),
        format!("/srv/`touch {}`", canary.display()),
        "/srv/$HOME/graph".to_owned(),
        "/srv/\"quoted\"|cat".to_owned(),
    ];

    for (transport, remote_prefix_len) in [
        (vec!["ssh", "hub", "/usr/local/bin/mdkg"], 2usize),
        (
            vec!["/usr/bin/ssh", "-o", "BatchMode=yes", "hub", "/bin/mdkg"],
            4usize,
        ),
        (
            vec!["tailscale", "ssh", "hub", "/usr/local/bin/mdkg"],
            3usize,
        ),
        (vec!["env", "ssh", "hub", "/usr/local/bin/mdkg"], 3usize),
        (
            vec![
                "/usr/bin/env",
                "-i",
                "-u",
                "SSH_AUTH_SOCK",
                "FOO=bar",
                "/usr/bin/ssh",
                "hub",
                "/usr/local/bin/mdkg",
            ],
            7usize,
        ),
        (
            vec![
                "env",
                "FOO=1",
                "nice",
                "-n",
                "5",
                "timeout",
                "30",
                "ssh",
                "hub",
                "/usr/local/bin/mdkg",
            ],
            9usize,
        ),
        (
            vec![
                "env",
                "--",
                "FOO=1",
                "tailscale",
                "ssh",
                "hub",
                "/usr/local/bin/mdkg",
            ],
            6usize,
        ),
        (
            vec!["env", "-S", "nice -n 5 ssh hub /usr/local/bin/mdkg"],
            2usize,
        ),
        (vec!["env", "-iS", "ssh hub /usr/local/bin/mdkg"], 2usize),
        (
            vec!["env", "--split", "ssh hub /usr/local/bin/mdkg"],
            2usize,
        ),
        (vec!["env", "--split-s=ssh hub /usr/local/bin/mdkg"], 1usize),
        (
            vec![
                "env",
                "-S",
                "FOO=1 timeout 30 tailscale ssh hub /usr/local/bin/mdkg",
            ],
            2usize,
        ),
        (vec!["sudo", "-u", "ops", "ssh", "hub", "/bin/mdkg"], 5usize),
        (vec!["doas", "ssh", "hub", "/bin/mdkg"], 3usize),
        (vec!["sshpass", "-e", "ssh", "hub", "/bin/mdkg"], 4usize),
        (vec!["autossh", "-M", "0", "hub", "/bin/mdkg"], 4usize),
        (vec!["torsocks", "ssh", "hub", "/bin/mdkg"], 3usize),
        (
            vec!["proxychains4", "-q", "ssh", "hub", "/bin/mdkg"],
            4usize,
        ),
        (vec!["dbclient", "hub", "/bin/mdkg"], 2usize),
        (vec!["plink", "hub", "/bin/mdkg"], 2usize),
        (
            vec!["gcloud", "compute", "ssh", "hub", "--", "/bin/mdkg"],
            5usize,
        ),
        (vec!["tsh", "ssh", "hub", "/bin/mdkg"], 3usize),
        (
            vec!["flatpak-spawn", "--host", "ssh", "hub", "/bin/mdkg"],
            4usize,
        ),
    ] {
        let transport: Vec<String> = transport.into_iter().map(str::to_owned).collect();
        for payload in &payloads {
            let route = Route {
                graph_id: GRAPH.into(),
                machine: Some("mac".into()),
                reach: Reach {
                    host: "hub".into(),
                    root: payload.clone(),
                    transport: transport.clone(),
                    timeout_s: None,
                    peer: Some("mac".into()),
                },
            };
            let argv = route.argv();
            assert_eq!(&argv[..transport.len()], transport.as_slice());
            assert_eq!(argv[transport.len()], "'--root'");
            assert_eq!(argv[transport.len() + 1], transport::quote_ssh_arg(payload));
            assert_eq!(argv[transport.len() + 2], "'serve'");
            assert_eq!(argv[transport.len() + 3], "'--stdio'");
            assert_eq!(argv[transport.len() + 4], "'--peer'");
            assert_eq!(argv[transport.len() + 5], "'mac'");

            // Simulate OpenSSH joining remote command words with spaces and
            // passing the result to the remote login shell. Replace the remote
            // program word with a shell function that records each received
            // positional argument verbatim (NUL-separated).
            let mut remote_words = vec!["record".to_owned()];
            remote_words.extend_from_slice(&argv[remote_prefix_len + 1..]);
            let joined_cmd = remote_words.join(" ");
            let script = format!("record() {{ printf '%s\\0' \"$@\"; }}; {joined_cmd}");
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(out.status.success(), "{payload}: {out:?}");
            let mut received: Vec<String> = out
                .stdout
                .split(|b| *b == 0)
                .map(|s| String::from_utf8(s.to_vec()).unwrap())
                .collect();
            assert_eq!(received.pop().as_deref(), Some(""));
            assert_eq!(
                received,
                [
                    "--root",
                    payload.as_str(),
                    "serve",
                    "--stdio",
                    "--peer",
                    "mac"
                ],
                "remote shell altered argv for {payload:?}"
            );
            assert!(
                !canary.exists(),
                "shell injection executed for payload {payload:?}"
            );
        }
    }

    // Direct local transports (even under `env FOO=1` or safe `env -S`) pass native argv without shell single quotes.
    for transport in [
        vec!["/usr/local/bin/mdkg".to_owned()],
        vec![
            "env".to_owned(),
            "FOO=1".to_owned(),
            "/usr/local/bin/mdkg".to_owned(),
        ],
        vec![
            "env".to_owned(),
            "-S".to_owned(),
            "FOO=1 /usr/local/bin/mdkg".to_owned(),
        ],
    ] {
        let direct = Route {
            graph_id: GRAPH.into(),
            machine: Some("standin".into()),
            reach: Reach {
                host: "hub".into(),
                root: "/srv/my repo; id".into(),
                transport: transport.clone(),
                timeout_s: None,
                peer: Some("mac".into()),
            },
        };
        let mut expected = transport;
        expected.extend(
            [
                "--root",
                "/srv/my repo; id",
                "serve",
                "--stdio",
                "--peer",
                "mac",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        assert_eq!(direct.argv(), expected);
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn host_root_with_control_chars_or_empty_is_refused_everywhere() {
    let repo = Repo::new("bad-root");
    let canary = repo.root().join("transport-ran");
    let probe_script = format!("touch '{}'; exit 0", canary.display());
    for bad in [
        "",
        "   ",
        "/srv/a\0b",
        "/srv/a\nid",
        "/srv/a\rid",
        "/srv/a\r\nid",
        "/srv/a\tb",
        "/srv/a\x1bb",
        "/srv/user's repo",
        r"/srv/foo\'; id; echo \'",
        r"/srv/a\b",
    ] {
        // 1. route() refuses bad root in config.local.json with ConfigInvalid.
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": bad, "transport": ["ssh", "hub", "/bin/mdkg"]}}
        }));
        let err = route(repo.root()).expect_err("bad root in route()");
        assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{bad:?}");

        // 2. Link::open() refuses bad root before spawning anything.
        let r = Route {
            graph_id: GRAPH.into(),
            machine: Some("mac".into()),
            reach: Reach {
                host: "hub".into(),
                root: bad.into(),
                transport: vec!["/bin/sh".into(), "-c".into(), probe_script.clone()],
                timeout_s: None,
                peer: None,
            },
        };
        let err = Link::open(&r).expect_err("bad root in Link::open()");
        assert_eq!(err.diagnostic.code, Code::UsageInvalidArguments, "{bad:?}");

        // 3. machine.join refuses bad host_root before probing transport or writing config.
        std::fs::remove_file(repo.local()).ok();
        let call = crate::Kernel::new(crate::Options::default())
            .at(repo.root(), crate::OpenOptions::default())
            .unwrap()
            .call_as(crate::Caller::this_process(), Some("peer-host".into()))
            .unwrap();
        let req = JoinRequest {
            graph_id: GRAPH.into(),
            machine: "mac".into(),
            host: "hub".into(),
            host_root: bad.into(),
            peer: None,
            transport: vec!["/bin/sh".into(), "-c".into(), probe_script.clone()],
        };
        let report = join_op(&call, &req);
        assert!(report.failure.is_some(), "{bad:?}");
        assert_eq!(
            report.diagnostics[0].code,
            Code::UsageInvalidArguments,
            "{bad:?}"
        );
        assert!(!repo.local().exists(), "bad join wrote config for {bad:?}");
        assert!(!canary.exists(), "transport spawned for bad root {bad:?}");
    }
}

#[test]
fn ambiguous_or_quoted_env_split_string_transports_fail_closed() {
    let repo = Repo::new("bad-env-s");
    for bad_transport in [
        vec!["env", "-S"],
        vec!["env", "-S", ""],
        vec!["env", "-S", "'ssh' hub /bin/mdkg"],
        vec!["env", "-S", "\"ssh\" hub /bin/mdkg"],
        vec!["env", "-S", r"s\sh hub /bin/mdkg"],
        vec!["env", "-S", "$SSH hub /bin/mdkg"],
        vec!["env", "--split-string='ssh' hub /bin/mdkg"],
        vec!["env", "-S", "nice\nssh hub /bin/mdkg"],
    ] {
        let transport: Vec<String> = bad_transport.into_iter().map(str::to_owned).collect();
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": "/g", "transport": transport}}
        }));
        let err = route(repo.root()).expect_err("bad env -S in route()");
        assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{transport:?}");

        let r = Route {
            graph_id: GRAPH.into(),
            machine: Some("mac".into()),
            reach: Reach {
                host: "hub".into(),
                root: "/g".into(),
                transport: transport.clone(),
                timeout_s: None,
                peer: None,
            },
        };
        let err = Link::open(&r).expect_err("bad env -S in Link::open()");
        assert_eq!(
            err.diagnostic.code,
            Code::UsageInvalidArguments,
            "{transport:?}"
        );

        std::fs::remove_file(repo.local()).ok();
        let call = crate::Kernel::new(crate::Options::default())
            .at(repo.root(), crate::OpenOptions::default())
            .unwrap()
            .call_as(crate::Caller::this_process(), Some("peer-host".into()))
            .unwrap();
        let req = JoinRequest {
            graph_id: GRAPH.into(),
            machine: "mac".into(),
            host: "hub".into(),
            host_root: "/g".into(),
            peer: None,
            transport: transport.clone(),
        };
        let report = join_op(&call, &req);
        assert!(report.failure.is_some(), "{transport:?}");
        assert_eq!(
            report.diagnostics[0].code,
            Code::UsageInvalidArguments,
            "{transport:?}"
        );
    }
}

#[test]
fn unknown_transport_with_non_plain_root_and_tilde_ssh_root_fail_closed() {
    let repo = Repo::new("unknown-and-tilde");
    // 1. Unknown transport (e.g. custom SSH wrapper or non-ssh tailscale subcommand)
    // fails closed whenever host_root contains spaces or shell metacharacters.
    for unknown_transport in [
        vec!["/usr/local/bin/my-ssh", "hub", "/bin/mdkg"],
        vec!["tailscale", "status", "ssh", "hub", "/bin/mdkg"],
        vec!["mdkg-ssh-wrap", "hub", "/bin/mdkg"],
        vec!["/usr/local/bin/mdkg-ssh-wrap", "hub", "/bin/mdkg"],
    ] {
        let transport: Vec<String> = unknown_transport.into_iter().map(str::to_owned).collect();
        for unsafe_root in ["/srv/my repo", "/srv/repo; id", "/srv/$(whoami)"] {
            repo.write_local(&json!({
                "machine": {"id": "mac"},
                "reach": {GRAPH: {"host": "hub", "root": unsafe_root, "transport": transport}}
            }));
            let err = route(repo.root()).expect_err("unknown transport + non-plain root");
            assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{unsafe_root}");

            let r = Route {
                graph_id: GRAPH.into(),
                machine: Some("mac".into()),
                reach: Reach {
                    host: "hub".into(),
                    root: unsafe_root.into(),
                    transport: transport.clone(),
                    timeout_s: None,
                    peer: None,
                },
            };
            let err = Link::open(&r).expect_err("Link::open unknown transport");
            assert_eq!(err.diagnostic.code, Code::UsageInvalidArguments);

            std::fs::remove_file(repo.local()).ok();
            let call = crate::Kernel::new(crate::Options::default())
                .at(repo.root(), crate::OpenOptions::default())
                .unwrap()
                .call_as(crate::Caller::this_process(), Some("peer-host".into()))
                .unwrap();
            let req = JoinRequest {
                graph_id: GRAPH.into(),
                machine: "mac".into(),
                host: "hub".into(),
                host_root: unsafe_root.into(),
                peer: None,
                transport: transport.clone(),
            };
            let report = join_op(&call, &req);
            assert!(report.failure.is_some(), "{transport:?} {unsafe_root}");
            assert_eq!(
                report.diagnostics[0].code,
                Code::UsageInvalidArguments,
                "{transport:?} {unsafe_root}"
            );
            assert!(
                !repo.local().exists(),
                "refused join must not write config for {transport:?} {unsafe_root}"
            );
        }
        // Strictly shell-plain root still works for unknown/local wrappers.
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": "/srv/plain-graph", "transport": transport}}
        }));
        assert!(route(repo.root()).unwrap().is_some());
    }

    // Direct exact mdkg binaries still receive native argv with spaces in root.
    for direct_bin in ["/usr/local/bin/mdkg", "mdkg"] {
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": "/srv/my repo", "transport": [direct_bin]}}
        }));
        let routed = route(repo.root()).unwrap().expect("direct mdkg route");
        assert_eq!(
            routed.argv(),
            [direct_bin, "--root", "/srv/my repo", "serve", "--stdio"]
        );
    }

    // 2. Tilde-prefixed host_root on SSH routes is refused with an actionable message.
    for tilde_root in ["~", "~/graph", "~/work/mdkg"] {
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": tilde_root, "transport": ["ssh", "hub", "/bin/mdkg"]}}
        }));
        let err = route(repo.root()).expect_err("tilde root on SSH");
        assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{tilde_root}");
        assert!(
            err.diagnostic.message.contains("absolute remote path"),
            "{}",
            err.diagnostic.message
        );
    }
}

/// One frame rule both ways: at most `max` bytes, then a `\n` that isn't
/// counted. A request just over it is refused and the next read intact; a
/// last request with no `\n` is still a line.
#[test]
fn a_request_line_is_at_most_max_bytes_before_its_newline() {
    use std::io::Cursor;
    let read = |input: &mut Cursor<Vec<u8>>| {
        let mut line = Vec::new();
        let frame = read_line(input, &mut line, 64).unwrap();
        (frame, line)
    };
    for (len, want) in [(63, Frame::Line), (64, Frame::Line), (65, Frame::TooLong)] {
        let mut bytes = vec![b'a'; len];
        bytes.extend_from_slice(b"\nnext\n");
        let mut input = Cursor::new(bytes);
        let (frame, line) = read(&mut input);
        assert_eq!(frame, want, "{len}");
        if want == Frame::Line {
            assert_eq!(line.len(), len + 1, "{len}: the line and its newline");
        } else {
            assert!(line.is_empty(), "{len}: nothing of it is kept");
        }
        assert_eq!(read(&mut input), (Frame::Line, b"next\n".to_vec()), "{len}");
        assert_eq!(read(&mut input).0, Frame::End, "{len}");
    }
    let mut input = Cursor::new(vec![b'a'; 64]);
    assert_eq!(read(&mut input), (Frame::Line, vec![b'a'; 64]));
    let mut input = Cursor::new(vec![b'a'; 65]);
    assert_eq!(read(&mut input).0, Frame::TooLong);
    assert_eq!(read(&mut input).0, Frame::End);
}

/// A line with no newline is read to its end, all of it, and none of it
/// is kept: the skip reads through the reader's own buffer.
#[test]
fn an_unterminated_flood_is_skipped_without_being_held() {
    struct Counted(
        std::io::Cursor<Vec<u8>>,
        std::rc::Rc<std::cell::Cell<usize>>,
    );
    impl std::io::Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1.set(self.1.get() + n);
            Ok(n)
        }
    }
    let consumed = std::rc::Rc::new(std::cell::Cell::new(0));
    let flood = 1 << 20;
    let mut input = std::io::BufReader::new(Counted(
        std::io::Cursor::new(vec![b'a'; flood]),
        consumed.clone(),
    ));
    let mut line = Vec::new();
    assert_eq!(
        read_line(&mut input, &mut line, 64).unwrap(),
        Frame::TooLong
    );
    assert_eq!(line.capacity(), 0, "the line's bytes are let go");
    assert_eq!(consumed.get(), flood, "the whole flood is consumed");
    assert_eq!(read_line(&mut input, &mut line, 64).unwrap(), Frame::End);
}

/// A reply of up to `max` bytes and its newline is an answer; one longer,
/// or cut off by the end, ends the link.
#[test]
fn a_reply_of_exactly_max_bytes_is_answered_and_one_more_is_cut_off() {
    for (bytes, answered) in [
        ([vec![b'a'; 63], b"\n".to_vec()].concat(), true),
        ([vec![b'a'; 64], b"\n".to_vec()].concat(), true),
        ([vec![b'a'; 65], b"\n".to_vec()].concat(), false),
        (vec![b'a'; 64], false),
    ] {
        let len = bytes.len();
        let mut reader = std::io::Cursor::new(bytes.clone());
        match reply_event(&mut reader, 64) {
            Event::Answer(line) => {
                assert!(answered, "{len}");
                assert_eq!(line, bytes);
            }
            Event::Ended(why) => {
                assert!(!answered, "{len}: {why}");
                assert!(why.contains("cut off"), "{why}");
            }
            other => panic!("{other:?}"),
        }
    }
}

/// A request over the frame limit is never sent: the call is a usage
/// refusal with a definite outcome, and the link stays up.
#[test]
fn a_request_over_the_line_limit_is_refused_unsent() {
    let dir = std::env::temp_dir().join(format!("mdkg-reach-large-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let (seen, done) = (dir.join("seen"), dir.join("done"));
    let mut link = Link::open(&shell(&format!(
        "cat > '{}'; touch '{}'",
        seen.display(),
        done.display()
    )))
    .unwrap();
    link.max_line = 64;
    let report = link.call(
        op("msg.send"),
        json!({"to": "hub-root", "kind": "note", "text": "x".repeat(64)}),
        &as_lane(),
    );
    assert_eq!(report.failure, Some(ErrorKind::Usage), "{report:?}");
    assert_eq!(code(&report), Code::ApiTooLarge);
    assert_eq!(ErrorKind::Usage.exit_code(), 1);
    assert!(report.data.is_none(), "no outcome: nothing was sent");
    assert!(link.alive(), "the link is still up");
    drop(link);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while !done.exists() {
        assert!(
            std::time::Instant::now() < until,
            "the transport never ended"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(std::fs::read(&seen).unwrap(), b"", "no byte was sent");
    std::fs::remove_dir_all(&dir).ok();
}
