//! The runner's cases, on every OS: each runs the built runner on a fake
//! test program, a copy of this test program in a `deps` folder.
//!
//! This test has its own main (no libtest). Started with
//! `FIRST_LAUNCH_FAKE` set, a copy acts as the fake program: it logs each
//! launch's arguments to `$LOG`, one line per launch, and
//! - for `--list`: takes the first line of `$LIST_FAULT` (if that file
//!   isn't empty) and dies as it says (`kill`: SIGKILL, a warm-up killed
//!   mid-scan; anything else: exit 3); with `$LIST_SLOW`, logs `begin
//!   <name>` and `end <name>` around a pause; then says LISTED on stdout
//!   (which must never reach the runner's stdout) and exits 0;
//! - otherwise prints each argument as `<arg>` on its own line, copies
//!   stdin when `$READ_STDIN` is set, writes to stderr and exits 7.
//!
//! A copy named `next-runner` is a runner to chain: it logs `next <args>`
//! and runs its arguments. Without `FIRST_LAUNCH_FAKE`, main answers the
//! list and run calls cargo and nextest make (`--list --format terse`,
//! `<name> --exact`) and runs the cases.
//!
//! `FIRST_LAUNCH_DIR` points every run at a temporary folder, so nothing
//! touches the machine's lock.

#![allow(
    clippy::unwrap_used,
    reason = "test code with its own main: clippy's allow-unwrap-in-tests sees no #[test] here"
)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const LIST: &str = "--list --format terse";
const RUNNER: &str = env!("CARGO_BIN_EXE_mdkg-first-launch");
const PROGRAM: &str = "fake_tests-0123456789abcdef";

type Case = fn(&Fixture);

const CASES: &[(&str, Case)] = &[
    ("passes_everything_through", passes_everything_through),
    ("first_launch_once_per_relink", first_launch_once_per_relink),
    (
        "programs_outside_deps_run_directly",
        programs_outside_deps_run_directly,
    ),
    (
        "parallel_first_launches_run_once",
        parallel_first_launches_run_once,
    ),
    (
        "a_burst_of_new_programs_launches_first_one_at_a_time",
        a_burst_of_new_programs_launches_first_one_at_a_time,
    ),
    (
        "an_interrupted_first_launch_is_not_remembered",
        an_interrupted_first_launch_is_not_remembered,
    ),
    (
        "an_interrupted_first_launch_runs_alone",
        an_interrupted_first_launch_runs_alone,
    ),
    (
        "lock_wait_past_the_bound_still_runs",
        lock_wait_past_the_bound_still_runs,
    ),
    ("no_cache_folder_still_runs", no_cache_folder_still_runs),
    (
        "missing_program_fails_as_exec_does",
        missing_program_fails_as_exec_does,
    ),
    (
        "a_next_runner_runs_the_command",
        a_next_runner_runs_the_command,
    ),
    ("a_next_runner_with_arguments", a_next_runner_with_arguments),
    ("same_name_in_two_worktrees", same_name_in_two_worktrees),
    (
        "a_runner_chained_to_itself_ends",
        a_runner_chained_to_itself_ends,
    ),
    (
        "the_profile_names_the_lock_folder",
        the_profile_names_the_lock_folder,
    ),
    (
        "the_profile_defaults_to_xdg_config",
        the_profile_defaults_to_xdg_config,
    ),
    #[cfg(target_os = "linux")]
    (
        "linux_lock_defaults_to_xdg_cache_or_home",
        linux_lock_defaults_to_xdg_cache_or_home,
    ),
    ("protocol_and_usage", protocol_and_usage),
];

fn main() -> ExitCode {
    if std::env::var_os("FIRST_LAUNCH_FAKE").is_some() {
        return fake();
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);
    // No case is ignored: a list or run of ignored cases has none.
    if flag("--list") {
        if !flag("--ignored") {
            for (name, _) in CASES {
                println!("{name}: test");
            }
        }
        return ExitCode::SUCCESS;
    }
    if flag("--ignored") {
        return ExitCode::SUCCESS;
    }
    let exact = flag("--exact");
    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let chosen = CASES.iter().filter(|(name, _)| {
        filters.is_empty()
            || filters.iter().any(|f| {
                if exact {
                    name == f
                } else {
                    name.contains(f.as_str())
                }
            })
    });
    let mut failed = 0;
    let mut ran = 0;
    for (name, case) in chosen {
        ran += 1;
        let fixture = Fixture::new();
        let started = Instant::now();
        let result = std::panic::catch_unwind(|| case(&fixture));
        let took = started.elapsed().as_secs_f32();
        match result {
            Ok(()) => println!("test {name} ... ok ({took:.1}s)"),
            Err(_) => {
                failed += 1;
                println!("test {name} ... FAILED ({took:.1}s)");
            }
        }
    }
    println!(
        "first-launch runner cases: {} passed, {failed} failed",
        ran - failed
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(101)
    }
}

/// One case's temporary folder: the cache, the launch log and a target's
/// `deps` folder.
struct Fixture {
    root: PathBuf,
    cache: PathBuf,
    log: PathBuf,
    deps: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "first-launch.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let deps = root.join("target/debug/deps");
        fs::create_dir_all(&deps).expect("deps folder");
        let root = root.canonicalize().expect("canonical root");
        Fixture {
            cache: root.join("cache"),
            log: root.join("launches.log"),
            deps: root.join("target/debug/deps"),
            root,
        }
    }

    /// The fake program under `folder` (the `deps` folder by default).
    fn program(&self, name: &str, folder: Option<&Path>) -> PathBuf {
        let path = folder.unwrap_or(&self.deps).join(name);
        relink(&path);
        path
    }

    fn env(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("LOG".into(), self.log.display().to_string()),
            ("FIRST_LAUNCH_DIR".into(), self.cache.display().to_string()),
            ("FIRST_LAUNCH_FAKE".into(), "1".into()),
        ])
    }

    fn command(&self, args: &[&OsStr], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(RUNNER);
        command.args(args).env_clear().envs(self.env());
        for (key, value) in env {
            command.env(key, value);
        }
        command
    }

    fn run(&self, args: &[&OsStr], env: &[(&str, &str)]) -> Output {
        self.command(args, env)
            .stdin(Stdio::null())
            .output()
            .expect("run the runner")
    }

    fn launches(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// The markers beside a `deps` folder (this fixture's by default).
    fn markers(&self, deps: Option<&Path>) -> Vec<String> {
        let folder = deps
            .unwrap_or(&self.deps)
            .parent()
            .unwrap()
            .join(".first-launch");
        let mut names: Vec<String> = fs::read_dir(folder)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Writes the fake program as a linker does: a new file renamed into
/// place, so it has a new inode.
fn relink(path: &Path) {
    let tmp = path.with_extension("tmp");
    fs::copy(std::env::current_exe().expect("this program"), &tmp).expect("copy the program");
    fs::rename(&tmp, path).expect("rename into place");
}

fn os(text: &str) -> &OsStr {
    OsStr::new(text)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Ran the fake program's real command with `arg`.
fn ran(out: &Output, arg: &str) -> bool {
    out.status.code() == Some(7) && stdout(out) == format!("<{arg}>\n")
}

fn passes_everything_through(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    let args = ["plain", "with space", "", "*", "-n", "--exact", "a::b"];
    let mut argv = vec![prog.as_os_str()];
    argv.extend(args.iter().map(|a| os(a)));
    let mut child = f
        .command(&argv, &[("READ_STDIN", "1")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from stdin\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let want: String = args.iter().map(|a| format!("<{a}>\n")).collect::<String>() + "from stdin\n";
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(stdout(&out), want);
    assert_eq!(stderr(&out), "program stderr\n");
    assert_eq!(f.launches(), [LIST.to_owned(), args.join(" ")]);
}

fn first_launch_once_per_relink(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    f.run(&[prog.as_os_str(), os("one")], &[]);
    f.run(&[prog.as_os_str(), os("two")], &[]);
    assert_eq!(f.launches(), [LIST, "one", "two"]);
    let first = f.markers(None);
    assert_eq!(first.len(), 1, "{first:?}");

    // A relink is a new file: launched alone once more, and its marker
    // replaces the old one.
    relink(&prog);
    f.run(&[prog.as_os_str(), os("three")], &[]);
    f.run(&[prog.as_os_str(), os("four")], &[]);
    assert_eq!(f.launches()[3..], [LIST, "three", "four"]);
    let second = f.markers(None);
    assert!(
        second.len() == 1 && second != first,
        "{first:?} -> {second:?}"
    );

    // A new modification time on the same file counts as a relink too.
    let file = OpenOptions::new().write(true).open(&prog).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    drop(file);
    f.run(&[prog.as_os_str(), os("five")], &[]);
    assert_eq!(f.launches()[f.launches().len() - 2..], [LIST, "five"]);

    // Another program has its own marker and isn't affected.
    let other = f.program("other_tests-fedcba9876543210", None);
    f.run(&[other.as_os_str(), os("six")], &[]);
    f.run(&[prog.as_os_str(), os("seven")], &[]);
    let launches = f.launches();
    assert_eq!(launches[launches.len() - 3..], [LIST, "six", "seven"]);
    assert_eq!(f.markers(None).len(), 2, "{:?}", f.markers(None));
}

fn programs_outside_deps_run_directly(f: &Fixture) {
    let folder = f.root.join("target/debug");
    let prog = f.program("mdkg", Some(&folder));
    let out = f.run(&[prog.as_os_str(), os("run")], &[]);
    assert!(ran(&out, "run"), "{out:?}");
    assert_eq!(f.launches(), ["run"]);
    assert!(f.markers(None).is_empty());
}

fn parallel_first_launches_run_once(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    let children: Vec<_> = (0..8)
        .map(|i| {
            f.command(&[prog.as_os_str(), os(&format!("run{i}"))], &[])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn")
        })
        .collect();
    for (i, child) in children.into_iter().enumerate() {
        let out = child.wait_with_output().unwrap();
        assert!(ran(&out, &format!("run{i}")), "run{i}: {out:?}");
    }
    let launches = f.launches();
    assert_eq!(
        launches.iter().filter(|l| *l == LIST).count(),
        1,
        "{launches:?}"
    );
    assert_eq!(
        launches[0], LIST,
        "a run started before the first launch finished"
    );
    let mut rest = launches[1..].to_vec();
    rest.sort();
    let mut want: Vec<String> = (0..8).map(|i| format!("run{i}")).collect();
    want.sort();
    assert_eq!(rest, want);
}

/// Several new programs started at once (nextest's list phase): their
/// first launches never overlap, and each runs once.
fn a_burst_of_new_programs_launches_first_one_at_a_time(f: &Fixture) {
    let programs: Vec<PathBuf> = (0..5)
        .map(|i| f.program(&format!("burst_{i}-000000000000000{i}"), None))
        .collect();
    let children: Vec<_> = programs
        .iter()
        .map(|prog| {
            f.command(&[prog.as_os_str(), os("real")], &[("LIST_SLOW", "1")])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn")
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(ran(&out, "real"), "{out:?}");
    }
    let launches = f.launches();
    let spans: Vec<&String> = launches
        .iter()
        .filter(|l| l.starts_with("begin ") || l.starts_with("end "))
        .collect();
    assert_eq!(spans.len(), 10, "{launches:?}");
    for pair in spans.chunks(2) {
        let begun = pair[0].strip_prefix("begin ");
        let ended = pair[1].strip_prefix("end ");
        assert!(
            begun.is_some() && begun == ended,
            "overlapping first launches: {launches:?}"
        );
    }
    assert_eq!(launches.iter().filter(|l| *l == LIST).count(), 5);
    assert_eq!(f.markers(None).len(), 5);
}

fn an_interrupted_first_launch_is_not_remembered(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    let fault = f.root.join("list-fault");
    let fault_env = fault.display().to_string();
    let first_launch = |faults: &[&str], arg: &str| {
        fs::write(
            &fault,
            faults.iter().map(|x| format!("{x}\n")).collect::<String>(),
        )
        .unwrap();
        let out = f.run(&[prog.as_os_str(), os(arg)], &[("LIST_FAULT", &fault_env)]);
        assert!(ran(&out, arg), "{faults:?}: {out:?}");
        assert_eq!(
            fs::read_to_string(&fault).unwrap(),
            "",
            "{faults:?}: a warm-up didn't run"
        );
        out
    };
    // Killed twice under the lock: a warning, no marker, and the real
    // command still runs.
    let out = first_launch(&["kill", "kill"], "killed-twice");
    assert!(
        stderr(&out).starts_with(&format!(
            "first-launch: {PROGRAM}'s first launch was killed twice"
        )),
        "{}",
        stderr(&out)
    );
    assert!(f.markers(None).is_empty());
    // A failed --list ran the program (its scan is done): no retry, no
    // marker, no warning.
    let out = first_launch(&["fail"], "failed");
    assert_eq!(stderr(&out), "program stderr\n");
    assert!(f.markers(None).is_empty());
    // Killed once: the retry under the lock finishes the scan before the
    // real command runs, and is recorded.
    let out = first_launch(&["kill"], "killed-once");
    assert_eq!(stderr(&out), "program stderr\n");
    assert_eq!(f.markers(None).len(), 1);
    f.run(
        &[prog.as_os_str(), os("seen")],
        &[("LIST_FAULT", &fault_env)],
    );
    assert_eq!(
        f.launches(),
        [
            LIST,
            LIST,
            "killed-twice",
            LIST,
            "failed",
            LIST,
            LIST,
            "killed-once",
            "seen"
        ]
    );
}

fn an_interrupted_first_launch_runs_alone(f: &Fixture) {
    // A warm-up killed once is retried before the lock is released, so
    // another program's first launch can't start between the two.
    let prog = f.program(PROGRAM, None);
    let other = f.program("other_tests-fedcba9876543210", None);
    let fault = f.root.join("list-fault");
    fs::write(&fault, "kill\n").unwrap();
    let fault_env = fault.display().to_string();
    let children: Vec<_> = [(&prog, "a"), (&other, "b")]
        .into_iter()
        .map(|(p, name)| {
            f.command(&[p.as_os_str(), os(name)], &[("LIST_FAULT", &fault_env)])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn")
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(7), "{out:?}");
    }
    let launches = f.launches();
    assert_eq!(launches[..2], [LIST, LIST], "{launches:?}");
    assert_eq!(
        launches.iter().filter(|l| *l == LIST).count(),
        3,
        "{launches:?}"
    );
    let mut real: Vec<&String> = launches.iter().filter(|l| *l != LIST).collect();
    real.sort();
    assert_eq!(real, ["a", "b"]);
    assert_eq!(f.markers(None).len(), 2);
}

fn lock_wait_past_the_bound_still_runs(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    fs::create_dir_all(&f.cache).unwrap();
    // Hold the lock in this process: the runner takes the same flock(2)
    // lock, and closing the file releases it.
    let holder = mdkg_lock::take(&f.cache.join("lock"), Duration::from_secs(10)).unwrap();
    let started = Instant::now();
    let out = f.run(
        &[prog.as_os_str(), os("waited")],
        &[("FIRST_LAUNCH_WAIT", "1")],
    );
    let took = started.elapsed();
    drop(holder);
    assert!(ran(&out, "waited"), "{out:?}");
    assert!(
        stderr(&out).starts_with("first-launch: waited 1s for "),
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).ends_with("program stderr\n"));
    assert!(took < Duration::from_secs(10), "took {took:?}");
    assert_eq!(f.launches(), ["waited"]);
    // Nothing was recorded, so the next run (lock free) launches it first.
    assert!(f.markers(None).is_empty());
    f.run(&[prog.as_os_str(), os("after")], &[]);
    assert_eq!(f.launches(), ["waited", LIST, "after"]);
}

fn no_cache_folder_still_runs(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    let blocker = f.root.join("a-file");
    fs::write(&blocker, "").unwrap();
    let dir = blocker.join("sub").display().to_string();
    let out = f.run(
        &[prog.as_os_str(), os("ran")],
        &[("FIRST_LAUNCH_DIR", &dir)],
    );
    assert!(ran(&out, "ran"), "{out:?}");
    assert!(
        stderr(&out).starts_with("first-launch: no cache folder ("),
        "{}",
        stderr(&out)
    );
    assert_eq!(f.launches(), ["ran"]);
}

fn missing_program_fails_as_exec_does(f: &Fixture) {
    let missing = f.deps.join("never_built-0000000000000000");
    let out = f.run(&[missing.as_os_str(), os("x")], &[]);
    assert_eq!(out.status.code(), Some(127), "{out:?}");
    assert_eq!(stdout(&out), "");
}

fn next_runner(f: &Fixture) -> PathBuf {
    f.program("next-runner", Some(&f.root))
}

fn a_next_runner_runs_the_command(f: &Fixture) {
    // FIRST_LAUNCH_NEXT runs the real command (not the first launch), for
    // programs in deps and elsewhere, with everything passed through.
    let next = next_runner(f).display().to_string();
    let prog = f.program(PROGRAM, None);
    let out = f.run(
        &[prog.as_os_str(), os("a b")],
        &[("FIRST_LAUNCH_NEXT", &next)],
    );
    assert!(ran(&out, "a b"), "{out:?}");
    assert_eq!(
        f.launches(),
        [
            LIST.to_owned(),
            format!("next {} a b", prog.display()),
            "a b".into()
        ]
    );
    let outside = f.program("mdkg", Some(&f.root.join("target/debug")));
    let out = f.run(
        &[outside.as_os_str(), os("run")],
        &[("FIRST_LAUNCH_NEXT", &next)],
    );
    assert!(ran(&out, "run"), "{out:?}");
    let launches = f.launches();
    assert_eq!(
        launches[launches.len() - 2..],
        [format!("next {} run", outside.display()), "run".into()]
    );
}

fn a_next_runner_with_arguments(f: &Fixture) {
    // FIRST_LAUNCH_NEXT holds a whole runner setting: split on whitespace,
    // as cargo splits it, and never globbed.
    let prog = f.program(PROGRAM, None);
    let out = f.run(
        &[prog.as_os_str(), os("x")],
        &[("FIRST_LAUNCH_NEXT", "  /usr/bin/env\tNEXT_SET=yes  *  ")],
    );
    assert_eq!(
        out.status.code(),
        Some(127),
        "env runs the literal '*': {out:?}"
    );
    let out = f.run(
        &[prog.as_os_str(), os("x")],
        &[("FIRST_LAUNCH_NEXT", "/usr/bin/env NEXT_SET=yes")],
    );
    assert!(ran(&out, "x"), "{out:?}");
    assert_eq!(f.launches().last().map(String::as_str), Some("x"));
    // An empty or blank setting runs the command directly.
    let out = f.run(
        &[prog.as_os_str(), os("y")],
        &[("FIRST_LAUNCH_NEXT", "   ")],
    );
    assert!(ran(&out, "y"), "{out:?}");
}

fn same_name_in_two_worktrees(f: &Fixture) {
    // cargo names a workspace's test programs the same in every worktree,
    // so two worktrees have programs with one name and different files.
    // Each keeps its marker beside its own deps folder.
    let other_deps = f.root.join("other-worktree/target/debug/deps");
    fs::create_dir_all(&other_deps).unwrap();
    let mine = f.program(PROGRAM, None);
    let theirs = f.program(PROGRAM, Some(&other_deps));
    for word in ["a", "b", "c"] {
        f.run(&[mine.as_os_str(), os(&format!("mine-{word}"))], &[]);
        f.run(&[theirs.as_os_str(), os(&format!("theirs-{word}"))], &[]);
    }
    assert_eq!(
        f.launches(),
        [
            LIST, "mine-a", LIST, "theirs-a", "mine-b", "theirs-b", "mine-c", "theirs-c"
        ]
    );
    assert_eq!(f.markers(None).len(), 1);
    assert_eq!(f.markers(Some(&other_deps)).len(), 1);
}

fn a_runner_chained_to_itself_ends(f: &Fixture) {
    // FIRST_LAUNCH_NEXT naming the runner (by absolute or relative path)
    // runs it once more, without the setting, and it runs the program.
    let prog = f.program(PROGRAM, None);
    let runner = Path::new(RUNNER);
    let folder = runner.parent().unwrap();
    for (next, cwd) in [
        (RUNNER.to_owned(), None),
        ("./mdkg-first-launch".to_owned(), Some(folder)),
    ] {
        let mut command = f.command(
            &[prog.as_os_str(), os("x")],
            &[("FIRST_LAUNCH_NEXT", &next)],
        );
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let out = command.stdin(Stdio::null()).output().unwrap();
        assert!(ran(&out, "x"), "{next}: {out:?}");
    }
    assert_eq!(f.launches(), [LIST, "x", "x"]);
}

fn the_profile_names_the_lock_folder(f: &Fixture) {
    // With no FIRST_LAUNCH_DIR, the machine profile's first_launch_dir
    // holds the lock; a profile without the key falls through.
    let prog = f.program(PROGRAM, None);
    let profile = f.root.join("machine.json");
    let folder = f.root.join("from-profile");
    fs::write(
        &profile,
        format!(
            "{{\"build_jobs\": 3, \"checks\": {{\"max_concurrent\": 2}}, \"first_launch_dir\": {:?}}}",
            folder.display().to_string()
        ),
    )
    .unwrap();
    let profile_env = profile.display().to_string();
    let mut command = f.command(
        &[prog.as_os_str(), os("x")],
        &[("MDKG_MACHINE_PROFILE", &profile_env)],
    );
    command.env_remove("FIRST_LAUNCH_DIR");
    let out = command.stdin(Stdio::null()).output().unwrap();
    assert!(ran(&out, "x"), "{out:?}");
    assert_eq!(stderr(&out), "program stderr\n");
    assert!(
        folder.join("lock").is_file(),
        "no lock in the profile's folder"
    );
    assert!(!f.cache.exists());
    // A profile whose key isn't a string: a warning, and the program runs.
    fs::write(&profile, "{\"first_launch_dir\": 3}").unwrap();
    relink(&prog);
    let mut command = f.command(
        &[prog.as_os_str(), os("y")],
        &[("MDKG_MACHINE_PROFILE", &profile_env)],
    );
    command.env_remove("FIRST_LAUNCH_DIR");
    let out = command.stdin(Stdio::null()).output().unwrap();
    assert!(ran(&out, "y"), "{out:?}");
    assert!(
        stderr(&out).contains("first_launch_dir isn't a string"),
        "{}",
        stderr(&out)
    );
}

fn the_profile_defaults_to_xdg_config(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    let config = f.root.join("config");
    let profile_folder = config.join("mdkg");
    let folder = f.root.join("from-default-profile");
    fs::create_dir_all(&profile_folder).unwrap();
    fs::write(
        profile_folder.join("machine.json"),
        format!(
            "{{\"first_launch_dir\": {:?}}}",
            folder.display().to_string()
        ),
    )
    .unwrap();
    let mut command = f.command(&[prog.as_os_str(), os("default")], &[]);
    let out = command
        .env_remove("FIRST_LAUNCH_DIR")
        .env("XDG_CONFIG_HOME", config)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(ran(&out, "default"), "{out:?}");
    assert_eq!(stderr(&out), "program stderr\n");
    assert!(folder.join("lock").is_file());
}

#[cfg(target_os = "linux")]
fn linux_lock_defaults_to_xdg_cache_or_home(f: &Fixture) {
    let prog = f.program(PROGRAM, None);
    let home = f.root.join("home");
    let xdg = f.root.join("xdg-cache");
    let fallback = home.join(".cache");
    for (xdg_setting, expected) in [(Some(xdg.as_path()), &xdg), (None, &fallback)] {
        let mut command = f.command(&[prog.as_os_str(), os("default")], &[]);
        command.env_remove("FIRST_LAUNCH_DIR").env("HOME", &home);
        if let Some(setting) = xdg_setting {
            command.env("XDG_CACHE_HOME", setting);
        }
        let out = command.stdin(Stdio::null()).output().unwrap();
        assert!(ran(&out, "default"), "{out:?}");
        assert_eq!(stderr(&out), "program stderr\n");
        assert!(expected.join("first-launch/lock").is_file());
        relink(&prog);
    }
    assert_eq!(f.launches(), [LIST, "default", LIST, "default"]);
}

fn protocol_and_usage(f: &Fixture) {
    let out = f.run(&[os("--protocol")], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), format!("{}\n", mdkg_first_launch::PROTOCOL));
    let out = f.run(&[], &[]);
    assert_eq!(out.status.code(), Some(64));
    assert_eq!(stdout(&out), "");
}

/// The fake test program (and, named `next-runner`, the chained runner).
fn fake() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let exe = std::env::current_exe().unwrap_or_default();
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let log = |line: &str| {
        if let Some(path) = std::env::var_os("LOG") {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            file.write_all(format!("{line}\n").as_bytes()).unwrap();
        }
    };
    if name == "next-runner" {
        log(&format!("next {}", args.join(" ")));
        let err = Command::new(&args[0]).args(&args[1..]).exec();
        eprintln!("next-runner: {err}");
        return ExitCode::from(126);
    }
    log(&args.join(" "));
    if args.first().map(String::as_str) == Some("--list") {
        if let Some(fault) = std::env::var_os("LIST_FAULT") {
            let text = fs::read_to_string(&fault).unwrap_or_default();
            if let Some((first, rest)) = text.split_once('\n') {
                fs::write(&fault, rest).unwrap();
                if first == "kill" {
                    let pid = std::process::id().to_string();
                    let _ = Command::new("kill")
                        .args(["-s", "KILL", "--", &pid])
                        .status();
                    loop {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
                return ExitCode::from(3);
            }
        }
        if std::env::var_os("LIST_SLOW").is_some() {
            log(&format!("begin {name}"));
            std::thread::sleep(Duration::from_millis(300));
            log(&format!("end {name}"));
        }
        println!("LISTED");
        eprintln!("listed-err");
        return ExitCode::SUCCESS;
    }
    let mut out = std::io::stdout().lock();
    for arg in &args {
        writeln!(out, "<{arg}>").unwrap();
    }
    if std::env::var_os("READ_STDIN").is_some_and(|v| !v.is_empty()) {
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        out.write_all(&input).unwrap();
    }
    drop(out);
    eprintln!("program stderr");
    ExitCode::from(7)
}
