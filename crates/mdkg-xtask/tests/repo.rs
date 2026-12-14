//! The checkout's own settings the runner depends on.

use std::path::{Path, PathBuf};

fn scratch(name: &str) -> Scratch {
    let root = std::env::temp_dir().join(format!("mdkg-{name}-{}", std::process::id()));
    std::fs::create_dir(&root).expect("create a scratch directory");
    Scratch(root)
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "macos")]
mod nextest_grace {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::path::Path;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant, SystemTime};
    use std::{fs, io};

    use mdkg_api::host::{LockError, LockSpec, TestLock, started, take_machine_test_lock};
    use mdkg_session::seam::classify::Table;
    use rustix::io::Errno;
    use rustix::process::{
        Pid, Signal, getpgrp, getpid, getppid, getpriority_pgrp, kill_process_group,
        test_kill_process_group,
    };
    use serde::{Deserialize, Serialize};
    use toml_edit::{DocumentMut, value};

    const HUNG_TEST: &str = "nextest_grace::hung_with_term_ignoring_descendant";
    const OUTER_TEST: &str = "nextest_grace::nextest_kills_term_ignoring_descendants";
    const RUNNER_TEST: &str = "nextest_grace::guarded_nextest_runner";
    const STALLED_TEST: &str = "nextest_grace::bounded_wait_reaps_a_stalled_command";
    const RUN_SCRATCH: &str = "nextest-grace";
    const FIXTURE_DIR: &str = "MDKG_NEXTEST_GRACE_FIXTURE_DIR";
    const HOLD_LOCK: &str = "MDKG_NEXTEST_GRACE_HOLD_LOCK";
    const OWNER: &str = "MDKG_NEXTEST_GRACE_OWNER";
    const GRACE_DEADLINE: Duration = Duration::from_secs(35);
    const CLEANUP: Duration = Duration::from_secs(4);
    // The observation ends before either fallback can release the same inode.
    // The earliest either fallback can start is after the nested run starts.
    const LEADER_FALLBACK: Duration = Duration::from_secs(45);
    const WITNESS_FALLBACK: Duration = Duration::from_secs(50);

    #[derive(Deserialize, Serialize)]
    struct Owner {
        pid: u32,
        start: String,
        deadline: SystemTime,
    }

    impl Owner {
        fn current() -> Self {
            let pid = std::process::id();
            let deadline = SystemTime::now() + GRACE_DEADLINE;
            let start = started(pid)
                .expect("read fixture owner identity")
                .expect("fixture owner exists");
            Self {
                pid,
                start,
                deadline,
            }
        }

        fn read() -> Self {
            serde_json::from_str(&std::env::var(OWNER).expect("fixture owner lease"))
                .expect("decode fixture owner lease")
        }

        fn present(&self) -> io::Result<bool> {
            Ok(started(self.pid)?.as_ref() == Some(&self.start))
        }

        fn active(&self) -> io::Result<bool> {
            Ok(SystemTime::now() < self.deadline && self.present()?)
        }

        fn parent(&self) -> bool {
            getppid().is_some_and(|pid| pid.as_raw_nonzero().get() as u32 == self.pid)
        }

        fn remaining(&self) -> Duration {
            self.deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default()
                .min(GRACE_DEADLINE)
        }
    }

    #[test]
    #[ignore = "runs a deliberate timeout under nextest"]
    fn hung_with_term_ignoring_descendant() {
        let dir = std::env::var_os(FIXTURE_DIR).expect("run the nextest grace regression");
        let dir = Path::new(&dir);
        let owner = Owner::read();
        if !owner.active().expect("check fixture owner") {
            return;
        }
        if let Ok(seconds) = std::env::var(HOLD_LOCK) {
            let fallback = Duration::from_secs(seconds.parse().expect("witness fallback seconds"));
            let deadline = Instant::now() + fallback;
            let Some(_lock) = take_lock(&dir.join("held"), Duration::from_millis(10))
                .expect("take the descendant lock")
            else {
                panic!("descendant lock already held");
            };
            if !owner
                .active()
                .expect("check fixture owner before acknowledgement")
            {
                return;
            }
            fs::write(dir.join("ack"), "held\n").expect("acknowledge the lock");
            let stopped = wait_until(deadline, || {
                Ok(
                    (!owner.active()? || dir.join("stop").try_exists()? || !dir.try_exists()?)
                        .then_some(()),
                )
            });
            // Record a self-release before returning and closing the inherited fd.
            if dir
                .try_exists()
                .expect("check the witness scratch directory")
            {
                fs::write(dir.join("released"), "")
                    .expect("record release before closing the lock");
            }
            stopped.expect("witness reached its fallback deadline");
            return;
        }
        let deadline = Instant::now() + LEADER_FALLBACK;
        fs::write(dir.join("launched"), "witness requested\n").expect("record witness launch");
        let status = run_bounded(&mut witness_command(dir, &owner), deadline, false, || {
            owner.active()
        })
        .expect("wait for the TERM-ignoring descendant");
        panic!("descendant exited before nextest killed the leader: {status}");
    }

    fn fixture_command(test: &str) -> Command {
        let mut command =
            Command::new(std::env::current_exe().expect("locate the fixture executable"));
        command
            .args(["--ignored", "--exact", test])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn witness_command(dir: &Path, owner: &Owner) -> Command {
        // The ignored TERM disposition survives the exec into the witness.
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"trap '' TERM; exec "$1" --ignored --exact "$2""#,
                "nextest-grace-descendant",
            ])
            .arg(std::env::current_exe().expect("locate the fixture executable"))
            .arg(HUNG_TEST)
            .env(FIXTURE_DIR, dir)
            .env(HOLD_LOCK, WITNESS_FALLBACK.as_secs().to_string())
            .env(
                OWNER,
                serde_json::to_string(owner).expect("encode fixture owner lease"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn wait_until<T>(
        deadline: Instant,
        mut poll: impl FnMut() -> io::Result<Option<T>>,
    ) -> io::Result<T> {
        while Instant::now() < deadline {
            if let Some(value) = poll()? {
                return Ok(value);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(io::ErrorKind::TimedOut.into())
    }

    fn run_bounded(
        command: &mut Command,
        deadline: Instant,
        own_group: bool,
        active: impl Fn() -> io::Result<bool>,
    ) -> io::Result<ExitStatus> {
        check_active(&active)?;
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut child = ChildRun::spawn(command, own_group)?;
        let status = wait_until(deadline, || {
            check_active(&active)?;
            child.poll()
        });
        match status {
            Ok(status) if Instant::now() < deadline => Ok(status),
            Ok(_) => Err(io::ErrorKind::TimedOut.into()),
            Err(error) => {
                child.stop()?;
                Err(error)
            }
        }
    }

    fn check_active(active: impl Fn() -> io::Result<bool>) -> io::Result<()> {
        if active()? {
            Ok(())
        } else {
            Err(io::ErrorKind::Interrupted.into())
        }
    }

    fn kill_group(group: Pid) -> io::Result<()> {
        group_signal_result(group, kill_process_group(group, Signal::KILL)).map(|_| ())
    }

    struct ChildRun {
        child: Child,
        own_group: bool,
        reaped: bool,
    }

    impl ChildRun {
        fn spawn(command: &mut Command, own_group: bool) -> io::Result<Self> {
            if own_group {
                command.process_group(0);
            }
            Ok(Self {
                child: command.spawn()?,
                own_group,
                reaped: false,
            })
        }

        fn poll(&mut self) -> io::Result<Option<ExitStatus>> {
            let status = self.child.try_wait()?;
            self.reaped = status.is_some();
            Ok(status)
        }

        fn signal(&mut self) -> io::Result<()> {
            // The unreaped child still owns the PID used for group cleanup.
            if self.own_group {
                kill_group(Pid::from_child(&self.child))
            } else {
                self.child.kill()
            }
        }

        fn stop(&mut self) -> io::Result<()> {
            if !self.reaped {
                let killed = self.signal();
                let reaped = wait_until(Instant::now() + Duration::from_secs(2), || self.poll());
                killed?;
                reaped?;
            }
            Ok(())
        }
    }

    impl Drop for ChildRun {
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }

    #[test]
    #[ignore = "runs focused nested nextest cases with macOS lockf"]
    fn nextest_kills_term_ignoring_descendants() {
        let top = mdkg_xtask::checkout().expect("find the checkout under test");
        let tracked = fs::read_to_string(top.join(".config/nextest.toml"))
            .expect("read the tracked nextest settings");
        for terminate_after in [3, 6] {
            assert!(
                descendant_lock_is_free(&top, &tracked, terminate_after, false),
                "at {terminate_after} periods the descendant survived the timeout"
            );
            assert!(
                !descendant_lock_is_free(&top, &tracked, terminate_after, true),
                "at {terminate_after} periods the 10s grace control must leave a survivor"
            );
        }
    }

    #[test]
    #[ignore = "exercises the timeout cleanup of an isolated process group"]
    fn bounded_wait_reaps_a_stalled_command() {
        let dir = super::scratch("nextest-stalled-command");
        let lock = dir.0.join("held");
        fs::File::create(&lock).expect("create the witness lock file");
        let deadline = Instant::now() + Duration::from_secs(3);
        let owner = Owner::current();
        let stalled = run_bounded(&mut witness_command(&dir.0, &owner), deadline, true, || {
            owner.active()
        })
        .expect_err("the witness never exits within the command deadline");
        assert_eq!(stalled.kind(), io::ErrorKind::TimedOut);
        assert!(
            dir.0.join("ack").is_file(),
            "the stalled witness held the lock"
        );
        assert!(
            take_lock(&lock, CLEANUP)
                .expect("probe after cleanup")
                .is_some()
        );
    }

    #[test]
    #[ignore = "exercises a probe after the witness has released its lock"]
    fn released_witness_cannot_pass() {
        let dir = super::scratch("nextest-late-probe");
        let file = fs::File::create(dir.0.join("held")).expect("create the witness lock file");
        let deadline = Instant::now() + Duration::from_secs(5);
        let owner = Owner::current();
        let status = run_bounded(
            witness_command(&dir.0, &owner).env(HOLD_LOCK, "0"),
            deadline,
            true,
            || owner.active(),
        )
        .expect("the witness reaches its fallback");
        assert_eq!(status.code(), Some(101));
        let late =
            observe_lock(&dir.0, &file, deadline).expect_err("self-release cannot prove SIGKILL");
        assert_eq!(
            late.to_string(),
            "the descendant released the lock on its own"
        );
    }

    #[test]
    #[ignore = "private nextest runner entry"]
    fn guarded_nextest_runner() {
        struct CancelGroup(Pid);
        impl Drop for CancelGroup {
            fn drop(&mut self) {
                let _ = kill_group(self.0);
            }
        }

        let owner = Owner::read();
        let group = getpgrp();
        assert_eq!(group, getpid(), "cleanup must target our private group");
        let cancel = CancelGroup(group);
        // Derive exactly the scratch path made by the observer. The cleanup
        // must not take a directory to delete from a separate env value.
        let dir = std::env::temp_dir().join(format!("mdkg-{RUN_SCRATCH}-{}", owner.pid));
        if !owner.parent() {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        fs::write(dir.join("runner.group"), std::process::id().to_string())
            .expect("record the runner group");
        let deadline = Instant::now() + owner.remaining();
        let status = run_bounded(&mut nextest_command(&dir), deadline, false, || {
            Ok(owner.parent())
        });
        if let Ok(status) = status
            && owner.parent()
        {
            // Forward nextest's status to the still-running observer.
            std::process::exit(status.code().unwrap_or(1));
        }
        let _ = fs::write(dir.join("stop"), "");
        if !owner.parent() {
            // The observer's Scratch cannot run on SIGKILL. The witness
            // checks the same lease, including when nextest put it in a
            // separate group. Let it close the lock before removing it.
            let _ = take_lock(&dir.join("held"), CLEANUP);
            let _ = fs::remove_dir_all(&dir);
        }
        drop(cancel); // Also kills any builds still in our group.
    }

    #[test]
    #[ignore = "cancels a disposable fixture while Cargo waits on a private build lock"]
    fn cancelling_a_blocked_run_leaves_no_fixture_processes() {
        let scratch = super::scratch("nextest-cancel");
        let target = scratch.0.join("target");
        let debug = target.join("debug");
        fs::create_dir_all(&debug).expect("create a private Cargo target directory");
        let path = debug.join(".cargo-lock");
        fs::File::create(&path).expect("create Cargo's build lock file");
        let build_lock = take_lock(&path, CLEANUP)
            .expect("take Cargo's build lock")
            .expect("private build lock is free");

        let started = Instant::now();
        let mut outer = ChildRun::spawn(
            fixture_command(OUTER_TEST)
                .env("TMPDIR", &scratch.0)
                .env("CARGO_TARGET_DIR", target),
            true,
        )
        .expect("start an isolated outer test");
        let run = scratch
            .0
            .join(format!("mdkg-{RUN_SCRATCH}-{}", outer.child.id()));
        let group = wait_until(started + Duration::from_secs(10), || {
            let Ok(log) = fs::read_to_string(run.join("nextest.stderr")) else {
                return Ok(None);
            };
            if !log.contains("Blocking waiting for file lock") {
                return Ok(None);
            }
            let group = fs::read_to_string(run.join("runner.group"))?;
            Ok(Some(
                group
                    .parse::<i32>()
                    .ok()
                    .and_then(Pid::from_raw)
                    .expect("runner group PID"),
            ))
        })
        .expect("observe nested Cargo waiting on the build lock");
        // This open descriptor retains the evidence even after cancellation
        // removes the scratch directory.
        let mut launches =
            fs::File::open(run.join("launched")).expect("open the witness launch marker");
        outer.stop().expect("SIGKILL and reap the outer test");
        wait_for_cancelled_group(group)
            .expect("runner group exits while the build lock is still held");

        let release = started + GRACE_DEADLINE + Duration::from_secs(1);
        wait_until(release + CLEANUP, || {
            Ok((Instant::now() >= release).then_some(()))
        })
        .expect("reach the review's late build-lock release");
        drop(build_lock);
        assert_eq!(
            group_gone(group).expect("inspect the owned group after release"),
            Some(())
        );
        let mut marker = String::new();
        launches
            .read_to_string(&mut marker)
            .expect("read the witness launch marker");
        assert!(marker.is_empty(), "a witness launched: {marker}");
        assert!(
            !run.exists(),
            "the guardian removed the cancelled run's scratch directory"
        );
    }

    #[test]
    #[ignore = "kills the owner of a running, separately grouped lock witness"]
    fn cancelling_a_live_witness_releases_its_lock() {
        let scratch = super::scratch("nextest-cancel-witness");
        let mut outer = ChildRun::spawn(
            fixture_command(STALLED_TEST).env("TMPDIR", &scratch.0),
            true,
        )
        .expect("start a disposable witness owner");
        let run = scratch
            .0
            .join(format!("mdkg-nextest-stalled-command-{}", outer.child.id()));
        let lock = run.join("held");
        let witness = wait_until(Instant::now() + Duration::from_secs(2), || {
            if !run.join("ack").try_exists()? {
                return Ok(None);
            }
            let header = fs::read_to_string(&lock)?;
            Ok(header
                .lines()
                .find_map(|line| line.strip_prefix("pid="))
                .and_then(|pid| pid.parse().ok())
                .and_then(Pid::from_raw))
        })
        .expect("identify the live lock witness");
        assert!(outer.poll().expect("check the disposable owner").is_none());
        assert_eq!(
            group_gone(witness).expect("check the live witness group"),
            None
        );
        outer.stop().expect("SIGKILL and reap the witness owner");
        wait_for_cancelled_group(witness).expect("the detached witness exits on owner death");
        assert!(
            take_lock(&lock, CLEANUP)
                .expect("probe after cancellation")
                .is_some()
        );
    }

    fn wait_for_cancelled_group(group: Pid) -> io::Result<()> {
        // Darwin's PRIO_PGRP lookup includes zombies and needs no signal
        // permission. ESRCH means the reaper has finished with this group.
        let wait = wait_until(Instant::now() + CLEANUP, || {
            match getpriority_pgrp(Some(group)) {
                Ok(_) => Ok(None),
                Err(Errno::SRCH) => Ok(Some(())),
                Err(error) => Err(error.into()),
            }
        });
        match wait {
            Err(timeout) if timeout.kind() == io::ErrorKind::TimedOut => {
                group_gone(group)?.ok_or(timeout)
            }
            result => result,
        }
    }

    fn group_gone(group: Pid) -> io::Result<Option<()>> {
        group_signal_result(group, test_kill_process_group(group))
    }

    fn group_signal_result(group: Pid, result: rustix::io::Result<()>) -> io::Result<Option<()>> {
        match result {
            Ok(()) => Ok(None),
            Err(Errno::SRCH) => Ok(Some(())),
            Err(Errno::PERM) if only_zombies_or_reaped(group) => Ok(Some(())),
            Err(error) => Err(error.into()),
        }
    }

    fn only_zombies_or_reaped(group: Pid) -> bool {
        // Darwin can return EPERM for an unreaped group. Require at least one
        // member and no live ones. group_runs counts unreadable members as
        // running, including other users' processes.
        let pgid = group.as_raw_nonzero().get() as u32;
        if let Ok(table) = Table::read()
            && table.rows().any(|(_, row)| row.group == pgid)
        {
            return !table.group_runs(pgid, None);
        }
        // The last zombie may have been reaped during the table read.
        // An empty or unavailable snapshot alone never excuses EPERM.
        test_kill_process_group(group) == Err(Errno::SRCH)
    }

    fn zombie_member(pgid: i32) -> Child {
        use rustix::process::{WaitId, WaitIdOptions, waitid};

        let child = Command::new("/usr/bin/true")
            .process_group(pgid)
            .spawn()
            .expect("spawn the short-lived group member");
        waitid(
            WaitId::Pid(Pid::from_child(&child)),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )
        .expect("wait for exit without reaping the group member");
        child
    }

    #[test]
    fn eperm_for_a_zombie_group_counts_as_gone() {
        let mut child = zombie_member(0);
        let group = Pid::from_child(&child);
        let observed = group_gone(group);
        let killed = kill_group(group);
        child.wait().unwrap();
        assert_eq!(observed.unwrap(), Some(()));
        killed.unwrap();
    }

    #[test]
    fn eperm_for_a_live_group_stays_an_error() {
        // Our group has both a live member and a zombie. Supply the errno a
        // foreign group would return, without signalling anyone else's group.
        let group = getpgrp();
        let mut child = zombie_member(group.as_raw_nonzero().get());
        let observed = group_signal_result(group, Err(Errno::PERM));
        child.wait().unwrap();
        assert_eq!(
            observed.unwrap_err().raw_os_error(),
            Some(Errno::PERM.raw_os_error())
        );
    }

    fn shortened_config(tracked: &str, terminate_after: i64, restore_grace: bool) -> DocumentMut {
        let mut config = tracked.parse::<DocumentMut>().expect("parse nextest TOML");
        let profile = config["profile"]["default"]
            .as_table_mut()
            .expect("default nextest profile");
        profile.remove("junit");
        let timeout = if terminate_after == 3 {
            &mut profile["slow-timeout"]
        } else {
            let timeout_override = profile["overrides"]
                .as_array_of_tables_mut()
                .expect("default profile overrides")
                .iter_mut()
                .find(|entry| entry.contains_key("slow-timeout"))
                .expect("extended slow-timeout override");
            timeout_override["filter"] = value(format!("test(={HUNG_TEST})"));
            &mut timeout_override["slow-timeout"]
        };
        let timeout = timeout
            .as_inline_table_mut()
            .expect("slow-timeout settings");
        assert_eq!(timeout["period"].as_str(), Some("60s"));
        assert_eq!(
            timeout["terminate-after"].as_integer(),
            Some(terminate_after)
        );
        timeout.insert("period", "1s".into());
        if restore_grace {
            timeout.insert("grace-period", "10s".into());
        }
        config
    }

    fn descendant_lock_is_free(
        top: &Path,
        tracked: &str,
        terminate_after: i64,
        restore_grace: bool,
    ) -> bool {
        let dir = super::scratch(RUN_SCRATCH);
        let config = dir.0.join("nextest.toml");
        fs::write(
            &config,
            shortened_config(tracked, terminate_after, restore_grace).to_string(),
        )
        .expect("write the scratch nextest settings");
        let lock = dir.0.join("held");
        let file = fs::File::create(&lock).expect("create the witness lock file");
        fs::write(dir.0.join("launched"), "").expect("create the witness launch marker");
        let owner = Owner::current();
        let mut command = fixture_command(RUNNER_TEST);
        command
            .env(
                OWNER,
                serde_json::to_string(&owner).expect("encode runner owner"),
            )
            .current_dir(top);

        let deadline = Instant::now() + owner.remaining();
        let observed =
            run_bounded(&mut command, deadline + CLEANUP, true, || Ok(true)).and_then(|status| {
                if status.signal().is_some() && Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let stderr = fs::read_to_string(dir.0.join("nextest.stderr"))?;
                let timed_out = stderr.lines().any(|line| {
                    line.split_whitespace().next() == Some("TIMEOUT")
                        && line.split_whitespace().last() == Some(HUNG_TEST)
                });
                if status.code() != Some(100) || !timed_out {
                    return Err(io::Error::other(format!(
                        "expected a nextest timeout ({status}): {stderr}"
                    )));
                }
                observe_lock(&dir.0, &file, deadline)
            });
        // The separate nextest test group also checks the owner's identity
        // and deadline. Wake it early on the expected 10s-grace path.
        fs::write(dir.0.join("stop"), "").expect("request witness shutdown");
        assert!(
            take_lock(&lock, CLEANUP)
                .expect("probe after witness shutdown")
                .is_some(),
            "witness did not drain"
        );
        observed.expect("observe the witness before its fallback")
    }

    fn nextest_command(dir: &Path) -> Command {
        let mut command = Command::new(env!("CARGO"));
        command
            .args([
                "nextest",
                "run",
                "--locked",
                "--offline",
                "-p",
                "mdkg-xtask",
                "--test",
                "repo",
                "--profile",
                "default",
                "--user-config-file",
                "none",
                "--config-file",
            ])
            .arg(dir.join("nextest.toml"))
            .args([
                "--run-ignored",
                "only",
                "--ignore-default-filter",
                "--test-threads",
                "4",
                "--retries",
                "0",
                "--color",
                "never",
                "--status-level",
                "fail",
                "--final-status-level",
                "none",
                "-E",
            ])
            .arg(format!("test(={HUNG_TEST})"))
            .env(FIXTURE_DIR, dir)
            .env_remove(HOLD_LOCK)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(
                fs::File::create(dir.join("nextest.stderr"))
                    .expect("create the nextest status log"),
            );
        command
    }

    fn observe_lock(dir: &Path, original: &fs::File, deadline: Instant) -> io::Result<bool> {
        let lock = dir.join("held");
        let free = take_lock(&lock, Duration::from_millis(10))?.is_some();
        if dir.join("released").try_exists()? {
            return Err(io::Error::other(
                "the descendant released the lock on its own",
            ));
        }
        if fs::read_to_string(dir.join("ack"))? != "held\n" {
            return Err(io::Error::other(
                "the descendant never acknowledged its lock",
            ));
        }
        let original = original.metadata()?;
        let probed = fs::metadata(lock)?;
        if (original.dev(), original.ino()) != (probed.dev(), probed.ino()) {
            return Err(io::Error::other("the lock inode changed"));
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(free)
    }

    fn take_lock(path: &Path, wait: Duration) -> io::Result<Option<TestLock>> {
        let spec = LockSpec {
            path: path.to_owned(),
            wait,
            slots: 1,
            required: true,
            configured_path: true,
            configured_wait: true,
            configured_slots: false,
        };
        match take_machine_test_lock(&spec, "nextest grace witness", "fixture", None) {
            Ok(lock) => Ok(Some(lock)),
            Err(LockError::TimedOut) => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

#[test]
fn check_exits_one_when_a_shipped_file_contains_a_home_path() {
    let top = mdkg_xtask::checkout().expect("find the source checkout");
    let tmp = scratch("check-export-home-path");
    let home_path = ["/home", "export-fixture", ""].join("/");
    let Some(out) = run_export_fixture(
        &top,
        &tmp,
        &format!("{home_path}notes\n"),
        env!("CARGO_BIN_EXE_mdkg-xtask"),
        &["check"],
    ) else {
        return;
    };
    let stderr = String::from_utf8(out.stderr).unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!("README.md:1: {home_path}")),
        "{stderr}"
    );
    assert!(
        stderr.trim_end().ends_with("failed (exit status: 2)"),
        "{stderr}"
    );
    assert!(!stdout.contains("== cargo-deny"), "{stdout}");
}

#[test]
fn export_exits_zero_without_a_home_path() {
    let top = mdkg_xtask::checkout().expect("find the source checkout");
    let tmp = scratch("check-export-clean");
    assert_clean_export(&top, &tmp);
}

fn assert_clean_export(top: &Path, tmp: &Scratch) {
    let readme = "Project notes\n";
    let Some(out) = run_export_fixture(
        top,
        tmp,
        readme,
        "/bin/bash",
        &[
            "--noprofile",
            "--norc",
            "scripts/export-public.sh",
            "export",
        ],
    ) else {
        return;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("exported 5 files from ")),
        "missing exporter completion message: {stdout}\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(tmp.0.join("repo/export/README.md"))
            .expect("read the exported README"),
        readme,
    );
}

#[test]
#[should_panic(expected = "working-tree export tools: incomplete public export tools")]
fn clean_export_fixture_rejects_a_missing_policy() {
    use std::fs;

    let source = scratch("export-source-missing-policy");
    fs::create_dir(source.0.join("scripts")).expect("create the source tool directory");
    for path in mdkg_xtask::leaks::EXPORT_TOOLS {
        fs::write(source.0.join(path), "").expect("create a source tool placeholder");
    }
    fs::remove_file(source.0.join(mdkg_xtask::export::POLICY)).expect("remove the source policy");
    let tmp = scratch("check-export-missing-policy");
    assert_clean_export(&source.0, &tmp);
}

fn run_export_fixture(
    top: &Path,
    tmp: &Scratch,
    readme: &str,
    program: &str,
    args: &[&str],
) -> Option<std::process::Output> {
    use mdkg_xtask::leaks::{EXPORT_TOOLS, ExportMode, export_mode};
    use std::{fs, io::ErrorKind, os::unix::fs::PermissionsExt, process::Command};

    let [exporter, policy, rules] = EXPORT_TOOLS;
    let has = |path| match fs::symlink_metadata(top.join(path)) {
        Ok(metadata) => {
            assert!(
                metadata.is_file(),
                "source export tool {path} is not a regular file"
            );
            true
        }
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => panic!("inspect source export tool {path}: {error}"),
    };
    let mode = export_mode(has(exporter), has(policy), has(rules))
        .unwrap_or_else(|error| panic!("working-tree export tools: {error}"));
    if mode == ExportMode::Public {
        // Public CI runs these tests too. Confirm the tools weren't removed
        // from a private working tree before skipping the private fixture.
        let source =
            mdkg_git::source::SourceRepo::at_checkout_root(top).expect("open the source checkout");
        let head = source
            .head_commit()
            .expect("read the source HEAD")
            .expect("source HEAD has a commit");
        let scripts = mdkg_git::history::blobs_under(top, &head, "scripts")
            .expect("list source scripts at HEAD")
            .expect("read the source scripts tree");
        let tracked = |path: &str| scripts.iter().any(|blob| blob.path == path.as_bytes());
        assert!(
            !EXPORT_TOOLS.into_iter().any(tracked),
            "private export tools at HEAD are missing from the working tree"
        );
        return None;
    }
    let repo = tmp.0.join("repo");
    let bin = tmp.0.join("bin");
    fs::create_dir(&repo).expect("create the fixture repository");
    fs::create_dir(&bin).expect("create the fixture tool directory");
    let inherited_path = std::env::var_os("PATH").expect("find Git and the exporter tools");
    let path = std::env::join_paths(
        std::iter::once(bin.clone()).chain(std::env::split_paths(&inherited_path)),
    )
    .expect("assemble the fixture tool path");
    let command = |program| {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", &path)
            .env("HOME", &tmp.0)
            .env("TMPDIR", &tmp.0)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    };

    // Full exports reject unused name, credential and provenance exceptions.
    // Keep one source file for each of those exceptions, alongside the README.
    let shipped = [
        "LICENSE",
        "crates/mdkg-api/src/migrate/mint.rs",
        "crates/mdkg-cli/tests/msg.rs",
        "schemas/mdkg.show.v1.json",
    ];
    for path in shipped.into_iter().chain([
        exporter,
        rules,
        "scripts/leak-scan.py",
        "guard/credential-allowlist.toml",
    ]) {
        let dest = repo.join(path);
        fs::create_dir_all(dest.parent().expect("fixture file has a parent"))
            .expect("create a fixture directory");
        fs::copy(top.join(path), dest)
            .unwrap_or_else(|error| panic!("copy export fixture file {path}: {error}"));
    }
    fs::write(repo.join("README.md"), readme).expect("write the fixture README");
    fs::write(
        repo.join(policy),
        format!(
            "[keep]\nREADME.md\n{}\n[drop]\n[drop_cases]\n",
            shipped.join("\n")
        ),
    )
    .expect("write the fixture export policy");

    // The working-tree gate needs a workspace marker and a script inventory.
    fs::create_dir_all(repo.join("crates/mdkg-xtask")).expect("create the fixture crate directory");
    fs::write(repo.join("crates/mdkg-xtask/Cargo.toml"), "")
        .expect("write the fixture workspace marker");
    fs::write(
        repo.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"script-files\"]\n",
    )
    .expect("write the fixture guard configuration");
    fs::write(
        repo.join("guard/script-files.toml"),
        r#"[[script]]
path = "scripts/export-public.sh"
reason = "Runs the fixture's export"

[[script]]
path = "scripts/leak-scan.py"
reason = "Scans the fixture's export"
"#,
    )
    .expect("write the fixture script inventory");
    let git = |args: &[&str]| {
        let output = command("git")
            .current_dir(&repo)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .expect("run Git in the fixture");
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q", "--template="]);
    git(&["add", "."]);
    git(&["commit", "-qm", "Create the export fixture"]);

    // Use the binary under test for the exporter's nested `cargo run` calls.
    // A later Cargo gate exits immediately if check ignores the refusal.
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        r#"#!/bin/sh
case "$1" in
    metadata) echo '{"version":1,"workspace_root":".","workspace_members":[],"packages":[]}' ;;
    run) while [ "$1" != -- ]; do shift || exit 1; done; shift; exec "$XTASK" "$@" ;;
    *) exit 99 ;;
esac
"#,
    )
    .expect("write the fixture Cargo shim");
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))
        .expect("make the fixture Cargo shim executable");
    for tool in ["cargo-nextest", "cargo-machete", "cargo-deny"] {
        std::os::unix::fs::symlink("cargo", bin.join(tool)).expect("link a fixture Cargo tool");
    }
    Some(
        command(program)
            .env("XTASK", env!("CARGO_BIN_EXE_mdkg-xtask"))
            .current_dir(&repo)
            .args(args)
            .output()
            .expect("run the export fixture"),
    )
}

#[test]
fn cargo_deny_refuses_an_offline_git_dependency_fixture() {
    use std::{fs, process::Command};

    let top = mdkg_xtask::checkout().unwrap();
    let root = scratch("deny-fixture");
    let cargo = |args: &[&str]| {
        Command::new("cargo")
            .args(args)
            .env_remove("CARGO_REGISTRY_TOKEN")
            .current_dir(&root.0)
            .output()
            .expect("run Cargo")
    };
    for (path, name, deps) in [
        (
            "",
            "fixture",
            "[dependencies]\nplanted = { path = \"dep\" }\n",
        ),
        ("dep", "planted", ""),
    ] {
        let package = root.0.join(path);
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(package.join("src/lib.rs"), "").unwrap();
        fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\nlicense = \"MIT\"\n{deps}"),
        )
        .unwrap();
    }
    let output = cargo(&["metadata", "--offline", "--format-version=1"]);
    assert!(output.status.success(), "{output:?}");
    let mut metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let path = root.0.join("metadata.json");
    let config = top.join("deny.toml");
    let deny = || {
        cargo(&[
            "deny",
            "--offline",
            "--locked",
            "--config",
            config.to_str().unwrap(),
            "--metadata-path",
            path.to_str().unwrap(),
            "--format",
            "json",
            "check",
            "sources",
        ])
    };
    fs::write(&path, metadata.to_string()).unwrap();
    let allowed = deny();
    assert!(allowed.status.success(), "{allowed:?}");
    // Supply the resolved metadata so the git source is checked without
    // resolving or fetching it.
    let dependency = metadata["packages"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|p| p["name"] == "planted")
        .unwrap();
    dependency["source"] = serde_json::json!(
        "git+https://fixture.invalid/planted#0000000000000000000000000000000000000001"
    );
    fs::write(&path, metadata.to_string()).unwrap();
    let refused = deny();
    assert!(!refused.status.success(), "{refused:?}");
    let diagnostics: Vec<serde_json::Value> = String::from_utf8_lossy(&refused.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["fields"]["severity"] == "error"
                && diagnostic["fields"]["code"] == "source-not-allowed"
        }),
        "{diagnostics:?}"
    );
}

#[test]
fn clippy_scope_fixture_fires_in_each_workspace_crate() {
    use std::{fs, process::Command};

    let top = mdkg_xtask::checkout().unwrap();
    let dir = scratch("clippy-scope");
    let source = clippy_fixture(&dir);
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--offline",
            "--locked",
            "--no-deps",
            "--format-version=1",
        ])
        .env_remove("CARGO_REGISTRY_TOKEN")
        .current_dir(&top)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let packages: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let policy = clippy_config(&top.join("clippy.toml"));
    let workspace: toml_edit::DocumentMut = fs::read_to_string(top.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    for package in packages["packages"].as_array().unwrap() {
        let manifest = Path::new(package["manifest_path"].as_str().unwrap());
        let member = manifest.parent().unwrap();
        let manifest: toml_edit::DocumentMut =
            fs::read_to_string(manifest).unwrap().parse().unwrap();
        let lints = &manifest["lints"];
        let clippy = if lints.get("workspace").and_then(|v| v.as_bool()) == Some(true) {
            &workspace["workspace"]["lints"]["clippy"]
        } else {
            &lints["clippy"]
        };
        assert_eq!(
            clippy.get("disallowed_methods").and_then(|v| v.as_str()),
            Some("deny"),
            "Clippy policy for {}",
            member.display()
        );
        for configs in member.ancestors().take_while(|p| *p != top) {
            for name in [".clippy.toml", "clippy.toml"] {
                let path = configs.join(name);
                if path.is_file() {
                    let local = clippy_config(&path);
                    let paths = |table: &toml_edit::Array| {
                        table
                            .iter()
                            .filter_map(|v| {
                                v.as_str()
                                    .or_else(|| v.as_inline_table()?.get("path")?.as_str())
                            })
                            .map(str::to_owned)
                            .collect::<std::collections::BTreeSet<_>>()
                    };
                    let missing = paths(&policy)
                        .difference(&paths(&local))
                        .cloned()
                        .collect::<Vec<_>>();
                    assert!(missing.is_empty(), "{} hides {missing:?}", path.display());
                }
            }
        }
        let output = clippy_driver(member, &dir, &source).output().unwrap();
        reject_methods(output, &["std::fs::File::lock", "std::fs::File::try_lock"]);
        reject_methods(
            clippy_driver(member, &dir, &source)
                .env("CLIPPY_CONF_DIR", top.join("guard/product-clippy"))
                .args(["--cfg", "product_policy"])
                .output()
                .unwrap(),
            &[
                "std::fs::File::lock",
                "std::fs::File::try_lock",
                "std::fs::File::lock_shared",
                "std::fs::File::try_lock_shared",
                "std::env::var",
                "std::env::var_os",
                "std::env::vars",
                "std::env::vars_os",
                "std::fs::read_dir",
                "std::path::Path::read_dir",
                "std::process::Command::new",
            ],
        );
    }
}

#[cfg(unix)]
#[test]
fn product_clippy_methods_reject_renames_qualified_calls_macros_and_rustix() {
    use std::{ffi::OsString, fs};

    let top = mdkg_xtask::checkout().unwrap();
    let dir = scratch("clippy-product");
    let source = clippy_fixture(&dir);
    let exe = std::env::current_exe().unwrap();
    let deps = exe.parent().unwrap();
    let mut library = fs::read_dir(deps)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("librustix-") && name.ends_with(".rlib"))
        })
        .collect::<Vec<_>>();
    library.sort();
    assert!(!library.is_empty(), "xtask's rustix library");
    let mut search = OsString::from("dependency=");
    search.push(deps);
    let expected = [
        "std::fs::File::lock",
        "std::fs::File::try_lock",
        "std::env::var",
        "std::env::var_os",
        "std::env::vars",
        "std::env::vars_os",
        "std::fs::read_dir",
        "std::path::Path::read_dir",
        "rustix::fs::Dir::read_from",
        "std::fs::File::lock_shared",
        "std::fs::File::try_lock_shared",
        "std::process::Command::new",
    ];
    let mut failed = Vec::new();
    for path in library {
        let mut rustix = OsString::from("rustix=");
        rustix.push(path);
        let output = clippy_driver(&top, &dir, &source)
            .env("CLIPPY_CONF_DIR", top.join("guard/product-clippy"))
            .args(["--cfg", "product_policy", "--cfg", "rustix_policy", "-L"])
            .arg(&search)
            .arg("--extern")
            .arg(rustix)
            .output()
            .unwrap();
        if lint_errors(&output).is_ok_and(|actual| methods_match(&actual, &expected)) {
            return;
        }
        failed.push(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    panic!("product Clippy fixture did not reject every method: {failed:?}");
}

fn clippy_fixture(dir: &Scratch) -> PathBuf {
    let source = dir.0.join("fixture.rs");
    std::fs::write(&source, include_str!("fixtures/deterministic_methods.rs"))
        .expect("write Clippy fixture");
    source
}

fn clippy_config(path: &Path) -> toml_edit::Array {
    let doc: toml_edit::DocumentMut = std::fs::read_to_string(path)
        .expect("read Clippy config")
        .parse()
        .expect("parse Clippy config");
    doc.get("disallowed-methods")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

fn clippy_driver(member: &Path, dir: &Scratch, source: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("clippy-driver");
    cmd.current_dir(member)
        .env("CARGO_MANIFEST_DIR", member)
        .env_remove("CLIPPY_CONF_DIR")
        .env_remove("CARGO_REGISTRY_TOKEN")
        .args([
            "--edition=2024",
            "--crate-type=lib",
            "--emit=metadata",
            "--error-format=json",
            "--deny=clippy::disallowed_methods",
            "-o",
        ])
        .arg(dir.0.join("fixture.rmeta"))
        .arg(source);
    cmd
}

fn reject_methods(output: std::process::Output, expected: &[&str]) {
    let actual = lint_errors(&output).expect("Clippy reports only the expected lint");
    assert!(methods_match(&actual, expected), "{actual:?}");
}

fn methods_match(actual: &[String], expected: &[&str]) -> bool {
    actual.len() == expected.len()
        && expected
            .iter()
            .all(|method| actual.contains(&format!("use of a disallowed method `{method}`")))
}

fn lint_errors(output: &std::process::Output) -> Result<Vec<String>, String> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let errors = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|diag| {
            diag["level"] == "error" && diag["spans"].as_array().is_some_and(|v| !v.is_empty())
        })
        .collect::<Vec<_>>();
    if output.status.success()
        || errors.is_empty()
        || errors
            .iter()
            .any(|diag| diag["code"]["code"] != "clippy::disallowed_methods")
    {
        return Err(stderr.into_owned());
    }
    Ok(errors
        .iter()
        .filter_map(|diag| diag["message"].as_str().map(str::to_owned))
        .collect())
}

#[cfg(unix)]
#[test]
fn a_non_unicode_explicit_profile_does_not_fall_back() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    use std::process::Command;

    let scratch = std::env::temp_dir().join(format!("mdkg-profile-{}", std::process::id()));
    let profile = scratch.join(OsString::from_vec(b"machine-\xff.json".to_vec()));
    let output = Command::new(env!("CARGO_BIN_EXE_mdkg-xtask"))
        .arg("machine")
        .env("MDKG_MACHINE_PROFILE", profile)
        .env("XDG_CONFIG_HOME", &scratch)
        .env("XDG_STATE_HOME", &scratch)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("machine profile"),
        "{output:?}"
    );
}

fn read(rel: &str) -> Option<String> {
    let root: PathBuf = mdkg_xtask::checkout().expect("the checkout");
    match std::fs::read_to_string(root.join(rel)) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped: no {rel} in this tree");
            None
        }
        Err(e) => panic!("{rel}: {e}"),
    }
}

/// macOS uses packed debug info and leaves the runner up to the caller.
#[test]
fn cargo_leaves_the_runner_unset() {
    let text = read(".cargo/config.toml").expect(".cargo/config.toml is exported");
    let config: toml_edit::DocumentMut = text.parse().expect("valid TOML");
    let targets = config["target"].as_table().expect("a [target] table");
    for triple in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
        let target = &targets[triple];
        let flags: Vec<&str> = target["rustflags"]
            .as_array()
            .expect("rustflags")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(flags, ["-C", "split-debuginfo=packed"], "{triple}");
    }
    assert!(
        targets
            .iter()
            .all(|(_, target)| target.get("runner").is_none()),
        "the checkout configures a Cargo runner"
    );
}

/// An agent turn passes only the variables agents.defaults.env.allow names
/// (a name, or a prefix ending in *). The chain needs FIRST_LAUNCH_NEXT
/// beside the CARGO_TARGET_*_RUNNER it follows. The public export ships a
/// fresh graph, whose config has nothing to check.
#[test]
fn lane_turns_keep_the_chain() {
    let Some(text) = read(".mdkg/config.json") else {
        return;
    };
    let config: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    let Some(allow) = config["agents"]["defaults"]["env"]["allow"].as_array() else {
        eprintln!("skipped: this graph's config allows no agent environment");
        return;
    };
    let allowed = |name: &str| {
        allow.iter().filter_map(|p| p.as_str()).any(|p| {
            p == name
                || p.strip_suffix('*')
                    .is_some_and(|prefix| name.starts_with(prefix))
        })
    };
    for name in [
        "FIRST_LAUNCH_NEXT",
        mdkg_xtask::env::ARM_RUNNER,
        mdkg_xtask::env::X86_RUNNER,
    ] {
        assert!(
            allowed(name),
            "{name} isn't in agents.defaults.env.allow: {allow:?}"
        );
    }
}

#[test]
fn machine_report_has_one_decimal_identity_and_missing_preflight_creates_nothing() {
    use std::os::unix::fs::MetadataExt as _;
    let temp = mdkg_xtask::env::LinkedTmp::new().unwrap();
    let path = temp.linked.join("missing/test.lock");
    let profile = temp.linked.join("profile\ntest lock inode: 1:2");
    std::fs::write(
        &profile,
        serde_json::json!({"test_lock": path, "test_lock_required": true}).to_string(),
    )
    .unwrap();
    let machine = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_mdkg-xtask"))
            .arg("machine")
            .env("MDKG_MACHINE_PROFILE", &profile)
            .env("HOME", temp.linked.join("other"))
            .env("XDG_CONFIG_HOME", &temp.linked)
            .output()
            .unwrap()
    };
    let missing = machine();
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(!path.parent().unwrap().exists());
    std::fs::create_dir(path.parent().unwrap()).unwrap();
    let meta = std::fs::File::create_new(&path)
        .unwrap()
        .metadata()
        .unwrap();
    let spec = mdkg_api::host::machine_test_lock(|name| {
        (name == "MDKG_MACHINE_PROFILE").then(|| profile.clone().into())
    })
    .unwrap();
    let _held = mdkg_api::host::take_machine_test_lock(&spec, "fixture", "sha", None).unwrap();
    let out = machine();
    assert!(out.status.success(), "{out:?}");
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("test lock required: true\n"));
    assert!(!report.contains("test lock slots"), "{report}");
    let matches: Vec<_> = report
        .split_inclusive('\n')
        .filter(|line| line.starts_with("test lock inode: "))
        .collect();
    assert_eq!(
        matches,
        [format!("test lock inode: {}:{}\n", meta.dev(), meta.ino())]
    );
}

#[test]
fn machine_report_has_one_inode_line_per_slot_in_slot_order() {
    use std::os::unix::fs::MetadataExt as _;
    let temp = mdkg_xtask::env::LinkedTmp::new().unwrap();
    let path = temp.linked.join("test.lock");
    let profile = temp.linked.join("machine.json");
    std::fs::write(
        &profile,
        serde_json::json!({"test_lock": path, "test_lock_required": true, "test_lock_slots": 3})
            .to_string(),
    )
    .unwrap();
    let machine = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_mdkg-xtask"))
            .arg("machine")
            .env("MDKG_MACHINE_PROFILE", &profile)
            .env("HOME", temp.linked.join("other"))
            .env("XDG_CONFIG_HOME", &temp.linked)
            .output()
            .unwrap()
    };
    let slot = |i: u32| match i {
        0 => path.clone(),
        i => temp.linked.join(format!("test.lock.slot{i}")),
    };
    std::fs::File::create_new(slot(0)).unwrap();
    std::fs::File::create_new(slot(1)).unwrap();
    // A missing configured slot refuses, prints nothing and creates nothing.
    let missing = machine();
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(!slot(2).exists());
    // A foreign header in any slot refuses as a take would.
    std::fs::write(slot(2), "not a lock").unwrap();
    let foreign = machine();
    assert_eq!(foreign.status.code(), Some(1));
    assert!(foreign.stdout.is_empty());
    std::fs::remove_file(slot(2)).unwrap();
    std::fs::File::create_new(slot(2)).unwrap();
    let out = machine();
    assert!(out.status.success(), "{out:?}");
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(
        report.contains("test lock slots: 3 (profile test_lock_slots)\n"),
        "{report}"
    );
    let lines: Vec<_> = report
        .lines()
        .filter(|line| line.starts_with("test lock inode: "))
        .map(str::to_owned)
        .collect();
    let expected: Vec<_> = (0..3)
        .map(|i| {
            let meta = std::fs::metadata(slot(i)).unwrap();
            format!("test lock inode: {}:{}", meta.dev(), meta.ino())
        })
        .collect();
    assert_eq!(lines, expected);
}

#[test]
fn guard_rejects_stale_edges_promotions_cross_package_paths_and_expiry() {
    use std::{fs, process::Command};

    let temp = scratch("guardcliff");
    let root = &temp.0;
    assert!(
        Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    let write = |path: &str, text: &str| fs::write(root.join(path), text).unwrap();
    fs::create_dir(root.join("guard")).unwrap();
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
    );
    for name in ["mdkg-xtask", "lower"] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        write(&format!("crates/{name}/src/lib.rs"), "");
    }
    write(
        "crates/lower/Cargo.toml",
        "[package]\nname = \"lower\"\nversion = \"0.1.0\"\n",
    );
    let manifest = "[package]\nname = \"mdkg-xtask\"\nversion = \"0.1.0\"\n";
    let dep = |kind: &str| {
        write(
            "crates/mdkg-xtask/Cargo.toml",
            &format!("{manifest}[{kind}]\nlower = {{ path = \"../lower\" }}\n"),
        )
    };
    write(
        "guard.toml",
        "baselines = \"guard\"\nchecks = [\"layers\"]\nscan_roots = [\"crates/*/src\"]\n",
    );
    let policy =
        "[rank]\nlower = 0\nmdkg-xtask = 1\n[allow.mdkg-xtask]\ndev_targets = [\"lower\"]\n";
    let permanent = "permanent = \"fixture\"\n";
    let layers = |lifetime: &str| write("guard/layers.toml", &format!("{policy}{lifetime}"));
    let guard = |diagnostic: Option<&str>| {
        let output = Command::new(env!("CARGO_BIN_EXE_mdkg-xtask"))
            .arg("guard")
            .env_remove("MDKG_TEST_LOCK_HELD")
            .current_dir(root)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(i32::from(diagnostic.is_some())),
            "{stderr}"
        );
        if let Some(expected) = diagnostic {
            assert!(stderr.contains(expected), "{stderr}");
        }
    };

    layers(permanent);
    dep("dev-dependencies");
    guard(None);
    write("crates/mdkg-xtask/Cargo.toml", manifest);
    guard(Some("unused dev edge mdkg-xtask -> lower"));
    dep("dependencies");
    guard(Some("dev-only in layers.toml"));
    dep("dev-dependencies");
    let src = "crates/mdkg-xtask/src/lib.rs";
    let path = "#[path = \"../../lower/src/lib.rs\"]";
    write(src, &format!("{path}\n#[cfg(test)] mod lower;"));
    guard(None);
    write(src, &format!("{path} mod lower;"));
    guard(Some("loads the module \"../../lower/src/lib.rs\""));
    write(src, "");
    layers("owner = \"task-0192f3a4-0000-7000-8000-00000000c119\"\nexpires = 2000-01-01\n");
    guard(Some("expired on 2000-01-01"));
}
